//! One explicit audio role at a time. A source can mirror to exactly
//! one paired peer. An output owner mixes selected sources on a single device.
//! Neither role is inferred from input ownership, the viewer, or discovery.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use legato_audio::AudioBackend;
pub use legato_audio::Output;
#[cfg(target_os = "macos")]
use legato_audio::mac::Backend;
use legato_audio::stream::Playout;
#[cfg(windows)]
use legato_audio::win::Backend;
use legato_net::{EndpointId, Session};
use legato_proto::Control;
use legato_proto::audio::{Header, Signal};
use tokio::sync::oneshot;

use crate::Status;
mod device;
mod live;
mod panel;
pub(crate) use panel::Panel;
pub use panel::{Command, Source, Speaker, State, Stats};
#[cfg(test)]
mod tests;
use device::{Capture, Playback};

const _: () =
    assert!(legato_audio::stream::MAX_PACKET_BYTES <= legato_proto::audio::MAX_PACKET_BYTES);
const HEALTH_INTERVAL: Duration = Duration::from_millis(250);
const START_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_millis(500);

pub fn outputs() -> Result<Vec<Output>> {
    Backend::outputs()
}

/// A run-scoped selection. Gains are linear in [0, 1]. Native device IDs
/// are always resolved locally. Local playback stays audible on sources.
#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    MirrorTo(EndpointId),
    Output {
        id: String,
        sources: HashMap<EndpointId, f32>,
        /// Explicitly mirror other apps on the output owner as well. Omit
        /// this when they already play through the selected device.
        local_gain: Option<f32>,
    },
}

impl Route {
    pub(crate) fn peers(&self) -> HashSet<EndpointId> {
        match self {
            Self::MirrorTo(peer) => HashSet::from([*peer]),
            Self::Output { sources, .. } => sources.keys().copied().collect(),
        }
    }

    pub(crate) fn validate(&self, net: &legato_net::Net) -> Result<()> {
        if let Self::Output {
            id,
            sources,
            local_gain,
        } = self
        {
            ensure!(!id.trim().is_empty(), "choose an audio output");
            ensure!(
                !sources.is_empty(),
                "choose at least one remote audio source"
            );
            ensure!(
                sources
                    .values()
                    .chain(local_gain)
                    .all(|gain| (0.0..=1.0).contains(gain)),
                "audio volume must be between 0 and 100%"
            );
        }
        for peer in self.peers() {
            ensure!(
                peer != net.id() && net.store().peer(&peer).is_some(),
                "select a paired remote device for audio"
            );
        }
        Ok(())
    }

    fn allows(&self, peer: EndpointId) -> bool {
        match self {
            Self::MirrorTo(sink) => *sink == peer,
            Self::Output { sources, .. } => sources.contains_key(&peer),
        }
    }
}

/// Owns non-Send native handles on one thread. The input loop only notifies
/// it of new connections. Device startup, permission prompts and encoding
/// cannot block input dispatch.
pub(crate) struct Worker {
    connections: mpsc::SyncSender<Arc<Session>>,
    stopping: Arc<AtomicBool>,
    thread: thread::Thread,
    finished: oneshot::Receiver<()>,
}

impl Worker {
    pub fn start(route: Route, status: tokio::sync::mpsc::UnboundedSender<Status>) -> Result<Self> {
        Self::spawn::<Backend>(route, status)
    }

