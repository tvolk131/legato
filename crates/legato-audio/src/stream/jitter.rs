//! All deadlines use the playback device's sample clock. Avoid wall-clock
//! timers, which would also count time spent stopped or waiting on the worker.

use super::PlayoutStats;
use std::collections::VecDeque;

const MIN_TARGET: usize = 3;
const MAX_TARGET: usize = 8;
const WINDOW: usize = 16;
const MAX_LOSS: usize = 3;

pub(super) struct Jitter {
    // Slots are consecutive wrapping sequence numbers starting at next.
    // Holes are explicit. The last slot always contains a packet.
    slots: VecDeque<Option<Box<[u8]>>>,
    next: u32,
    last_played: Option<u32>,
    running: bool,
    waited: usize,
    missing: usize,
    stable: usize,
    depth_error: f64,
    pub(super) stats: PlayoutStats,
}

impl Jitter {
    pub(super) fn new() -> Self {
        Self {
            slots: VecDeque::with_capacity(WINDOW),
            next: 0,
            last_played: None,
            running: false,
            waited: 0,
            missing: 0,
            stable: 0,
            depth_error: 0.0,
            stats: PlayoutStats {
                target_packets: MIN_TARGET,
                ..Default::default()
            },
        }
    }

    pub(super) fn stats(&self) -> PlayoutStats {
        PlayoutStats {
            buffered_packets: self.slots.len(),
            ..self.stats
        }
    }

    pub(super) fn running(&self) -> bool {
        self.running
    }

    pub(super) fn push(&mut self, seq: u32, packet: &[u8]) {
        // Signed distance orders wrapping sequence numbers within half a cycle.
        if self
            .last_played
            .is_some_and(|last| seq.wrapping_sub(last) as i32 <= 0)
        {
            self.stats.late += 1;
            return;
        }
        if self.running && self.missing > 0 && self.slots.is_empty() {
            // A dry queue followed by more audio indicates jitter. A gap
            // with subsequent packets already queued is ordinary loss.
            self.stats.target_packets = (self.stats.target_packets + 1).min(MAX_TARGET);
            if (seq.wrapping_sub(self.next) as i32) < 0 {
                // The sender's clock may have stopped during silence. Keep
                // the first new packet, even if we speculated past it.
                self.rebuffer();
            }
        }
        if !self.running && self.slots.is_empty() {
            self.next = seq;
        }
        let distance = seq.wrapping_sub(self.next) as i32;
        if distance < 0 {
            // Before startup, an older packet can still become the first.
            let earlier = distance.unsigned_abs() as usize;
            if self.running || earlier + self.slots.len() > WINDOW {
                self.stats.late += 1;
                return;
            }
            for _ in 0..earlier {
                self.slots.push_front(None);
            }
            self.next = seq;
        } else if distance as usize >= WINDOW {
            // A stalled worker or a large jump must not leave us playing stale
            // audio, allocating for the gap or decoding a long run of losses.
            let skip = distance as usize + 1 - self.stats.target_packets;
            self.slots.drain(..skip.min(self.slots.len()));
            self.next = self.next.wrapping_add(skip as u32);
            self.rebuffer();
            if self.slots.is_empty() {
                self.next = seq;
            }
            self.stats.resyncs += 1;
        }

        let i = seq.wrapping_sub(self.next) as usize;
        if i >= self.slots.len() {
            self.slots.resize_with(i + 1, || None);
        }
        if self.slots[i].is_some() {
            self.stats.duplicates += 1;
        } else {
            self.slots[i] = Some(packet.into());
        }
    }

    fn rebuffer(&mut self) {
        self.running = false;
        self.waited = 0;
        self.missing = 0;
        self.depth_error = 0.0;
        self.stats.correction_ppm = 0;
        while matches!(self.slots.front(), Some(None)) {
            self.slots.pop_front();
            self.next = self.next.wrapping_add(1);
        }
    }

    /// Skip at most the requested number of device frames. A short sound
    /// (even just one packet) must not wait indefinitely for more packets.
    pub(super) fn prime(&mut self, rate: u32, frames: usize) -> usize {
        if self.slots.is_empty() {
            return frames;
        }
        let delay = (self.stats.target_packets - 1) * rate as usize / 100;
        let skip = if self.slots.len() < self.stats.target_packets {
            frames.min(delay.saturating_sub(self.waited))
        } else {
            0
        };
        self.waited += skip;
        self.running = skip < frames;
        skip
    }

    /// Called once per 10 ms packet, independent of the device block size.
    pub(super) fn pop(&mut self) -> Option<Box<[u8]>> {
        // Smooth packet-sized steps over ~0.5 s. Each sustained extra packet
        // speeds playback by 0.2%, with a hard limit of 0.5% in either direction.
        let error = self.slots.len() as f64 - self.stats.target_packets as f64;
        self.depth_error += 0.02 * (error - self.depth_error);
        self.stats.correction_ppm =
            (self.depth_error * 2000.0).round().clamp(-5000.0, 5000.0) as i32;

        let packet = self.slots.pop_front().flatten();
        let seq = self.next;
        self.next = self.next.wrapping_add(1);
        if packet.is_some() {
            self.last_played = Some(seq);
            self.missing = 0;
            self.stable += 1;
            // Give back 10 ms after ten stable seconds.
            if self.stable == 1000 {
                self.stats.target_packets = (self.stats.target_packets - 1).max(MIN_TARGET);
                self.stable = 0;
            }
        } else {
            self.stable = 0;
            self.missing += 1;
            if self.missing == MAX_LOSS {
                self.rebuffer();
            }
        }
        packet
    }
}
