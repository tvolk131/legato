//! Export allowlist. No free-form strings, IDs, addresses, event data or logs.
//! Connection numbers are local ordinals. Reconnecting starts a new baseline.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use legato_net::{EndpointId, PathKind, Session, session::Traffic};
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;

use super::{Dashboard, Metric};
use crate::{ViewerStats, audio};

#[derive(Default)]
pub(super) struct Sampler {
    previous: HashMap<EndpointId, Baseline>,
    number: u64,
}

struct Baseline {
    session: Weak<Session>,
    number: u64,
    at: Instant,
    traffic: Traffic,
}

#[derive(Clone, Default, Serialize)]
pub(super) struct Sample {
    pub(super) connections: Vec<Connection>,
    pub(super) audio: Vec<Audio>,
    pub(super) video: Option<Video>,
}

#[derive(Clone, Serialize)]
pub(super) struct Connection {
    number: u64,
    route: Option<&'static str>,
    rtt_us: Option<u64>,
    lost_packets: u64,
    sent_bps: Option<u64>,
    received_bps: Option<u64>,
    input_write_p50_us: Option<u32>,
    input_write_p99_us: Option<u32>,
}

#[derive(Clone, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub(super) enum Audio {
    Sender {
        dropped: u64,
    },
    Playout {
        buffered_ms: u32,
        target_ms: u32,
        correction_ppm: i32,
        decoded: u64,
        concealed: u64,
        late: u64,
        dropped: u64,
    },
}

#[derive(Clone, Serialize)]
pub(super) struct Video {
    width: u32,
    height: u32,
    fps: f32,
    mbps: f32,
    received: u32,
    decoded: u32,
    published: u32,
    uploaded: u32,
    mac_us: u64,
    mac_max_us: u64,
    queue_us: u64,
    queue_max_us: u64,
    decode_us: u64,
    decode_max_us: u64,
    upload_us: Option<u64>,
    upload_max_us: Option<u64>,
    longest_gap_us: u64,
    skipped: u32,
    stale: u32,
}

fn us(duration: Duration) -> u64 {
    duration.as_micros() as u64
}

impl Sampler {
    pub(super) fn sample(
        &mut self,
        now: Instant,
        sessions: Vec<Arc<Session>>,
        audio: &watch::Receiver<audio::State>,
        viewer: &mut watch::Receiver<Option<ViewerStats>>,
    ) -> Sample {
        let mut connections = Vec::with_capacity(sessions.len());
        let mut previous = std::mem::take(&mut self.previous);
        for session in sessions {
            let weak = Arc::downgrade(&session);
            let last = previous
                .remove(&session.peer)
                .filter(|last| last.session.ptr_eq(&weak));
            let number = last.as_ref().map(|b| b.number).unwrap_or_else(|| {
                self.number += 1;
                self.number
            });
            let traffic = session.traffic();
            connections.push(Connection::measure(
                number,
                session.path(),
                traffic,
                last.map(|b| (now.duration_since(b.at), b.traffic)),
                session.take_input_write_us(),
            ));
            self.previous.insert(
                session.peer,
                Baseline {
                    session: weak,
                    number,
                    at: now,
                    traffic,
                },
            );
        }
        connections.sort_unstable_by_key(|connection| connection.number);
        Sample::latest(connections, audio, viewer)
    }
}

impl Sample {
    pub(super) fn latest(
        connections: Vec<Connection>,
        audio: &watch::Receiver<audio::State>,
        viewer: &mut watch::Receiver<Option<ViewerStats>>,
    ) -> Self {
        // Stats arrive only as frames decode. Do not report a previous frame's
        // rate again while the desktop stands still or the stream stalls.
        let video = viewer
            .has_changed()
            .unwrap_or(false)
            .then(|| *viewer.borrow_and_update())
            .flatten();
        if connections.is_empty() {
            return Sample::default();
        }
        Sample {
            connections,
            audio: Audio::active(&audio.borrow()),
            video: video.map(Video::from),
        }
    }
}

impl Connection {
    pub(super) fn measure(
        number: u64,
        path: Option<(PathKind, Duration)>,
        traffic: Traffic,
        last: Option<(Duration, Traffic)>,
        input_write_us: Option<[u32; 2]>,
    ) -> Self {
        let rate = |counter: fn(Traffic) -> u64| {
            let (period, previous) = last?;
            let bytes = counter(traffic).checked_sub(counter(previous))?;
            (!period.is_zero()).then(|| (bytes as f64 * 8.0 / period.as_secs_f64()).round() as u64)
        };
        Self {
            number,
            route: path.map(|(kind, _)| match kind {
                PathKind::Direct => "Direct",
                PathKind::Relay => "Relay",
            }),
            rtt_us: path.map(|(_, rtt)| us(rtt)),
            lost_packets: traffic.lost_packets,
            sent_bps: rate(|t| t.sent_bytes),
            received_bps: rate(|t| t.received_bytes),
            input_write_p50_us: input_write_us.map(|pair| pair[0]),
            input_write_p99_us: input_write_us.map(|pair| pair[1]),
        }
    }
}