    fn spawn<B: AudioBackend + 'static>(
        route: Route,
        status: tokio::sync::mpsc::UnboundedSender<Status>,
    ) -> Result<Self> {
        let fixed = panel::Selection {
            route: Some(route),
            send_gain: 1.,
            label: "Selected output".into(),
            ..panel::Selection::default()
        };
        Self::launch::<B>(fixed, None, status)
    }

    pub fn desktop(
        panel: Arc<Panel>,
        status: tokio::sync::mpsc::UnboundedSender<Status>,
    ) -> Result<Self> {
        Self::launch::<Backend>(panel::Selection::default(), Some(panel), status)
    }

    fn launch<B: AudioBackend + 'static>(
        fixed: panel::Selection,
        panel: Option<Arc<Panel>>,
        status: tokio::sync::mpsc::UnboundedSender<Status>,
    ) -> Result<Self> {
        let (connections, rx) = mpsc::sync_channel(32);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let (done, finished) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("legato-audio".into())
            .spawn(move || {
                live::run::<B>(fixed, panel, status, rx, &stop);
                let _ = done.send(());
            })?;
        Ok(Self {
            connections,
            stopping,
            thread: thread.thread().clone(),
            finished,
        })
    }

    pub fn connected(&self, session: &Arc<Session>) {
        if self.connections.try_send(session.clone()).is_err() {
            tracing::warn!("audio worker could not accept connection");
        }
        self.thread.unpark();
    }

    pub fn disconnected(&self) {
        self.thread.unpark();
    }

    pub fn request_stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.thread.unpark();
    }

    pub async fn shutdown(mut self) -> Result<()> {
        self.request_stop();
        // A system permission prompt can outlive the sharing run. Never
        // leave a blocking join behind on the runtime's shutdown path.
        match tokio::time::timeout(STOP_TIMEOUT, &mut self.finished).await {
            Ok(result) => result.context("audio worker panicked")?,
            Err(_) => tracing::warn!("audio worker is still in a native call after cancellation"),
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.request_stop();
    }
}

enum Phase<B: AudioBackend> {
    AwaitingOffer,
    Offered,
    Accepted,
    Sending(Box<Capture<B>>),
    Playing(Box<Playout>),
}

struct Link<B: AudioBackend> {
    session: Arc<Session>,
    id: Option<NonZeroU64>,
    phase: Phase<B>,
    deadline: Instant,
    gain: f32,
    dropped: u64,
}

impl<B: AudioBackend> Drop for Link<B> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.session.send(Control::Audio(Signal::Stop(id)));
        }
        if let Phase::Playing(player) = &self.phase {
            tracing::debug!(peer = %self.session.peer.fmt_short(), stats = ?player.stats(), "audio playout ended");
        }
        if self.dropped > 0 {
            tracing::info!(peer = %self.session.peer.fmt_short(), dropped = self.dropped, "audio packets dropped under congestion");
        }
    }
}

/// Optional local monitoring uses the same rate conversion and gain path.
/// No packets from this source are ever sent to a peer.
struct Local<B: AudioBackend> {
    capture: Capture<B>,
    player: Playout,
    gain: f32,
}

struct OutputDevice<B: AudioBackend> {
    playback: Playback<B>,
    local: Option<Local<B>>,
}

impl<B: AudioBackend> OutputDevice<B> {
    fn open(id: &str, local_gain: Option<f32>, stopping: impl Fn() -> bool) -> Result<Self> {
        let playback = Playback::start(id).context("opening the selected audio output")?;
        let local = if let Some(gain) = local_gain {
            ensure!(!stopping(), "audio cancelled");
            Some(Local {
                capture: Capture::start().context("mirroring local apps")?,
                player: Playout::new()?,
                gain,
            })
        } else {
            None
        };
        Ok(Self { playback, local })
    }

    fn fill(&mut self, check: bool, links: &mut HashMap<EndpointId, Link<B>>) -> Result<()> {
        if check {
            self.playback.check()?;
        }
        if let Some(local) = &mut self.local {
            if check {
                local.capture.check()?;
            }
            local
                .capture
                .drain(|seq, packet| local.player.push(seq, packet))?;
        }
        self.playback.fill(|out, rate| {
            if let Some(local) = &mut self.local {
                local.player.mix(out, rate, local.gain)?;
            }
            for link in links.values_mut() {
                if let Phase::Playing(player) = &mut link.phase {
                    player.mix(out, rate, link.gain)?;
                }
            }
            // Clamp once, after summing all participants.
            for sample in out.as_flattened_mut() {
                *sample = if sample.is_finite() {
                    sample.clamp(-1., 1.)
                } else {
                    0.
                };
            }
            Ok(())
        })
    }
}

