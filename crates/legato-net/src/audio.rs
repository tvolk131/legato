//! Per-connection queues for the audio worker. Media never enters the
//! unbounded input event channel. Dropping a session discards its queues.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use crossbeam_queue::ArrayQueue;
use legato_proto::audio::{self, Header, Signal};

use crate::Session;

const PACKETS: usize = 12;
const SIGNALS: usize = 8;
/// Leave at least half of the QUIC datagram send buffer free for pointer
/// updates. Under pressure drop audio immediately instead of evicting input.
const INPUT_RESERVE: usize = 4096;

#[derive(Debug)]
pub struct Packet {
    pub header: Header,
    pub opus: Bytes,
}

#[derive(Debug)]
pub struct Inbox {
    signals: ArrayQueue<Signal>,
    packets: ArrayQueue<Packet>,
    evictions: AtomicU64,
    failed: AtomicBool,
    worker: OnceLock<thread::Thread>,
    // Coalesce output changes while a native permission dialog is open.
    output: Mutex<Option<Option<String>>>,
    // Coalesce desktop edits independently of the latency-sensitive media worker.
    arrangement: tokio::sync::watch::Sender<Option<audio::Arrangement>>,
}

impl Inbox {
    pub(crate) fn new() -> Self {
        Self {
            signals: ArrayQueue::new(SIGNALS),
            packets: ArrayQueue::new(PACKETS),
            evictions: AtomicU64::default(),
            failed: AtomicBool::new(false),
            worker: OnceLock::new(),
            output: Mutex::default(),
            arrangement: tokio::sync::watch::Sender::default(),
        }
    }

    pub(crate) fn signal(&self, signal: Signal) {
        if let Signal::Arrangement(choice) = signal {
            self.arrangement.send_replace(Some(choice));
            return;
        }
        if let Signal::Output(label) = signal {
            *self.output.lock().unwrap() = Some(label);
        } else if self.signals.push(signal).is_err() {
            // Never silently drop a Stop behind other control messages.
            self.failed.store(true, Ordering::Release);
        }
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    /// Register the single consumer before reading any pending controls.
    pub fn wake_on_signal(&self) {
        let _ = self.worker.set(thread::current());
    }

    pub fn take_output(&self) -> Option<Option<String>> {
        self.output.lock().unwrap().take()
    }

    pub fn arrangements(&self) -> tokio::sync::watch::Receiver<Option<audio::Arrangement>> {
        self.arrangement.subscribe()
    }

    pub fn has_signal(&self) -> bool {
        !self.signals.is_empty()
    }

    pub(crate) fn receive(&self, bytes: Bytes) {
        if let Some(header) = Header::decode(&bytes)
            && self
                .packets
                .force_push(Packet {
                    header,
                    opus: bytes.slice(audio::HEADER_LEN..),
                })
                .is_some()
        {
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Packets evicted by a full receiver queue since the worker last read it.
    pub fn take_evictions(&self) -> u64 {
        self.evictions.swap(0, Ordering::Relaxed)
    }

    pub fn next_signal(&self) -> Result<Option<Signal>> {
        ensure!(
            !self.failed.load(Ordering::Acquire),
            "audio control queue overflow"
        );
        Ok(self.signals.pop())
    }

    pub fn next_packet(&self) -> Option<Packet> {
        self.packets.pop()
    }
}

impl Session {
    /// A queue belongs to a single negotiated session, even after a reconnect.
    pub fn audio(&self) -> Option<&Inbox> {
        self.audio.as_deref()
    }

    pub fn is_closed(&self) -> bool {
        !self.is_active() || self.conn.close_reason().is_some()
    }

    /// False means transient congestion. Advance the sequence number anyway
    /// so that the decoder sees a gap rather than a late burst of audio.
    pub fn send_audio(&self, header: Header, opus: &[u8]) -> Result<bool> {
        ensure!(
            self.audio.is_some(),
            "audio sharing is unavailable for this peer"
        );
        ensure!(self.is_active(), "audio session ended");
        let packet = header.encode(opus).context("invalid Opus packet length")?;
        if self.conn.datagram_send_buffer_space() < INPUT_RESERVE + packet.len() {
            return Ok(false);
        }
        self.conn
            .send_datagram(packet.into())
            .context("sending audio datagram")?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    #[test]
    fn drop_oldest_media_and_fail_closed_on_signal_overflow() {
        let inbox = Inbox::new();
        let stream = NonZeroU64::MIN;
        for seq in 0..30 {
            inbox.receive(Header { stream, seq }.encode(&[1]).unwrap().into());
        }
        assert_eq!(inbox.take_evictions(), 30 - PACKETS as u64);
        assert_eq!(inbox.take_evictions(), 0);
        assert_eq!(inbox.next_packet().unwrap().header.seq, 30 - PACKETS as u32);
        for _ in 0..SIGNALS {
            inbox.signal(Signal::Offer(stream));
        }
        inbox.signal(Signal::Stop(stream));
        assert!(inbox.next_signal().is_err());
    }
}
