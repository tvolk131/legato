//! Legato's engine: pairing state, settings, and the sharing loop, shared by the `legato`
//! CLI and the Legato app.
//!
//! An [`Engine`] owns the network node for the life of the process. Sharing (capturing
//! this machine's input for paired peers, or letting them drive this one) can be started
//! and stopped independently, and follows settings changes live. Native apps watch
//! [`desktop::State`] and handle one-shot [`desktop::Notification`]s separately.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use legato_net::{AudioOffer, EndpointId, Net, NetConfig, PathKind};
use legato_proto::{Os, Screens};
use tokio::sync::{mpsc, oneshot, watch};

pub mod arrange;
pub mod audio;
mod clipboard;
pub mod config;
pub mod desktop;
pub mod diagnostics;
pub mod extend;
pub mod files;
pub mod keys;
mod platform;
mod run;
mod screens;

pub use config::Config;
pub use extend::{Picture, ViewerFrame, ViewerStats};
pub use legato_net;

const SCREENS_FILE: &str = "screens.json";

/// Something that happened, for display or logging.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Sharing started or stopped.
    Sharing(bool),
    PeerConnected {
        id: EndpointId,
        name: String,
        os: Os,
        path: Option<(PathKind, Duration)>,
    },
    /// A connected peer's selected transport path changed (e.g. relay to direct).
    PeerPathChanged {
        id: EndpointId,
        path: Option<(PathKind, Duration)>,
    },
    /// A paired peer couldn't connect for a reason the user can act on.
    PeerIssue {
        id: EndpointId,
        issue: legato_net::PeerIssue,
    },
    PeerDisconnected {
        id: EndpointId,
        name: String,
        reason: String,
    },
    /// This machine's keyboard and mouse are driving `id` (or nothing, `None`).
    Controlling(Option<EndpointId>),
    /// A peer is driving this machine (or nothing, `None`).
    ControlledBy(Option<EndpointId>),
    /// A peer arranged this machine (its desk origin in the peer's desk space).
    PeerPlacedUs {
        id: EndpointId,
        offset: Option<legato_proto::Point>,
    },
    FilesSending {
        to: EndpointId,
        count: usize,
    },
    FilesSent {
        to: EndpointId,
        bytes: u64,
    },
    /// A whole batch of files arrived.
    FilesReceived(files::Received),
    /// A send or receive failed; keep the peer and reason available to the UI.
    FileTransferFailed {
        peer: EndpointId,
        sending: bool,
        reason: String,
    },
    /// The extra display from `id` went away; `reason` says why if it wasn't asked for.
    ExtendEnded {
        generation: u64,
        id: EndpointId,
        reason: String,
    },
    /// A settings problem worth showing, e.g. a peer with no position.
    Problem(String),
    /// The editor derives layout problems from current settings and displays.
    LayoutProblem(String),
    Notice(String),
    /// Sharing stopped because of an error.
    Error(String),
}

struct Sharing {
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

pub struct Engine {
    net: Net,
    audio_state: watch::Sender<audio::State>,
    audio: Arc<audio::Panel>,
    diagnostics: diagnostics::Diagnostics,
    /// Held for the engine's lifetime: only one Legato (app or CLI) per state directory,
    /// since they share an identity.
    _lock: std::fs::File,
    dir: PathBuf,
    config: watch::Sender<Config>,
    /// Serializes reading, editing, saving and publishing settings from every caller.
    config_update: Mutex<()>,
    desktop: watch::Sender<desktop::State>,
    pairing: Mutex<desktop::PairingTasks>,
    status: mpsc::UnboundedSender<Status>,
    events: tokio::sync::Mutex<mpsc::UnboundedReceiver<Status>>,
    sharing: Mutex<Option<Sharing>>,
    /// Held by a sharing task from before it starts sessions until its cleanup is done.
    /// Sharing started while an earlier run is still stopping waits for it, so that run's
    /// cleanup cannot stop the new run's sessions or commands.
    sharing_run: Arc<tokio::sync::Mutex<()>>,
    screens: watch::Receiver<Screens>,
    run_commands: Mutex<Option<tokio::sync::mpsc::UnboundedSender<run::RunCommand>>>,
    /// The latest picture of a Mac's extra display shown here, if any.
    viewer_frames: watch::Sender<Option<ViewerFrame>>,
    viewer_stats: watch::Sender<Option<ViewerStats>>,
    viewer_cursor: watch::Sender<legato_proto::CursorShape>,
}

impl Engine {
    /// Loads this machine's identity and settings and starts the network node.
    pub async fn start(home: Option<PathBuf>, app_version: &str) -> Result<Arc<Self>> {
        let mut config = NetConfig::for_this_machine(app_version);
        config.store_dir = home;
        Self::open(config).await
    }

