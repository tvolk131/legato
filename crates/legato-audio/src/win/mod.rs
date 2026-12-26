//! Windows 11 system playback capture and endpoint-specific rendering.

mod activation;
mod endpoints;
mod pcm;
mod stream;

use std::ptr;
use std::thread;

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;

use crate::{AudioBackend, CaptureMode, Frame, Output};
use pcm::RATE;
pub use stream::Stream;

pub struct Backend;

impl AudioBackend for Backend {
    type Capture = Stream;
    type Playback = Stream;

    fn outputs() -> Result<Vec<Output>> {
        thread::Builder::new()
            .name("audio outputs".into())
            .spawn(|| stream::with_com(endpoints::list))?
            .join()
            .map_err(|_| anyhow::anyhow!("Windows audio enumeration panicked"))?
    }

    fn capture(
        mode: CaptureMode,
        mut receive: impl FnMut(&[Frame], u32) + Send + 'static,
    ) -> Result<Stream> {
        ensure!(
            mode == CaptureMode::Mirror,
            "Windows process loopback cannot redirect or silence local playback"
        );
        Stream::spawn("audio capture", move |worker| {
            let client = activation::loopback().context("activating Windows process loopback")?;
            let mut frames = initialize(&client, worker.samples(), AUDCLNT_STREAMFLAGS_LOOPBACK)?;
            // SAFETY: the process loopback client was initialized for capture.
            let capture: IAudioCaptureClient = unsafe { client.GetService() }?;
            worker.run(&client, || {
                let packet =
                    read_packet(&capture, &mut frames).context("reading process loopback")?;
                if packet.is_empty() {
                    return Ok(false);
                }
                receive(packet, RATE);
                Ok(true)
            })
        })
    }

    fn play(
        output_id: &str,
        mut render: impl FnMut(&mut [Frame], u32) + Send + 'static,
    ) -> Result<Stream> {
        let id = output_id.to_owned();
        Stream::spawn("audio playback", move |worker| {
            let client = endpoints::open(&id)?;
            let mut frames = initialize(&client, worker.samples(), 0)?;
            let capacity = frames.len() as u32;
            // SAFETY: prime this initialized render client with silence.
            // Do not consume caller samples before Start succeeds.
            let playback: IAudioRenderClient = unsafe { client.GetService() }?;
            unsafe {
                playback.GetBuffer(capacity)?;
                playback.ReleaseBuffer(capacity, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
            worker.run(&client, || {
                // SAFETY: query the same running shared-mode client.
                let queued =
                    unsafe { client.GetCurrentPadding() }.context("querying playback padding")?;
                let block = pcm::render(&mut frames, queued, &mut render)?;
                if !block.is_empty() {
                    write_packet(&playback, block).context("writing audio output")?;
                }
                Ok(false)
            })
        })
    }
}

// Ask the shared engine for our exact in-memory layout. It converts sample
// rates and channel counts for the endpoint. No mix-format assumptions or
// per-packet allocations, including on a mono or surround output.
const FORMAT: WAVEFORMATEX = WAVEFORMATEX {
    wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
    nChannels: 2,
    nSamplesPerSec: RATE,
    nAvgBytesPerSec: RATE * size_of::<Frame>() as u32,
    nBlockAlign: size_of::<Frame>() as u16,
    wBitsPerSample: 32,
    cbSize: 0,
};

fn initialize(client: &IAudioClient, event: HANDLE, flags: u32) -> Result<Vec<Frame>> {
    let flags = flags
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // SAFETY: FORMAT is a complete stereo WAVEFORMATEX with no extension.
    // The worker owns the auto-reset event until after the client is dropped.
    unsafe {
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &FORMAT, None)
            .context("initializing 48 kHz stereo shared-mode WASAPI")?;
        client.SetEventHandle(event)?;
        let capacity = client.GetBufferSize()?;
        ensure!(capacity > 0, "Windows returned an empty audio buffer");
        Ok(vec![[0.0; 2]; capacity as usize])
    }
}

fn read_packet<'a>(capture: &IAudioCaptureClient, frames: &'a mut [Frame]) -> Result<&'a [Frame]> {
    let mut data = ptr::null_mut();
    let mut count = 0;
    let mut flags = 0;
    // SAFETY: a successful nonempty GetBuffer owns count frames of FORMAT
    // until ReleaseBuffer. Copy as bytes, with no alignment requirement.
    // No user callback runs with a WASAPI buffer outstanding.
    unsafe {
        if capture.GetNextPacketSize()? == 0 {
            return Ok(&[]);
        }
        capture.GetBuffer(&mut data, &mut count, &mut flags, None, None)?;
        if count == 0 {
            // AUDCLNT_S_BUFFER_EMPTY is a success HRESULT with no packet.
            return Ok(&[]);
        }
        let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
        let packet = pcm::copy_capture(frames, count, data, silent);
        capture.ReleaseBuffer(count)?;
        packet
    }
}

fn write_packet(playback: &IAudioRenderClient, frames: &[Frame]) -> Result<()> {
    let count = frames.len() as u32;
    // SAFETY: count is nonzero and bounded by the shared buffer's free
    // space. The provided bytes exactly match FORMAT, even on ARM64.
    unsafe {
        let data = playback.GetBuffer(count)?;
        if data.is_null() {
            playback.ReleaseBuffer(0, 0)?;
            anyhow::bail!("missing Windows playback buffer");
        }
        ptr::copy_nonoverlapping(frames.as_ptr().cast(), data, size_of_val(frames));
        playback.ReleaseBuffer(count, 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_fails_before_starting_capture() {
        let result = Backend::capture(CaptureMode::Redirect, |_, _| unreachable!());
        let error = result.err().expect("redirect must be refused");
        assert!(error.to_string().contains("cannot redirect"));
    }

    #[test]
    fn client_format_matches_interleaved_frames() {
        let format = FORMAT;
        // Copy packed fields before taking references.
        let (tag, channels, bits, stride, bytes) = (
            format.wFormatTag,
            format.nChannels,
            format.wBitsPerSample,
            format.nBlockAlign,
            format.nAvgBytesPerSec,
        );
        assert_eq!(tag as u32, WAVE_FORMAT_IEEE_FLOAT);
        assert_eq!((channels, bits, stride, bytes), (2, 32, 8, 384_000));
    }
}
