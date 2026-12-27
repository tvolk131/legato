//! Keeping the clipboard in sync with paired machines.
//!
//! A thread checks the OS's cheap clipboard change counter a few times a second; when
//! something new is copied here it reads it and hands it on. Contents that arrive from a
//! peer are written to the clipboard and remembered, so they aren't echoed back.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use legato_net::Session;
use legato_proto::ClipboardContent;

use crate::platform;

const POLL: Duration = Duration::from_millis(250);
/// Text or images bigger than this aren't shared (compressed images are usually far
/// smaller than raw pixels, so this is about raw size).
const MAX_TEXT: usize = 8 * 1024 * 1024;
const MAX_PIXELS: usize = 8192 * 8192;

/// Something the user copied on this machine.
#[derive(Debug, Clone, PartialEq, Hash)]
enum Copied {
    Content(ClipboardContent),
    Files(Vec<PathBuf>),
}

pub(crate) enum Outgoing {
    Content(bytes::Bytes),
    Files(Vec<PathBuf>),
}

impl Copied {
    fn outgoing(self) -> Option<Outgoing> {
        match self {
            Self::Files(paths) => Some(Outgoing::Files(paths)),
            Self::Content(content) => {
                let bytes = postcard::to_stdvec(&content).ok()?;
                if bytes.len() as u64 > legato_proto::MAX_BLOB_LEN {
                    tracing::debug!("skipping oversized serialized clipboard blob");
                    return None;
                }
                Some(Outgoing::Content(bytes.into()))
            }
        }
    }
}

enum Payload {
    Blob(Vec<u8>),
    Files(crate::files::Received),
}

struct Command {
    session: Arc<Session>,
    generation: u64,
    payload: Payload,
}

pub(crate) struct ClipboardSync {
    commands: mpsc::Sender<Option<Command>>,
    running: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ClipboardSync {
    /// Snapshot the destinations before reading the native clipboard. A new peer
    /// or a replacement connection must not receive an earlier copy.
    pub(crate) fn start(
        destinations: impl Fn() -> Vec<Arc<Session>> + Send + 'static,
        on_copy: impl FnMut(Vec<Arc<Session>>, Outgoing) + Send + 'static,
        pasted: impl Fn(crate::files::Received) + Send + 'static,
    ) -> Option<Self> {
        let (commands, rx) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(true));
        let active = running.clone();
        let thread = std::thread::Builder::new()
            .name("legato-clipboard".into())
            .spawn(move || watch(rx, &active, destinations, on_copy, pasted))
            .ok()?;
        Some(Self {
            running,
            commands,
            thread: Some(thread),
        })
    }

    pub(crate) fn set(&self, session: Arc<Session>, generation: u64, data: Vec<u8>) {
        let _ = self.commands.send(Some(Command {
            session,
            generation,
            payload: Payload::Blob(data),
        }));
    }

    pub(crate) fn set_files(&self, session: Arc<Session>, received: crate::files::Received) {
        let _ = self.commands.send(Some(Command {
            session,
            generation: received.batch,
            payload: Payload::Files(received),
        }));
    }

    /// Don't wait in the sharing loop for an in-progress image decode.
    pub(crate) fn stop(self) {
        self.running.store(false, Ordering::Release);
        tokio::task::spawn_blocking(move || drop(self));
    }
}

impl Drop for ClipboardSync {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        let _ = self.commands.send(None);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hash(content: &Copied) -> u64 {
    let mut h = DefaultHasher::new();
    content.hash(&mut h);
    h.finish()
}

fn watch(
    rx: mpsc::Receiver<Option<Command>>,
    running: &AtomicBool,
    destinations: impl Fn() -> Vec<Arc<Session>>,
    mut on_copy: impl FnMut(Vec<Arc<Session>>, Outgoing),
    pasted: impl Fn(crate::files::Received),
) {
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("clipboard sharing is off: {e}");
            return;
        }
    };
    let mut seen = platform::clipboard_change_count();
    // What's on the clipboard because a peer put it there.
    let mut from_peer: Option<u64> = None;
    let mut pasted_files = None;
    loop {
        let command = match rx.recv_timeout(POLL) {
            Ok(None) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => None,
        };
        if !running.load(Ordering::Acquire) {
            return;
        }
        // Check for a local edit even if a transfer finished between polls.
        let now = platform::clipboard_change_count();
        if now != seen {
            seen = now;
            let peers = destinations();
            if peers.is_empty() {
                from_peer = None;
                continue;
            }
            let Some(content) = read(&mut clipboard) else {
                continue;
            };
            if from_peer.is_some_and(|previous| previous == hash(&content)) {
                continue;
            }
            from_peer = None;
            if let Some(outgoing) = content.outgoing()
                && platform::clipboard_change_count() == seen
            {
                on_copy(peers, outgoing);
            }
            continue;
        }
        let Some(Command {
            session,
            generation,
            payload,
        }) = command
        else {
            continue;
        };
        let current = || {
            running.load(Ordering::Acquire)
                && session.current_copy(generation)
                && platform::clipboard_change_count() == seen
        };
        if !current() {
            continue;
        }
        let content = match &payload {
            Payload::Blob(data) => match postcard::from_bytes(data) {
                Ok(content) => Copied::Content(content),
                Err(error) => {
                    tracing::debug!("ignoring malformed clipboard blob: {error}");
                    continue;
                }
            },
            Payload::Files(received) => Copied::Files(received.paths.clone()),
        };
        let fingerprint = hash(&content);
        match write(&mut clipboard, &content, current) {
            Ok(true) => {
                from_peer = Some(fingerprint);
                seen = platform::clipboard_change_count();
                if let Payload::Files(received) = payload {
                    if session.current_copy(generation) && running.load(Ordering::Acquire) {
                        pasted(received);
                    }
                    let key = (session.peer, generation);
                    if let Some(previous) = pasted_files.replace(key)
                        && previous != key
                    {
                        crate::files::retire_clipboard_batch(previous.0, previous.1);
                    }
                }
            }
            Ok(false) => {} // Superseded during decoding.
            Err(error) => tracing::debug!("couldn't set the clipboard: {error:#}"),
        }
    }
}