struct Router<B: AudioBackend> {
    route: Route,
    status: tokio::sync::mpsc::UnboundedSender<Status>,
    links: HashMap<EndpointId, Link<B>>,
    output: Option<OutputDevice<B>>,
    error: Option<String>,
    failed: bool,
    cancelled: Arc<AtomicBool>,
}

impl<B: AudioBackend> Router<B> {
    fn new(route: Route, status: tokio::sync::mpsc::UnboundedSender<Status>) -> Self {
        Self {
            route,
            status,
            links: HashMap::new(),
            output: None,
            error: None,
            failed: false,
            cancelled: Arc::default(),
        }
    }

    fn connect(&mut self, session: Arc<Session>) {
        let peer = session.peer;
        if !self.route.allows(peer) || session.is_closed() {
            return;
        }
        if let Some(old) = self.links.remove(&peer) {
            self.update_mix(old.contributed());
        }
        let Some(inbox) = session.audio() else {
            let _ = self.status.send(Status::Problem(format!(
                "Audio unavailable with {}. Check the other computer’s version and sharing mode.",
                session.remote.name
            )));
            return;
        };
        // Exclude overflows from a prior stream on this session.
        inbox.take_evictions();
        let (phase, id, gain) = match &self.route {
            Route::MirrorTo(_) => {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                let id = NonZeroU64::new(NEXT.fetch_add(1, Ordering::Relaxed))
                    .unwrap_or(NonZeroU64::MIN);
                if !session.send(Control::Audio(Signal::Offer(id))) {
                    return;
                }
                (Phase::Offered, Some(id), 1.)
            }
            Route::Output { sources, .. } => (Phase::AwaitingOffer, None, sources[&peer]),
        };
        self.links.insert(
            peer,
            Link {
                session,
                id,
                phase,
                gain,
                deadline: Instant::now() + START_TIMEOUT,
                dropped: 0,
            },
        );
    }

    fn update_mix(&mut self, removed_audio: bool) {
        if !self
            .links
            .values()
            .any(|link| matches!(link.phase, Phase::Playing(_) | Phase::Accepted))
        {
            self.output = None;
        } else if removed_audio && let Some(device) = &self.output {
            device.playback.clear();
        }
    }

    fn tick(&mut self, check: bool, stop: &AtomicBool) {
        let before = self.links.len();
        let mut removed_audio = false;
        self.links.retain(|peer, link| {
            let keep = match link.pump(&self.route, &mut self.output, check, stop, &self.cancelled)
            {
                Ok(true) => true,
                Ok(false) => {
                    tracing::info!(peer = %peer.fmt_short(), "audio stopped");
                    false
                }
                Err(error) => {
                    if !stop.load(Ordering::Acquire) {
                        let message =
                            format!("Audio stopped for {}. {error:#}", link.session.remote.name);
                        self.error = Some(message.clone());
                        let _ = self.status.send(Status::Problem(message));
                    }
                    false
                }
            };
            removed_audio |= !keep && link.contributed();
            keep
        });
        if before != self.links.len() {
            self.update_mix(removed_audio);
        }
        if let Some(device) = &mut self.output
            && let Err(error) = device.fill(check, &mut self.links)
        {
            self.output = None;
            self.links.clear();
            self.failed = true;
            let message = format!("Audio output stopped. {error:#}");
            self.error = Some(message.clone());
            let _ = self.status.send(Status::Problem(message));
        }
    }
}

impl<B: AudioBackend> Link<B> {
    fn contributed(&self) -> bool {
        self.gain > 0.0 && matches!(&self.phase, Phase::Playing(p) if p.stats().decoded > 0)
    }

