//! A passive, local view of active sessions. Only the typed measurements in
//! `sample` cross into history. UI strings and status events never enter a report.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::Engine;

mod sample;
use sample::{Sample, Sampler};

#[cfg(test)]
mod simulation;
#[cfg(test)]
mod tests;

const INTERVAL: Duration = Duration::from_secs(1);
const HISTORY: Duration = Duration::from_secs(30);
const MAX_SAMPLES: usize = 30;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Dashboard {
    pub metrics: Vec<Metric>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Metric {
    pub section: String,
    pub label: String,
    pub value: String,
}

#[derive(Default)]
pub(crate) struct Diagnostics {
    changed: watch::Sender<()>,
    live: watch::Sender<Dashboard>,
    history: Mutex<VecDeque<(Instant, Sample)>>,
}

impl Diagnostics {
    pub(crate) fn sessions_changed(&self) {
        self.changed.send_replace(());
    }

    // The next wake is a sample while connected, one final eviction after
    // disconnect, or no timer at all. Never replay missed samples after sleep.
    fn publish(&self, now: Instant, sample: Sample) -> Option<Instant> {
        let dashboard = sample.dashboard();
        let next = {
            let mut history = self.history.lock().unwrap();
            history.retain(|(at, _)| now.duration_since(*at) < HISTORY);
            if sample.connections.is_empty() {
                history.back().map(|(at, _)| *at + HISTORY)
            } else {
                if history.len() == MAX_SAMPLES {
                    history.pop_front();
                }
                history.push_back((now, sample));
                Some(now + INTERVAL)
            }
        };
        self.live.send_if_modified(|current| {
            if *current == dashboard {
                return false;
            }
            *current = dashboard;
            true
        });
        next
    }

    fn save(&self, downloads: &Path, now: Instant) -> Result<PathBuf> {
        #[derive(Serialize)]
        struct Entry {
            age_ms: u64,
            #[serde(flatten)]
            sample: Sample,
        }

        #[derive(Serialize)]
        struct Report {
            format_version: u32,
            legato_version: &'static str,
            protocol: u16,
            samples: Vec<Entry>,
        }

        // Snapshot under the lock, but do all serialization and I/O outside it.
        let samples = self
            .history
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(at, sample)| {
                let age = now.duration_since(*at);
                (age < HISTORY).then(|| Entry {
                    age_ms: age.as_millis() as u64,
                    sample: sample.clone(),
                })
            })
            .collect();
        let report = Report {
            format_version: 1,
            legato_version: env!("CARGO_PKG_VERSION"),
            protocol: legato_proto::PROTOCOL_VERSION,
            samples,
        };
        std::fs::create_dir_all(downloads)?;
        let mut file = tempfile::Builder::new()
            .prefix("Legato-diagnostics-")
            .suffix(".json")
            .tempfile_in(downloads)?;
        file.write_all(&serde_json::to_vec_pretty(&report)?)?;
        file.as_file().sync_all()?;
        Ok(file.keep()?.1)
    }
}

impl Engine {
    pub fn diagnostics_updates(&self) -> watch::Receiver<Dashboard> {
        self.diagnostics.live.subscribe()
    }

    /// The caller owns the blocking save. Never substitute a temporary directory
    /// or overwrite another export if the Downloads folder is unavailable.
    pub fn save_diagnostics(&self) -> Result<PathBuf> {
        let dirs = directories::UserDirs::new().context("Could not locate the user folder")?;
        let downloads = dirs.download_dir().context("Could not locate Downloads")?;
        self.diagnostics.save(downloads, Instant::now())
    }

    pub(crate) fn start_diagnostics(self: &Arc<Self>) {
        let mut changes = self.diagnostics.changed.subscribe();
        let audio = self.audio_updates();
        let mut viewer = self.viewer_stats();
        let engine = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut sampler = Sampler::default();
            let mut next = None;
            loop {
                // Neither a session nor the engine is held alive across a wait.
                if let Some(deadline) = next {
                    tokio::select! {
                        result = changes.changed() => if result.is_err() { return; },
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                } else if changes.changed().await.is_err() {
                    return;
                }
                let Some(engine) = engine.upgrade() else {
                    return;
                };
                let now = Instant::now();
                let sessions = engine.net.active_sessions();
                let sample = sampler.sample(now, sessions, &audio, &mut viewer);
                next = engine.diagnostics.publish(now, sample);
            }
        });
    }
}
