//! Shared presentation model for the two native audio pickers.
//! IDs are opaque. Always send the ID from the row the user acted on.
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result, ensure};
use legato_net::{EndpointId, Net, NetConfig, PairedPeer};
use legato_proto::Os;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::{Output, Route};

mod arrangement;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct State {
    /// None means audio is off. Includes unavailable remembered selections in outputs.
    pub selected: Option<String>,
    pub outputs: Vec<Speaker>,
    pub sources: Vec<Source>,
    /// Short, user-facing routing or recovery instructions.
    pub status: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Speaker {
    pub id: String,
    /// Already qualified with the computer name.
    pub name: String,
    /// A remote output mirrors system playback, leaving the original audible.
    pub remote: bool,
    pub available: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub local: bool,
    /// Show an opt-in switch only if true. In sender mode the local source
    /// is always selected. Choosing Off revokes the route.
    pub selectable: bool,
    pub enabled: bool,
    pub volume: u8,
    pub muted: bool,
    /// 0..=100, post-gain peak.
    pub level: u8,
    pub active: bool,
    pub stats: Option<Stats>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Stats {
    pub buffered_ms: u32,
    pub target_ms: u32,
    pub correction_ppm: i32,
    pub decoded: u64,
    pub concealed: u64,
    pub late: u64,
    pub dropped: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Enumerate outputs on a system change or when refreshing the picker.
    Refresh,
    Off,
    Select {
        id: String,
    },
    Enable {
        id: String,
        enabled: bool,
    },
    Volume {
        id: String,
        volume: u8,
    },
    Mute {
        id: String,
        muted: bool,
    },
    Retry,
}

impl crate::Engine {
    pub fn audio_updates(&self) -> tokio::sync::watch::Receiver<State> {
        self.audio_state.subscribe()
    }

    pub fn audio_command(&self, command: Command) -> Result<()> {
        let devices = matches!(command, Command::Refresh | Command::Retry)
            .then(super::outputs)
            .transpose()
            .inspect_err(|_| self.audio.invalidate_default())?;
        self.audio.edit(command, devices)
    }
}

const LOCAL: &str = "local";
const DEVICE: &str = "device:";
const FOLLOW_MAC: &str = "mac-default";
const FILE: &str = "audio.json";

/// The choice is persistent. Only the resolved physical UID goes to playback.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalOutput<'a> {
    Pinned(&'a str),
    FollowMac,
}

impl<'a> LocalOutput<'a> {
    fn parse(id: &'a str) -> Option<Self> {
        if id == FOLLOW_MAC {
            return Some(Self::FollowMac);
        }
        id.strip_prefix(DEVICE)
            .filter(|id| !id.is_empty())
            .map(Self::Pinned)
    }

    fn resolve(self, devices: &[Output]) -> Option<&Output> {
        devices.iter().find(|d| match self {
            Self::Pinned(uid) => d.id == uid,
            Self::FollowMac => d.is_default,
        })
    }
}

// Include the pairing instance even in UI IDs. A stale menu item must not
// grant consent to a replacement pairing with the same name or public key.
fn key(peer: &PairedPeer) -> String {
    format!(
        "peer:{}:{}",
        peer.id,
        peer.pairing.as_deref().unwrap_or("legacy")
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Gain {
    volume: u8,
    muted: bool,
}

impl Default for Gain {
    fn default() -> Self {
        Self {
            volume: 100,
            muted: false,
        }
    }
}

impl Gain {
    fn linear(&self) -> f32 {
        if self.muted {
            0.
        } else {
            f32::from(self.volume) / 100.
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    selected: Option<String>,
    device_name: String,
    // Only enabled sources have a gain. Local monitoring stays explicit.
    sources: BTreeMap<String, Gain>,
    // Keep the last edit even for Off, so an offline peer cannot revive an old route.
    #[serde(default)]
    revisions: BTreeMap<String, NonZeroU64>,
    // Previous releases only wrote arrangements with this flag set.
    #[serde(default, skip_serializing, rename = "remember")]
    legacy_remember: Option<bool>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    owner: String,
    settings: Settings,
}

impl Settings {
    fn device(&self) -> Option<LocalOutput<'_>> {
        LocalOutput::parse(self.selected.as_deref()?)
    }

    fn clear(&mut self) {
        self.selected = None;
        self.device_name.clear();
        self.sources.clear();
    }

    fn mirror_to(&mut self, id: &str) {
        if self.selected.as_deref() != Some(id) {
            self.clear();
            self.sources.insert(LOCAL.into(), Gain::default());
            self.selected = Some(id.into());
        }
    }

    fn reconcile(&mut self, peers: &[PairedPeer]) {
        let known = |id: &str| peers.iter().any(|p| key(p) == id);
        self.revisions.retain(|k, _| known(k));
        match &self.selected {
            Some(_) if self.device().is_some() => {
                self.sources.retain(|k, _| k == LOCAL || known(k));
            }
            Some(id) if known(id) && self.sources.contains_key(LOCAL) => {
                self.sources.retain(|k, _| k == LOCAL);
            }
            _ => self.clear(),
        }
    }

    fn load(net: &Net) -> Result<Self> {
        let path = net.store().dir().join(FILE);
        let bytes = match std::fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            result => result?,
        };
        let Saved {
            owner,
            mut settings,
        } = serde_json::from_slice(&bytes)?;
        ensure!(
            owner == net.id().to_string()
                && settings.legacy_remember.take() != Some(false)
                && settings.sources.values().all(|s| s.volume <= 100),
            "invalid saved audio arrangement"
        );
        settings.reconcile(&net.paired_peers());
        ensure!(
            settings.device() != Some(LocalOutput::FollowMac) || net.config().os == Os::MacOs,
            "following the Mac output requires macOS"
        );
        Ok(settings)
    }

    fn save(&self, net: &Net) -> Result<()> {
        let path = net.store().dir().join(FILE);
        if self.selected.is_some() || !self.revisions.is_empty() {
            let data = serde_json::to_vec_pretty(&Saved {
                owner: net.id().to_string(),
                settings: self.clone(),
            })?;
            crate::config::save_atomic(&path, &data)
        } else {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => Ok(result?),
            }
        }
    }
}

/// A snapshot for the audio thread. Changes cancel a pending capture even
/// if the OS is still showing its permission prompt.
#[derive(Clone, Default)]
pub(super) struct Selection {
    pub route: Option<Route>,
    pub label: String,
    pub send_gain: f32,
    pub retry: u64,
    pub cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct Report {
    pub outputs: HashMap<EndpointId, String>,
    pub levels: HashMap<Option<EndpointId>, (u8, Stats)>,
    pub error: Option<String>,
}

#[derive(Default)]
struct Model {
    settings: Settings,
    // Worker reports replace meter values, not setup or persistence errors.
    problem: Option<String>,
    devices: Vec<Output>,
    report: Report,
    sharing: bool,
    retry: u64,
    worker: Option<thread::Thread>,
}

pub(crate) struct Panel {
    net: Net,
    model: Mutex<Model>,
    settings: watch::Sender<Settings>,
    runtime: tokio::runtime::Handle,
    state: watch::Sender<State>,
    pub(super) selection: watch::Sender<Selection>,
}

impl Panel {
    pub(crate) fn new(net: &Net, state: watch::Sender<State>) -> Arc<Self> {
        let mut model = Model::default();
        match Settings::load(net) {
            Ok(settings) => model.settings = settings,
            Err(e) => {
                tracing::warn!("ignored saved audio settings: {e:#}");
                model.problem =
                    Some("Saved audio settings could not be loaded. Audio is off.".into());
            }
        }
        let panel = Arc::new(Self {
            settings: watch::Sender::default(),
            runtime: tokio::runtime::Handle::current(),
            model: Mutex::new(model),
            net: net.clone(),
            state,
            selection: watch::Sender::default(),
        });
        panel.pairings_changed();
        panel
    }

    /// Refresh sources even when the mixer is idle and there are no meter reports.
    pub(crate) fn pairings_changed(&self) {
        self.publish(&mut self.model.lock().unwrap());
    }

    pub(super) fn start(&self, worker: thread::Thread, devices: Result<Vec<Output>>) {
        let mut model = self.model.lock().unwrap();
        model.sharing = true;
        model.worker = Some(worker);
        match devices {
            Ok(devices) => model.devices = devices,
            Err(e) => {
                model.devices.clear();
                model.report.error = Some(format!("Could not list speakers. {e:#}"));
            }
        }
        self.publish(&mut model);
    }

    pub(crate) fn stop(&self) {
        let mut model = self.model.lock().unwrap();
        model.worker = None;
        model.report = Report::default();
        model.sharing = false;
        self.publish(&mut model);
    }

    pub(super) fn report(&self, selection: &Selection, report: Report) -> bool {
        // Disk writes for a remembered selection must not stall playback.
        let Ok(mut model) = self.model.try_lock() else {
            return false;
        };
        if selection.cancelled.load(Ordering::Acquire) || !model.sharing {
            return false;
        }
        model.report = report;
        self.publish(&mut model);
        true
    }

    // A failed Core Audio query must not leave a previously selected speaker
    // playing after macOS has changed its default.
    fn invalidate_default(&self) {
        let mut model = self.model.lock().unwrap();
        if model.settings.device() == Some(LocalOutput::FollowMac) {
            model.devices.clear();
            self.publish(&mut model);
        }
    }

    pub(super) fn edit(&self, command: Command, devices: Option<Vec<Output>>) -> Result<()> {
        let mut model = self.model.lock().unwrap();
        let peers = self.net.paired_peers();
        let mut next = model.settings.clone();
        next.reconcile(&peers);
        if let Some(devices) = devices {
            model.devices = devices;
        }
        let off = matches!(command, Command::Off);
        let confirming = matches!(command, Command::Select { .. } | Command::Retry);
        match command {
            Command::Refresh => {
                self.publish(&mut model);
                return Ok(());
            }
            Command::Off => next.clear(),
            Command::Retry => model.retry = model.retry.wrapping_add(1),
            Command::Select { id } => {
                if let Some(device) = LocalOutput::parse(&id) {
                    ensure!(
                        device != LocalOutput::FollowMac || self.net.config().os == Os::MacOs,
                        "following the Mac output requires macOS"
                    );
                    let output = device
                        .resolve(&model.devices)
                        .context("Speaker is no longer available")?;
                    if next.device().is_none() {
                        next.clear();
                        // Auto-select only on entry. A speaker switch must respect
                        // an explicitly disabled or newly re-paired source.
                        if let [peer] = peers.as_slice() {
                            next.sources.insert(key(peer), Gain::default());
                        }
                    } else if next.device() != Some(device) {
                        next.sources.remove(LOCAL);
                    }
                    next.device_name = match device {
                        LocalOutput::Pinned(_) => output.name.clone(),
                        LocalOutput::FollowMac => String::new(),
                    };
                    next.selected = Some(id);
                } else {
                    ensure!(
                        peers.iter().any(|p| key(p) == id),
                        "Choose a paired computer"
                    );
                    next.mirror_to(&id);
                }
            }
            Command::Enable { id, enabled } => {
                let device = next.device().context("Choose a local speaker first")?;
                if id == LOCAL {
                    ensure!(
                        !enabled
                            || device
                                .resolve(&model.devices)
                                .is_some_and(|d| !d.is_default),
                        "Local apps already play on the default output"
                    );
                } else {
                    ensure!(
                        peers.iter().any(|p| key(p) == id),
                        "Choose a paired computer"
                    );
                }
                if enabled {
                    next.sources.entry(id).or_default();
                } else {
                    next.sources.remove(&id);
                }
            }
            Command::Volume { id, volume } => {
                ensure!(volume <= 100, "Volume must be between 0 and 100%");
                next.sources
                    .get_mut(&id)
                    .context("Enable that source first")?
                    .volume = volume;
            }
            Command::Mute { id, muted } => {
                next.sources
                    .get_mut(&id)
                    .context("Enable that source first")?
                    .muted = muted;
            }
        }
        next.record_changes(&model.settings, &peers, confirming);
        model.problem = None;
        self.commit(&mut model, next, off)
    }

    fn commit(&self, model: &mut Model, next: Settings, off: bool) -> Result<()> {
        if (next != model.settings || off)
            && let Err(e) = next.save(&self.net)
        {
            // Cancel even a failed edit and propagate Off to the paired
            // computers. Keep the revisions so a stale choice cannot return.
            model.settings = next;
            model.settings.clear();
            model.problem = Some("Audio stopped. Old settings may still apply on restart. Check storage and turn audio off again.".into());
            self.publish(model);
            return Err(e.context("Could not save audio settings"));
        }
        if next.selected != model.settings.selected || off {
            model.report.error = None;
            model.report.levels.clear();
        }
        model.settings = next;
        self.publish(model);
        Ok(())
    }

    fn publish(&self, model: &mut Model) {
        let peers = self.net.paired_peers();
        model.settings.reconcile(&peers);
        self.settings.send_if_modified(|old| {
            if old == &model.settings {
                return false;
            }
            old.clone_from(&model.settings);
            true
        });
        let (state, desired) = model.snapshot(self.net.config(), &peers);
        let changed = self.selection.send_if_modified(|old| {
            if old.route == desired.route
                && old.label == desired.label
                && old.send_gain == desired.send_gain
                && old.retry == desired.retry
            {
                return false;
            }
            old.cancelled.store(true, Ordering::Release);
            *old = desired;
            true
        });
        if changed && let Some(worker) = &model.worker {
            worker.unpark();
        }
        self.state.send_if_modified(|old| {
            if old == &state {
                return false;
            }
            *old = state;
            true
        });
    }
}

impl Model {
    fn snapshot(&self, config: &NetConfig, peers: &[PairedPeer]) -> (State, Selection) {
        let name = config.name.as_str();
        let settings = &self.settings;
        let mut state = State {
            selected: settings.selected.clone(),
            ..State::default()
        };
        let mut selection = Selection {
            retry: self.retry,
            ..Selection::default()
        };
        if config.os == Os::MacOs {
            let output = LocalOutput::FollowMac.resolve(&self.devices);
            state.outputs.push(Speaker {
                id: FOLLOW_MAC.into(),
                name: output.map_or_else(
                    || "Follow Mac output".into(),
                    |d| format!("Follow Mac output · {}", d.name),
                ),
                remote: false,
                available: output.is_some(),
            });
        }
        for device in &self.devices {
            state.outputs.push(Speaker {
                id: format!("{DEVICE}{}", device.id),
                name: format!("{name} · {}", device.name),
                remote: false,
                available: true,
            });
        }
        for peer in peers {
            let label = self
                .report
                .outputs
                .get(&peer.id)
                .map(String::as_str)
                .unwrap_or("System output");
            state.outputs.push(Speaker {
                id: key(peer),
                name: format!("{} · {label}", peer.name),
                remote: true,
                available: true,
            });
        }
        let source = |peer: Option<&PairedPeer>, selectable| {
            let id = peer.map_or_else(|| LOCAL.to_owned(), key);
            let gain = settings.sources.get(&id);
            let live = self
                .report
                .levels
                .get(&peer.map(|p| p.id))
                .filter(|_| gain.is_some());
            Source {
                id,
                name: peer.map_or(name, |p| &p.name).into(),
                local: peer.is_none(),
                selectable,
                enabled: gain.is_some(),
                volume: gain.map_or(100, |g| g.volume),
                muted: gain.is_some_and(|g| g.muted),
                level: live.map_or(0, |(level, _)| *level),
                active: live.is_some(),
                stats: live.map(|(_, stats)| stats.clone()),
            }
        };
        let status = if let Some(device) = settings.device() {
            let output = device.resolve(&self.devices);
            let monitor = output.is_some_and(|d| !d.is_default);
            let mut sources = HashMap::new();
            for peer in peers {
                let row = source(Some(peer), true);
                if let Some(gain) = settings.sources.get(&row.id) {
                    sources.insert(peer.id, gain.linear());
                }
                state.sources.push(row);
            }
            if monitor || settings.sources.contains_key(LOCAL) {
                state.sources.push(source(None, true));
            }
            if let Some(output) = output {
                if sources.is_empty() {
                    "Choose which paired computers to hear here."
                } else {
                    // Device names may contain control characters or exceed the
                    // wire bound. Never put a native ID on the connection.
                    for ch in output.name.trim().chars().filter(|ch| !ch.is_control()) {
                        if selection.label.len() + ch.len_utf8()
                            > legato_proto::audio::MAX_LABEL_BYTES
                        {
                            break;
                        }
                        selection.label.push(ch);
                    }
                    if selection.label.trim().is_empty() {
                        selection.label = "Selected output".into();
                    }
                    selection.route = Some(Route::Output {
                        id: output.id.clone(),
                        sources,
                        local_gain: settings
                            .sources
                            .get(LOCAL)
                            .filter(|_| monitor)
                            .map(Gain::linear),
                    });
                    if !monitor && settings.sources.contains_key(LOCAL) {
                        "Local mirroring paused. This is now the default output."
                    } else if state.sources.iter().any(|s| s.active) {
                        "Playing on the selected output."
                    } else {
                        "Waiting for connected sources…"
                    }
                }
            } else if let LocalOutput::Pinned(device) = device {
                state.outputs.insert(
                    0,
                    Speaker {
                        id: format!("{DEVICE}{device}"),
                        name: format!("{name} · {}", settings.device_name),
                        remote: false,
                        available: false,
                    },
                );
                "Output unavailable. Reconnect it and retry, or select another speaker."
            } else {
                "Waiting for a supported Mac output. Choose speakers or headphones in System Settings."
            }
        } else if let Some(peer) = peers
            .iter()
            .find(|p| settings.selected.as_ref() == Some(&key(p)))
        {
            state.sources.push(source(None, false));
            selection.send_gain = settings.sources[LOCAL].linear();
            if selection.send_gain == 0. {
                "Mirroring paused while muted."
            } else {
                selection.route = Some(Route::MirrorTo(peer.id));
                if state.sources[0].active {
                    "Mirroring system audio. Playback stays audible here."
                } else if self.report.outputs.contains_key(&peer.id) {
                    "Connecting to the selected output…"
                } else {
                    "Waiting for the other computer’s output…"
                }
            }
        } else {
            "Audio is off."
        };
        state.status = if settings.selected.is_some() && !self.sharing {
            "Start sharing to use audio.".into()
        } else {
            self.problem
                .clone()
                .or_else(|| self.report.error.clone())
                .unwrap_or_else(|| status.into())
        };
        (state, selection)
    }
}