    async fn open(net_config: NetConfig) -> Result<Arc<Self>> {
        let dir = match &net_config.store_dir {
            Some(dir) => dir.clone(),
            None => legato_net::store::default_dir()?,
        };
        let lock = lock(&dir)?;
        let net = Net::start(net_config).await?;
        let config = config::load(&net)?;
        let mut desktop = desktop::State {
            known: load_known_screens(&dir),
            ..Default::default()
        };
        desktop.refresh(&net);
        let (status, events) = mpsc::unbounded_channel();
        let audio_state = watch::Sender::default();
        let engine = Arc::new(Self {
            diagnostics: diagnostics::Diagnostics::default(),
            audio: audio::Panel::new(&net, audio_state.clone()),
            net,
            audio_state,
            _lock: lock,
            dir,
            config: watch::Sender::new(config),
            config_update: Mutex::new(()),
            status,
            sharing: Mutex::new(None),
            sharing_run: Arc::default(),
            desktop: watch::Sender::new(desktop),
            pairing: Mutex::default(),
            events: tokio::sync::Mutex::new(events),
            screens: screens::watch(local_screens(), local_screens, Duration::from_secs(1)),
            run_commands: Mutex::new(None),
            viewer_frames: watch::Sender::new(None),
            viewer_stats: watch::Sender::new(None),
            viewer_cursor: watch::Sender::new(legato_proto::CursorShape::Arrow),
        });
        engine.start_diagnostics();
        Ok(engine)
    }