fn read(clipboard: &mut arboard::Clipboard) -> Option<Copied> {
    // Files first: copying files in Finder also puts their names on the clipboard as text.
    if let Ok(files) = clipboard.get().file_list()
        && !files.is_empty()
    {
        return Some(Copied::Files(files));
    }
    if let Ok(text) = clipboard.get_text() {
        return (!text.is_empty() && text.len() <= MAX_TEXT)
            .then_some(Copied::Content(ClipboardContent::Text(text)));
    }
    let image = clipboard.get_image().ok()?;
    if image
        .width
        .checked_mul(image.height)
        .is_none_or(|pixels| pixels > MAX_PIXELS)
    {
        return None;
    }
    let png = encode_png(image.width as u32, image.height as u32, &image.bytes)?;
    if png.len() as u64 > legato_proto::MAX_BLOB_LEN {
        tracing::debug!(
            "skipping clipboard image ({} bytes exceeds {} byte limit)",
            png.len(),
            legato_proto::MAX_BLOB_LEN
        );
        return None;
    }
    Some(Copied::Content(ClipboardContent::Image { png }))
}

fn write(
    clipboard: &mut arboard::Clipboard,
    content: &Copied,
    current: impl FnOnce() -> bool,
) -> anyhow::Result<bool> {
    let decoded = match content {
        Copied::Content(ClipboardContent::Image { png }) => Some(decode_png(png)?),
        _ => None,
    };
    // PNG decoding can take much longer than a disconnect or a second copy.
    if !current() {
        return Ok(false);
    }
    match content {
        Copied::Files(paths) => clipboard.set().file_list(paths)?,
        Copied::Content(ClipboardContent::Text(text)) => clipboard.set_text(text.as_str())?,
        Copied::Content(ClipboardContent::Image { .. }) => {
            let (width, height, rgba) = decoded.unwrap();
            clipboard.set_image(arboard::ImageData {
                width: width as usize,
                height: height as usize,
                bytes: rgba.into(),
            })?;
        }
    }
    Ok(true)
}

pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}

pub(crate) fn decode_png(png: &[u8]) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    let pixels = (info.width as u64)
        .checked_mul(info.height as u64)
        .filter(|&p| p > 0 && p <= MAX_PIXELS as u64);
    anyhow::ensure!(pixels.is_some(), "clipboard image exceeds size limit");
    let size = reader
        .output_buffer_size()
        .filter(|&n| n <= MAX_PIXELS * 4)
        .ok_or_else(|| anyhow::anyhow!("clipboard image buffer exceeds size limit"))?;
    let mut buf = vec![0; size];
    let frame = reader.next_frame(&mut buf)?;
    buf.truncate(frame.buffer_size());
    anyhow::ensure!(
        frame.color_type == png::ColorType::Rgba && frame.bit_depth == png::BitDepth::Eight,
        "unsupported image format"
    );
    Ok((frame.width, frame.height, buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outgoing_clipboard_is_wire_compatible_and_shared() {
        let content = ClipboardContent::Text("hello".into());
        let Some(Outgoing::Content(bytes)) = Copied::Content(content.clone()).outgoing() else {
            panic!()
        };
        let other = bytes.clone();
        assert_eq!(bytes.as_ptr(), other.as_ptr());
        assert_eq!(
            postcard::from_bytes::<ClipboardContent>(&bytes).unwrap(),
            content
        );
    }

    #[test]
    fn images_survive_the_trip() {
        let (w, h) = (3u32, 2u32);
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 11) as u8).collect();
        let png = encode_png(w, h, &rgba).unwrap();
        assert_eq!(decode_png(&png).unwrap(), (w, h, rgba));
    }

    #[test]
    fn oversized_png_header_is_rejected_before_allocating() {
        // Minimal PNG with a 65536x65536 IHDR (would allocate 16 GiB if unchecked).
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&65_536u32.to_be_bytes());
        ihdr.extend_from_slice(&65_536u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let crc = crc32(&ihdr);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc.to_be_bytes());
        // Minimal empty IDAT so `read_info` stops at the first IDAT chunk.
        let idat = b"IDAT";
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(idat);
        png.extend_from_slice(&crc32(idat).to_be_bytes());

        let err = decode_png(&png).unwrap_err();
        assert!(err.to_string().contains("size limit"), "got {err:#}");
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        !crc
    }
}
