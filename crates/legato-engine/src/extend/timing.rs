use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct Uploads(Arc<Mutex<UploadWindow>>);

#[derive(Debug, Default)]
pub(super) struct UploadWindow {
    pub count: u32,
    pub total: Duration,
    pub worst: Duration,
}

impl Uploads {
    pub fn record(&self, delay: Duration) {
        let mut window = self.0.lock().unwrap();
        window.count += 1;
        window.total += delay;
        window.worst = window.worst.max(delay);
    }

    pub(super) fn take(&self) -> UploadWindow {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

pub(super) struct Delays {
    since: Instant,
    samples: Vec<Duration>,
}

impl Delays {
    pub fn new() -> Self {
        Self {
            since: Instant::now(),
            samples: Vec::new(),
        }
    }

    pub fn record(&mut self, track: u8, stage: &'static str, delay: Duration) {
        self.samples.push(delay);
        if self.samples.len() < 1024 && self.since.elapsed() < Duration::from_secs(5) {
            return;
        }
        let [p50, p95, p99] = percentiles(&mut self.samples);
        tracing::info!(
            track,
            stage,
            samples = self.samples.len(),
            p50_us = p50.as_micros() as u64,
            p95_us = p95.as_micros() as u64,
            p99_us = p99.as_micros() as u64,
            "Video stage delay"
        );
        self.samples.clear();
        self.since = Instant::now();
    }
}

fn percentiles(samples: &mut [Duration]) -> [Duration; 3] {
    samples.sort_unstable();
    [50, 95, 99].map(|percent| samples[(samples.len() * percent).div_ceil(100) - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_covers_short_windows_and_tails() {
        let mut samples: Vec<_> = (1..=100).rev().map(Duration::from_micros).collect();
        assert_eq!(
            percentiles(&mut samples),
            [50, 95, 99].map(Duration::from_micros)
        );
        assert_eq!(
            percentiles(&mut samples[..1]),
            [Duration::from_micros(1); 3]
        );
    }
}