    pub fn net(&self) -> &Net {
        &self.net
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config(&self) -> Config {
        self.config.borrow().clone()
    }

    /// Sends files and folders to a connected peer; they land in its Downloads folder.
    pub fn send_files(&self, to: EndpointId, paths: Vec<PathBuf>) -> Result<()> {
        self.run_command(run::RunCommand::SendFiles {
            to,
            session: self.net.session(to),
            paths,
            purpose: legato_proto::FilePurpose::Send,
        })
    }

    fn run_command(&self, command: run::RunCommand) -> Result<()> {
        let commands = self.run_commands.lock().unwrap();
        let Some(commands) = commands.as_ref() else {
            bail!("sharing isn't running");
        };
        commands
            .send(command)
            .map_err(|_| anyhow::anyhow!("sharing isn't running"))
    }

    /// Asks the Mac `to` for an extra display of about `width`×`height` pixels to show
    /// here, at the `[extend]` frame rate and quality. Frames arrive on
    /// [`Engine::viewer_frames`].
    /// Returns the generation to match against display status updates.
    pub fn extend(&self, to: EndpointId, width: u32, height: u32) -> Result<u64> {
        let request = self.config().extend.request_for(width, height);
        let generation = extend::Viewing::next_generation();
        self.run_command(run::RunCommand::Extend {
            to,
            session: self.net.session(to),
            request,
            generation,
        })?;
        Ok(generation)
    }

    /// Changes the size of the requested display (the window it's in was resized).
    pub fn resize_extend(&self, generation: u64, width: u32, height: u32) {
        let request = self.config().extend.request_for(width, height);
        let _ = self.run_command(run::RunCommand::ExtendResize {
            generation,
            request,
        });
    }

    /// Where the extra display is shown on this machine (the window or screen, in native
    /// coordinates), so the Mac can arrange it to match the desk.
    pub fn set_viewer_area(&self, generation: u64, area: Option<legato_proto::Rect>) {
        let _ = self.run_command(run::RunCommand::ViewerArea(generation, area));
    }

    /// Stops showing the extra display opened by this request.
    pub fn stop_extend(&self, generation: u64) {
        let _ = self.run_command(run::RunCommand::StopExtend { generation });
    }

    /// The window the extra display is drawn in (an `HWND` on Windows), so input over it
    /// goes to the Mac. `None` when it closes.
    pub fn set_viewer_window(&self, generation: u64, window: Option<u64>) {
        let _ = self.run_command(run::RunCommand::ViewerWindow(generation, window));
    }

    /// Pictures of the extra display shown here: the latest, or `None` when there's none.
    pub fn viewer_frames(&self) -> watch::Receiver<Option<ViewerFrame>> {
        self.viewer_frames.subscribe()
    }

    /// How the extra display shown here is streaming, updated twice a second.
    pub fn viewer_stats(&self) -> watch::Receiver<Option<ViewerStats>> {
        self.viewer_stats.subscribe()
    }

    /// Cursor shape changes, independent of video frames and pointer motion.
    pub fn viewer_cursor(&self) -> watch::Receiver<legato_proto::CursorShape> {
        self.viewer_cursor.subscribe()
    }

    /// Changes from the UI or a peer, including while sharing is stopped.
    pub fn config_updates(&self) -> watch::Receiver<Config> {
        self.config.subscribe()
    }

    /// Edits the latest settings as one transaction. Failed saves leave the published
    /// settings untouched; concurrent edits cannot overwrite each other's fields.
    pub fn update_config(&self, change: impl FnOnce(&mut Config)) -> Result<()> {
        self.try_update_config(|config| {
            change(config);
            Ok(())
        })
    }

    fn try_update_config(&self, change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
        let _update = self.config_update.lock().unwrap();
        let current = self.config();
        let mut config = current.clone();
        change(&mut config)?;
        if config != current {
            config::save(&self.dir, &config)?;
            self.config.send_replace(config);
        }
        Ok(())
    }

    /// Compare with the latest committed policy inside the settings transaction, not
    /// the sharing loop's possibly older snapshot.
    pub(crate) fn apply_control_mode(
        &self,
        mode: legato_proto::ControlMode,
        current: impl FnOnce() -> bool,
    ) -> Result<()> {
        // A wire policy can be relayed through machines with different pairings.
        // Never expand a prefix against the receiver's local list.
        let controller = mode
            .controller
            .as_deref()
            .map(str::parse::<EndpointId>)
            .transpose()
            .context("expected a full controller ID from peer")?;
        self.update_config(|c| {
            // EndpointId orders bytes just like their canonical hex strings.
            if current()
                && (mode.updated_at, controller) > (c.control.updated_at, c.control.controller)
            {
                c.control.controller = controller;
                c.control.updated_at = mode.updated_at;
            }
        })
    }

    /// A process runs one CLI or desktop. Its ordered log carries no pointer,
    /// media or metering traffic. The desktop reads current facts separately.
    pub async fn next_status(&self) -> Status {
        self.events
            .lock()
            .await
            .recv()
            .await
            .expect("engine holds the sender")
    }

    /// Current physical displays, refreshed even while sharing is stopped.
    pub fn screen_updates(&self) -> watch::Receiver<Screens> {
        self.screens.clone()
    }

    /// Starts sharing with all paired peers. Does nothing if already sharing.
    pub fn start_sharing(self: &Arc<Self>) -> Result<()> {
        self.start_run(true, None)
    }

    /// CLI routes are run-scoped and isolated from the desktop arrangement.
    /// Passing None never enables audio, even with a saved desktop arrangement.
    pub fn start_sharing_with_audio(self: &Arc<Self>, route: Option<audio::Route>) -> Result<()> {
        self.start_run(false, route)
    }

    fn start_run(self: &Arc<Self>, desktop: bool, route: Option<audio::Route>) -> Result<()> {
        if let Some(route) = &route {
            route.validate(&self.net)?;
        }
        let mut sharing = self.sharing.lock().unwrap();
        if sharing.as_ref().is_some_and(|s| !s.task.is_finished()) {
            if route.is_some() {
                bail!("stop sharing before changing the audio route");
            }
            return Ok(());
        }
        if self.net.paired_peers().is_empty() {
            bail!("no paired devices yet");
        }
        let (stop, stop_rx) = oneshot::channel();
        let engine = self.clone();
        let run = self.sharing_run.clone();
        let task = tokio::spawn(async move {
            let _run = run.lock_owned().await;
            engine.publish(Status::Sharing(true));
            if let Err(e) = engine.share(stop_rx, desktop, route).await {
                tracing::error!("sharing stopped: {e:#}");
                let _ = engine.status.send(Status::Error(format!("{e:#}")));
            }
            if desktop {
                engine.audio.stop();
            }
            engine.net.stop_sessions();
            engine.diagnostics.sessions_changed();
            engine.publish(Status::Sharing(false));
        });
        *sharing = Some(Sharing { stop, task });
        Ok(())
    }

    /// Stops sharing and waits until input is back to normal.
    pub async fn stop_sharing(&self) {
        let sharing = self.sharing.lock().unwrap().take();
        if let Some(sharing) = sharing {
            let _ = sharing.stop.send(());
            let _ = sharing.task.await;
        }
    }

    async fn share(
        self: &Arc<Self>,
        stop: oneshot::Receiver<()>,
        desktop: bool,
        route: Option<audio::Route>,
    ) -> Result<()> {
        let screens = self.screens.borrow().clone();
        let hello = legato_proto::Hello {
            protocol: legato_proto::PROTOCOL_VERSION,
            app_version: self.net.config().app_version.clone(),
            name: self.net.config().name.clone(),
            os: this_os(),
            screens: screens.clone(),
        };
        // Desktop peers negotiate the ability to change routes on the live
        // connection. No output name or audio is sent by negotiation.
        let (audio_offer, worker) = if desktop {
            (
                AudioOffer::AllPaired,
                Some(audio::Worker::desktop(
                    self.audio.clone(),
                    self.status.clone(),
                )?),
            )
        } else {
            (
                AudioOffer::Only(route.as_ref().map(audio::Route::peers).unwrap_or_default()),
                route
                    .map(|route| audio::Worker::start(route, self.status.clone()))
                    .transpose()?,
            )
        };
        let events = self.net.start_sessions_with_audio(hello, audio_offer);
        let ctx = Ctx {
            engine: self.clone(),
            config: self.config.subscribe(),
        };
        let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel();
        *self.run_commands.lock().unwrap() = Some(commands);
        let result = run::run(ctx, screens, events, command_rx, stop, worker.as_ref()).await;
        *self.run_commands.lock().unwrap() = None;
        if let Some(worker) = worker {
            worker.shutdown().await?;
        }
        result
    }

    fn remember_screens(&self, id: EndpointId, screens: &Screens) -> bool {
        self.desktop.send_if_modified(|s| {
            if s.known.get(&id) == Some(screens) {
                return false;
            }
            s.known.insert(id, screens.clone());
            true
        })
    }

    fn save_known_screens(&self) {
        let known = self.desktop.borrow().known.clone();
        let by_id: HashMap<String, &Screens> =
            known.iter().map(|(k, v)| (k.to_string(), v)).collect();
        if let Ok(json) = serde_json::to_vec_pretty(&by_id)
            && let Err(e) = std::fs::write(self.dir.join(SCREENS_FILE), json)
        {
            tracing::warn!("couldn't save peer displays: {e}");
        }
    }
}

/// What the platform sharing loops get from the engine.
pub(crate) struct Ctx {
    pub(crate) engine: Arc<Engine>,
    pub(crate) config: watch::Receiver<Config>,
}

impl Ctx {
    pub(crate) fn status(&self, status: Status) {
        if matches!(
            status,
            Status::PeerConnected { .. } | Status::PeerDisconnected { .. }
        ) {
            self.engine.diagnostics.sessions_changed();
        }
        self.engine.publish(status);
    }
}

fn lock(dir: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("legato.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!("Legato is already running (the app or `legato run`); quit it first")
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn load_known_screens(dir: &Path) -> HashMap<EndpointId, Screens> {
    let Ok(bytes) = std::fs::read(dir.join(SCREENS_FILE)) else {
        return HashMap::new();
    };
    let by_id: HashMap<String, Screens> = serde_json::from_slice(&bytes).unwrap_or_default();
    by_id
        .into_iter()
        .filter_map(|(k, v)| Some((k.parse().ok()?, v)))
        .collect()
}

/// This machine's displays.
pub fn local_screens() -> Screens {
    #[cfg(target_os = "macos")]
    return legato_macos::screens();
    #[cfg(windows)]
    return legato_windows::screens();
    #[cfg(not(any(target_os = "macos", windows)))]
    Screens {
        displays: vec![],
        native_per_desk: 1.0,
    }
}

pub fn this_os() -> Os {
    if cfg!(target_os = "macos") {
        Os::MacOs
    } else {
        Os::Windows
    }
}

/// " (direct, 1.2 ms)" or " (via relay, 60 ms: …)", for messages.
pub fn describe_path(path: Option<(PathKind, Duration)>) -> String {
    match path {
        Some((PathKind::Direct, rtt)) => format!(" (direct, {:.1} ms)", rtt.as_secs_f64() * 1000.0),
        Some((PathKind::Relay, rtt)) => format!(
            " (via relay, {:.0} ms: expect lag until a direct path is found)",
            rtt.as_secs_f64() * 1000.0
        ),
        None => String::new(),
    }
}

/// "1.5 MB" and the like.
pub fn human_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["bytes", "KB", "MB", "GB"] {
        if value < 1000.0 || unit == "GB" {
            return if unit == "bytes" {
                format!("{bytes} bytes")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1000.0;
    }
    unreachable!()
}

/// Short, actionable text for a paired peer's connection issue, for device rows in the UI.
pub fn describe_peer_issue(issue: &legato_net::PeerIssue) -> String {
    match issue {
        legato_net::PeerIssue::ProtocolMismatch { peer_version, .. }
        | legato_net::PeerIssue::FeatureMismatch { peer_version, .. } => format!(
            "Can't connect · Running Legato {peer_version}. Update both devices to the same version."
        ),
        legato_net::PeerIssue::NotPaired => {
            "Unpaired on the other device · Unpair here and pair both devices again.".into()
        }
    }
}

/// Human-readable text for a status event, for logs and the CLI.
pub fn describe(status: &Status, name_of: impl Fn(&EndpointId) -> String) -> Option<String> {
    Some(match status {
        Status::Sharing(true) => "Sharing started; waiting for paired devices.".into(),
        Status::Sharing(false) => "Sharing stopped.".into(),
        Status::PeerConnected { name, path, .. } => {
            format!("Connected to \"{name}\"{}.", describe_path(*path))
        }
        Status::PeerPathChanged { id, path } => {
            let detail = describe_path(*path);
            if detail.is_empty() {
                return None;
            }
            format!("Connection to \"{}\" is now{detail}.", name_of(id))
        }
        Status::PeerIssue { id, issue } => match issue {
            legato_net::PeerIssue::ProtocolMismatch {
                peer_protocol,
                peer_version,
                our_protocol,
            } => format!(
                "\"{}\" is running Legato {peer_version} (protocol {peer_protocol}), while this \
                 device uses protocol {our_protocol}. Update both to the same version.",
                name_of(id)
            ),
            legato_net::PeerIssue::FeatureMismatch {
                feature,
                peer_version,
            } => format!(
                "Legato {peer_version} on \"{}\" uses an incompatible {feature} protocol. Update both devices to the same version.",
                name_of(id)
            ),
            legato_net::PeerIssue::NotPaired => format!(
                "\"{}\" no longer recognizes this device. Unpair it here and pair both devices \
                 again.",
                name_of(id)
            ),
        },
        Status::PeerDisconnected { name, reason, .. } => {
            format!("Disconnected from \"{name}\": {reason}")
        }
        Status::Problem(p) | Status::LayoutProblem(p) | Status::Notice(p) => p.clone(),
        Status::Error(e) => format!("error: {e}"),
        Status::Controlling(Some(id)) => format!("Controlling \"{}\".", name_of(id)),
        Status::ControlledBy(Some(id)) => {
            format!("\"{}\" is controlling this machine.", name_of(id))
        }
        Status::FilesSending { count, to } => {
            format!("Sending {count} item(s) to \"{}\"…", name_of(to))
        }
        Status::FilesSent { to, bytes } => {
            format!("Sent {} to \"{}\".", human_bytes(*bytes), name_of(to))
        }
        Status::FilesReceived(r) => format!(
            "Received {} item(s) from \"{}\"{}.",
            r.paths.len(),
            name_of(&r.from),
            match r.purpose {
                legato_proto::FilePurpose::Clipboard => ", ready to paste".to_string(),
                _ => format!(" in {}", files::downloads_dir().display()),
            }
        ),
        Status::FileTransferFailed {
            peer,
            sending,
            reason,
        } => format!(
            "Couldn't {} \"{}\": {reason}",
            if *sending {
                "send files to"
            } else {
                "receive files from"
            },
            name_of(peer),
        ),
        Status::ExtendEnded { id, reason, .. } if !reason.is_empty() => {
            format!(
                "The extra display from \"{}\" closed: {reason}",
                name_of(id)
            )
        }
        Status::Controlling(None)
        | Status::ControlledBy(None)
        | Status::PeerPlacedUs { .. }
        | Status::ExtendEnded { .. } => {
            return None;
        }
    })
}

#[allow(dead_code)]
fn assert_engine_is_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<Engine>();
}

#[cfg(test)]
fn test_id(n: u8) -> EndpointId {
    iroh::SecretKey::from_bytes(&[n; 32]).public()
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod settings_tests;