impl Audio {
    pub(super) fn active(state: &audio::State) -> Vec<Self> {
        let sending = state
            .outputs
            .iter()
            .any(|output| output.remote && state.selected.as_ref() == Some(&output.id));
        state
            .sources
            .iter()
            .filter(|source| source.active)
            .filter_map(|source| source.stats.as_ref())
            .map(|stats| {
                if sending {
                    Self::Sender {
                        dropped: stats.dropped,
                    }
                } else {
                    Self::Playout {
                        buffered_ms: stats.buffered_ms,
                        target_ms: stats.target_ms,
                        correction_ppm: stats.correction_ppm,
                        decoded: stats.decoded,
                        concealed: stats.concealed,
                        late: stats.late,
                        dropped: stats.dropped,
                    }
                }
            })
            .collect()
    }
}

impl From<ViewerStats> for Video {
    fn from(stats: ViewerStats) -> Self {
        Self {
            width: stats.width,
            height: stats.height,
            fps: stats.fps,
            mbps: stats.megabits_per_second,
            received: stats.received,
            decoded: stats.decoded,
            published: stats.published,
            uploaded: stats.uploaded,
            mac_us: us(stats.mac),
            mac_max_us: us(stats.mac_max),
            queue_us: us(stats.queue),
            queue_max_us: us(stats.queue_max),
            decode_us: us(stats.decode),
            decode_max_us: us(stats.decode_max),
            upload_us: (stats.uploaded > 0).then(|| us(stats.upload)),
            upload_max_us: (stats.uploaded > 0).then(|| us(stats.upload_max)),
            longest_gap_us: us(stats.longest_gap),
            skipped: stats.skipped,
            stale: stats.stale,
        }
    }
}

fn bandwidth(bps: u64) -> String {
    if bps < 1_000 {
        format!("{bps} bps")
    } else if bps < 1_000_000 {
        format!("{:.1} kbps", bps as f64 / 1e3)
    } else {
        format!("{:.2} Mbps", bps as f64 / 1e6)
    }
}

fn milliseconds(us: u64) -> String {
    format!("{:.2} ms", us as f64 / 1e3)
}

impl Sample {
    pub(super) fn dashboard(&self) -> Dashboard {
        let mut metrics = vec![];
        let mut add = |section: &str, label: &str, value: String| {
            metrics.push(Metric {
                section: section.into(),
                label: label.into(),
                value,
            });
        };
        for connection in &self.connections {
            let section = format!("Connection {}", connection.number);
            add(
                &section,
                "Path",
                connection.route.unwrap_or("Unknown").into(),
            );
            if let Some(rtt) = connection.rtt_us {
                add(&section, "Round trip", milliseconds(rtt));
            }
            add(
                &section,
                "QUIC packets lost",
                connection.lost_packets.to_string(),
            );
            if let (Some(tx), Some(rx)) = (connection.sent_bps, connection.received_bps) {
                add(
                    &section,
                    "Send / receive",
                    format!("{} / {}", bandwidth(tx), bandwidth(rx)),
                );
            }
            if let (Some(p50), Some(p99)) =
                (connection.input_write_p50_us, connection.input_write_p99_us)
            {
                add(
                    &section,
                    "Local input write",
                    format!("{p50} µs p50 · {p99} µs p99"),
                );
            }
        }
        for (index, audio) in self.audio.iter().enumerate() {
            match audio {
                Audio::Sender { dropped } => {
                    add("Audio sender", "Dropped packets", dropped.to_string())
                }
                Audio::Playout {
                    buffered_ms,
                    target_ms,
                    correction_ppm,
                    decoded,
                    concealed,
                    late,
                    dropped,
                } => {
                    let section = format!("Playback {}", index + 1);
                    add(
                        &section,
                        "Buffer / target",
                        format!("{buffered_ms} / {target_ms} ms"),
                    );
                    add(
                        &section,
                        "Clock correction",
                        format!("{correction_ppm:+} ppm"),
                    );
                    add(
                        &section,
                        "Decoded / concealed",
                        format!("{decoded} / {concealed}"),
                    );
                    add(&section, "Late / dropped", format!("{late} / {dropped}"));
                }
            }
        }
        if let Some(video) = &self.video {
            add(
                "Display",
                "Stream",
                format!("{}×{} · {:.1} fps", video.width, video.height, video.fps),
            );
            add("Display", "Video rate", format!("{:.2} Mbps", video.mbps));
            add("Display", "Capture to send", milliseconds(video.mac_us));
            add(
                "Display",
                "Queue / decode",
                format!(
                    "{} / {}",
                    milliseconds(video.queue_us),
                    milliseconds(video.decode_us)
                ),
            );
            if let Some(upload) = video.upload_us {
                add("Display", "Upload", milliseconds(upload));
            }
            add(
                "Display",
                "Longest frame gap",
                milliseconds(video.longest_gap_us),
            );
            add(
                "Display",
                "Skipped / stale",
                format!("{} / {}", video.skipped, video.stale),
            );
        }
        Dashboard { metrics }
    }
}