    fn pump(
        &mut self,
        route: &Route,
        output: &mut Option<OutputDevice<B>>,
        check: bool,
        stop: &AtomicBool,
        cancelled: &AtomicBool,
    ) -> Result<bool> {
        let stopping = || stop.load(Ordering::Acquire) || cancelled.load(Ordering::Acquire);
        let session = &self.session;
        if session.is_closed() || stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        // An edit may race a callback wake. Reconcile it on the next
        // iteration before doing more work on this link.
        if cancelled.load(Ordering::Acquire) {
            return Ok(true);
        }
        let inbox = session.audio().context("audio was not negotiated")?;
        // Drain queued revocations before opening a device. In particular,
        // an Accept followed by Stop must not trigger a recording prompt.
        let mut pending = None;
        while let Some(signal) = inbox.next_signal()? {
            if stop.load(Ordering::Acquire) || session.is_closed() {
                return Ok(false);
            }
            match signal {
                Signal::Stop(id) if self.id == Some(id) => {
                    self.id = None;
                    return Ok(false);
                }
                Signal::Offer(id) => {
                    ensure!(
                        matches!(route, Route::Output { .. }),
                        "Both devices are trying to send audio. Choose an output on one device."
                    );
                    ensure!(
                        matches!(self.phase, Phase::AwaitingOffer) && self.id.is_none(),
                        "unexpected second audio offer"
                    );
                    self.id = Some(id);
                    pending = Some(id);
                }
                Signal::Accept(id)
                    if self.id == Some(id) && matches!(self.phase, Phase::Offered) =>
                {
                    pending = Some(id);
                }
                Signal::Started(id)
                    if self.id == Some(id) && matches!(self.phase, Phase::Accepted) =>
                {
                    self.phase = Phase::Playing(Box::new(Playout::new()?));
                    tracing::info!(peer = %session.peer.fmt_short(), gain = self.gain, "playing peer audio");
                }
                // No signal can start capture except a matching acceptance
                // while this connection is in the locally offered state.
                _ => {}
            }
        }
        if let Some(id) = pending {
            if stopping() || session.is_closed() {
                return Ok(false);
            }
            match route {
                Route::Output {
                    id: device_id,
                    local_gain,
                    ..
                } => {
                    if output.is_none() {
                        *output = Some(OutputDevice::open(device_id, *local_gain, stopping)?);
                    }
                    if stopping()
                        || session.is_closed()
                        || Instant::now() >= self.deadline
                        || !session.send(Control::Audio(Signal::Accept(id)))
                    {
                        return Ok(false);
                    }
                    self.phase = Phase::Accepted;
                    self.deadline = Instant::now() + START_TIMEOUT;
                }
                Route::MirrorTo(_) => {
                    let capture = Capture::start().context("opening system playback capture")?;
                    if stopping()
                        || session.is_closed()
                        || Instant::now() >= self.deadline
                        || !session.send(Control::Audio(Signal::Started(id)))
                    {
                        return Ok(false);
                    }
                    self.phase = Phase::Sending(Box::new(capture));
                    tracing::info!(peer = %session.peer.fmt_short(), "mirroring system playback");
                }
            }
            // Recheck for a Stop received during a slow device open before
            // draining even the first captured block.
            return Ok(true);
        }
        match &mut self.phase {
            Phase::Sending(capture) => {
                if check {
                    capture.check()?;
                }
                let stream = self.id.context("missing audio stream ID")?;
                capture.gain = self.gain;
                capture.drain(|seq, packet| {
                    if !stopping() && !session.send_audio(Header { stream, seq }, packet)? {
                        self.dropped += 1;
                    }
                    Ok(())
                })?;
            }
            Phase::Playing(player) => {
                self.dropped += inbox.take_evictions();
                // Bound the amount of work a single peer can request per tick.
                for _ in 0..12 {
                    let Some(packet) = inbox.next_packet() else {
                        break;
                    };
                    if Some(packet.header.stream) == self.id {
                        // Invalid framing is counted by Playout. Leave the hole
                        // for loss concealment and keep subsequent good audio.
                        let _ = player.push(packet.header.seq, &packet.opus);
                    }
                }
            }
            _ => ensure!(
                Instant::now() < self.deadline,
                "Timed out waiting for audio. Select a source on one device and an output on the other."
            ),
        }
        Ok(true)
    }
}
