//! Device callbacks exchange only PCM with the route thread. No allocation,
//! codecs, network calls, device queries, or waits on the real-time thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use legato_audio::stream::Encoder;
use legato_audio::{AudioBackend, AudioStream, CaptureMode, Frame};
use rtrb::{Consumer, Producer, RingBuffer};

const CHUNK: usize = 256;
const CAPTURE_BLOCKS: usize = 32;
const OUTPUT_FRAMES: usize = 8192;

struct Block {
    frames: [Frame; CHUNK],
    used: usize,
    rate: u32,
}

pub(super) struct Capture<B: AudioBackend> {
    handle: B::Capture,
    input: Consumer<Block>,
    overrun: Arc<AtomicBool>,
    encoder: Encoder,
    next: u32,
    last: Option<Instant>,
    pub gain: f32,
    pub peak: f32,
}

impl<B: AudioBackend> Capture<B> {
    #[cfg(test)]
    pub(super) fn handle_mut(&mut self) -> &mut B::Capture {
        &mut self.handle
    }

    pub fn start() -> Result<Self> {
        let encoder = Encoder::new()?;
        let (mut tx, input) = RingBuffer::new(CAPTURE_BLOCKS);
        let overrun = Arc::new(AtomicBool::new(false));
        let lost = overrun.clone();
        let worker = thread::current();
        let handle = B::capture(CaptureMode::Mirror, move |samples, rate| {
            for frames in samples.chunks(CHUNK) {
                let mut block = Block {
                    frames: [[0.; 2]; CHUNK],
                    used: frames.len(),
                    rate,
                };
                block.frames[..frames.len()].copy_from_slice(frames);
                if tx.push(block).is_err() {
                    lost.store(true, Ordering::Release);
                    break;
                }
            }
            worker.unpark();
        })?;
        Ok(Self {
            handle,
            input,
            overrun,
            encoder,
            next: 0,
            last: None,
            gain: 1.,
            peak: 0.,
        })
    }

    pub fn check(&self) -> Result<()> {
        self.handle.check()
    }

    pub fn drain(&mut self, mut send: impl FnMut(u32, &[u8]) -> Result<()>) -> Result<()> {
        for _ in 0..CAPTURE_BLOCKS {
            if self.overrun.swap(false, Ordering::AcqRel) {
                // Only the consumer advances the read position. Discard the
                // stale backlog and restart after a gap in the capture clock.
                let count = self.input.slots();
                self.input.read_chunk(count)?.commit_all();
                self.encoder = Encoder::new()?;
                self.next = self.next.wrapping_add(1);
                self.last = None;
                break;
            }
            let Ok(mut block) = self.input.pop() else {
                break;
            };
            // Process loopback can stop producing packets entirely during
            // silence. Don't splice pre-silence PCM into a new burst.
            let now = Instant::now();
            if let Some(last) = self.last.replace(now) {
                let gap = now.duration_since(last);
                if gap > Duration::from_millis(150) {
                    self.encoder = Encoder::new()?;
                    self.next = self.next.wrapping_add((gap.as_millis() / 10) as u32);
                }
            }
            for sample in block.frames[..block.used].as_flattened_mut() {
                *sample *= self.gain;
                self.peak = self.peak.max(sample.abs());
            }
            let mut result = Ok(());
            self.encoder
                .push(&block.frames[..block.used], block.rate, |opus| {
                    if result.is_ok() {
                        result = send(self.next, opus);
                        self.next = self.next.wrapping_add(1);
                    }
                })?;
            result?;
        }
        Ok(())
    }
}

pub(super) struct Playback<B: AudioBackend> {
    handle: B::Playback,
    /// The physical device sets the clock, including after irregular callbacks.
    demand: Arc<AtomicU64>,
    output: Producer<Frame>,
    flush: Arc<AtomicBool>,
    rate: u32,
}

impl<B: AudioBackend> Playback<B> {
    #[cfg(test)]
    pub(super) fn handle_mut(&mut self) -> &mut B::Playback {
        &mut self.handle
    }

    pub fn start(id: &str) -> Result<Self> {
        let demand = Arc::new(AtomicU64::new(0));
        let (output, mut rx) = RingBuffer::new(OUTPUT_FRAMES);
        let flush = Arc::new(AtomicBool::new(false));
        let discard = flush.clone();
        let requested = demand.clone();
        let worker = thread::current();
        let handle = B::play(id, move |frames, rate| {
            let count = frames.len();
            if discard.load(Ordering::Acquire) {
                let queued = rx.slots();
                if let Ok(chunk) = rx.read_chunk(queued) {
                    chunk.commit_all();
                }
                discard.store(false, Ordering::Release);
            } else {
                // Leave any underrun at the backend's initial silence.
                let _ = rx.pop_partial_slice(frames);
            }
            requested.store(((rate as u64) << 32) | count as u64, Ordering::Release);
            worker.unpark();
        })?;
        Ok(Self {
            handle,
            demand,
            output,
            flush,
            rate: 0,
        })
    }

    pub fn check(&self) -> Result<()> {
        self.handle.check()
    }

    /// Never play samples left over from an old mix after removing a source.
    pub fn clear(&self) {
        self.flush.store(true, Ordering::Release);
    }

    pub fn fill(&mut self, mut mix: impl FnMut(&mut [Frame], u32) -> Result<()>) -> Result<()> {
        let demand = self.demand.load(Ordering::Acquire);
        if demand == 0 || self.flush.load(Ordering::Acquire) {
            return Ok(());
        }
        let rate = (demand >> 32) as u32;
        let count = demand as u32 as usize;
        ensure!(
            rate != 0 && count <= OUTPUT_FRAMES,
            "unsupported audio output format"
        );
        ensure!(
            self.rate == 0 || self.rate == rate,
            "audio output sample rate changed"
        );
        self.rate = rate;
        // Buffer a callback and at least 5 ms of scheduling slack. Cap
        // work per wake even if the callback drains the queue concurrently.
        let target = (count + (rate as usize / 200).max(count / 2)).min(OUTPUT_FRAMES);
        let queued = OUTPUT_FRAMES - self.output.slots();
        let mut needed = target.saturating_sub(queued);
        while needed > 0 {
            let mut scratch = [[0.; 2]; CHUNK];
            let n = needed.min(CHUNK);
            mix(&mut scratch[..n], rate)?;
            self.output.push_entire_slice(&scratch[..n])?;
            needed -= n;
        }
        Ok(())
    }
}
