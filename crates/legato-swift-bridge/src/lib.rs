//! The C ABI behind the native macOS app (`native/macos`).
//!
//! Swift reads state as a JSON [`Snapshot`] and sends JSON [`Command`]s. Rust calls the
//! observer registered with [`legato_set_observer`] when the snapshot may have changed;
//! calls are coalesced until Swift takes the next snapshot. There is one engine per
//! process. Swift must free every returned string exactly once with [`legato_free`].
#![cfg(target_os = "macos")]

use anyhow::{Context, Result, bail};
use legato_engine::{
    Engine, audio,
    config::{Config, Key, KeyMapping, Remap, Target},
    desktop::{Connection, Notification, Pairing, Setting},
    diagnostics::Dashboard,
    keys,
};
use legato_net::EndpointId;
use legato_proto::{Os, Point, Rect};
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use tokio::sync::watch;

/// The most notices kept for the log view; the window shows the latest.
const MAX_NOTICES: usize = 50;

// ---- What Swift reads ----

#[derive(Debug, Default, Serialize)]
pub struct Snapshot {
    pub ready: bool,
    /// Why the engine isn't running, if it failed to start.
    pub error: Option<String>,
    pub version: String,
    pub id: String,
    pub name: String,
    pub state_dir: String,
    pub sharing: bool,
    pub settings: Settings,
    pub paired: Vec<Device>,
    pub nearby: Vec<Device>,
    pub pairing: Option<Pairing>,
    pub notice: Option<Notice>,
    pub failures: Vec<String>,
    pub reveal: Option<Reveal>,
    pub arrangement: Arrangement,
}

#[derive(Debug, Default, Serialize)]
pub struct Settings {
    pub clipboard: bool,
    /// Swap Command and Control when this Mac's keyboard drives Windows.
    pub remap: bool,
    pub invert_wheel: bool,
    pub push_distance: f64,
    /// The configured controller's full ID, if one is set.
    pub controller: Option<EndpointId>,
    /// This Mac keyboard's own key mappings, applied on top of [`Settings::remap`].
    pub key_mappings: Vec<KeyMappingView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyMappingView {
    pub target: Target,
    pub from: String,
    pub from_label: String,
    pub to: String,
    pub to_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyOption {
    pub code: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyTargets {
    pub mac: Vec<KeyOption>,
    pub windows: Vec<KeyOption>,
}

#[derive(Debug, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Shown to people: "macOS" or "Windows".
    pub os: Option<&'static str>,
    pub connected: bool,
    /// How it's connected, e.g. "direct · 2 ms".
    pub path: Option<String>,
    /// Actionable reason this device couldn't connect, when disconnected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    /// This device's input is driving it, or its input is driving this device.
    pub active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Notice {
    /// Increases with every notice, so the same text twice still shows.
    pub id: u64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Reveal {
    /// Increases with every drop received, so Swift reveals each once.
    pub sequence: u64,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize)]
pub struct Arrangement {
    pub local: Vec<Rect>,
    pub local_primary: Option<usize>,
    pub peers: Vec<ArrangedPeer>,
    /// Why devices can't be arranged or reached yet.
    pub problems: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ArrangedPeer {
    pub id: String,
    pub name: String,
    pub placed: bool,
    pub displays: Vec<Rect>,
    pub primary: Option<usize>,
}

fn os_name(os: Os) -> &'static str {
    match os {
        Os::MacOs => "macOS",
        Os::Windows => "Windows",
    }
}

// ---- What Swift sends ----

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Audio {
        command: audio::Command,
    },
    SaveDiagnostics,
    Sharing {
        enabled: bool,
    },
    Pair {
        id: EndpointId,
    },
    ConfirmPair {
        accept: bool,
    },
    Unpair {
        id: EndpointId,
    },
    Setting(Setting),
    /// Drop a peer's displays with their top-left here (desk units); it snaps into place.
    Place {
        id: EndpointId,
        x: f64,
        y: f64,
    },
    SendFiles {
        id: EndpointId,
        paths: Vec<PathBuf>,
    },
    DismissFailure {
        index: usize,
    },
    DismissNotice,
    /// The Add a device sheet opened or closed. Pairing requests from other devices are
    /// accepted only while it's open.
    AddingDevice {
        open: bool,
    },
    /// Add (or replace) a key mapping for this Mac's keyboard.
    AddKeyMapping {
        target: Target,
        from: String,
        to: String,
    },
    /// Remove an existing key mapping for this Mac's keyboard.
    RemoveKeyMapping {
        target: Target,
        from: String,
        to: String,
    },
}

// ---- State ----

#[derive(Default)]
struct State {
    notices: Vec<Notice>,
    next_notice: u64,
    failures: Vec<String>,
    reveal: Option<Reveal>,
}

impl State {
    fn notify(&mut self, text: String) {
        tracing::info!("{text}");
        if self.notices.len() == MAX_NOTICES {
            self.notices.remove(0);
        }
        self.next_notice += 1;
        self.notices.push(Notice {
            id: self.next_notice,
            text,
        });
    }

    fn failed(&mut self, text: String) {
        tracing::warn!("{text}");
        if !self.failures.contains(&text) {
            self.failures.push(text);
        }
    }
}

type Shared = Arc<Mutex<State>>;

struct Bridge {
    engine: Arc<Engine>,
    state: Shared,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    audio: Option<PanelWatch<audio::State>>,
    diagnostics: Option<PanelWatch<Dashboard>>,
}

static BRIDGE: Mutex<Option<Bridge>> = Mutex::new(None);
static START_ERROR: Mutex<Option<String>> = Mutex::new(None);
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static OBSERVER: Mutex<Option<extern "C" fn()>> = Mutex::new(None);
/// Swift has been told about a change it hasn't taken a snapshot for yet.
static PENDING: AtomicBool = AtomicBool::new(false);

fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("legato-engine")
            .build()
            .expect("Tokio runtime")
    })
}

/// Locks, ignoring poisoning: one panicked call must not take the app down with it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Tells Swift the snapshot may have changed, once until it takes the next one.
fn changed() {
    if !PENDING.swap(true, Ordering::AcqRel)
        && let Some(observer) = *lock(&OBSERVER)
    {
        observer();
    }
}

fn encoded(value: &impl Serialize) -> *mut c_char {
    let json = serde_json::to_string(value).unwrap_or_else(|e| {
        serde_json::json!({"ok": false, "error": format!("encoding: {e}")}).to_string()
    });
    CString::new(json).expect("JSON escapes NUL").into_raw()
}

fn init_logging() {
    static LOGGING: OnceLock<()> = OnceLock::new();
    LOGGING.get_or_init(|| {
        let file = legato_net::store::default_dir().ok().and_then(|dir| {
            std::fs::create_dir_all(&dir).ok()?;
            // Keep the last run's log: after a crash, it's the one that says why.
            let path = dir.join("legato-app.log");
            let _ = std::fs::rename(&path, dir.join("legato-app.previous.log"));
            std::fs::File::create(path).ok()
        });
        let filter =
            tracing_subscriber::EnvFilter::try_from_env("LEGATO_LOG").unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new(
                    "error,legato=info,legato_engine=info,legato_net=info,legato_swift_bridge=info",
                )
            });
        if let Some(file) = file {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .try_init();
        }
        // The app has no console, so a crash would otherwise leave no trace.
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            tracing::error!(
                "crashed on thread {}: {info}",
                thread.name().unwrap_or("unnamed")
            );
            report(info);
        }));
    });
}

// ---- Engine events ----

fn format_path(path: Option<(legato_net::PathKind, std::time::Duration)>) -> Option<String> {
    let text = legato_engine::describe_path(path);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn on_notification(state: &Shared, event: Notification) {
    let mut s = lock(state);
    match event {
        Notification::Notice(text) => s.notify(text),
        Notification::TransferFailed(text) => s.failed(text),
        Notification::Received { message, reveal } => {
            s.notify(message);
            if !reveal.is_empty() {
                let sequence = s.reveal.as_ref().map_or(1, |r| r.sequence + 1);
                s.reveal = Some(Reveal {
                    sequence,
                    paths: reveal,
                });
            }
        }
        Notification::ExtendEnded { .. } => return,
    }
    drop(s);
    changed();
}

/// Starts networking, discovery and pairing, and resumes sharing with paired devices.
/// Returns false if the engine couldn't start; the snapshot's `error` says why. It can
/// be called again to retry. It does not ask for any macOS permission.
#[unsafe(no_mangle)]
pub extern "C" fn legato_start() -> bool {
    catch_unwind(start).unwrap_or_else(|_| {
        *lock(&START_ERROR) = Some("Legato failed to start. See the log for details.".into());
        false
    })
}

fn start() -> bool {
    init_logging();
    if lock(&BRIDGE).is_some() {
        return true;
    }
    let engine = match runtime().block_on(Engine::start(None, env!("CARGO_PKG_VERSION"))) {
        Ok(engine) => engine,
        Err(e) => {
            tracing::error!("couldn't start: {e:#}");
            *lock(&START_ERROR) = Some(format!("{e:#}"));
            changed();
            return false;
        }
    };
    *lock(&START_ERROR) = None;
    let state = Shared::default();
    let mut tasks = Vec::new();

    let (e, s) = (engine.clone(), state.clone());
    tasks.push(runtime().spawn(async move {
        loop {
            on_notification(&s, e.next_notification().await);
        }
    }));

    let mut desktop = engine.desktop_updates();
    // Settings and this Mac's displays change outside of status updates.
    let mut config = engine.config_updates();
    let mut screens = engine.screen_updates();
    tasks.push(runtime().spawn(async move {
        loop {
            tokio::select! {
                r = desktop.changed() => if r.is_err() { break },
                r = config.changed() => if r.is_err() { break },
                r = screens.changed() => if r.is_err() { break },
            }
            changed();
        }
    }));

    let _entered = runtime().enter();
    engine.discover(false);
    if !engine.desktop().paired.is_empty()
        && let Err(e) = engine.start_sharing()
    {
        lock(&state).notify(format!("{e:#}"));
    }
    *lock(&BRIDGE) = Some(Bridge {
        engine,
        state,
        tasks,
        audio: None,
        diagnostics: None,
    });
    changed();
    true
}

/// Registers the function to call when the snapshot may have changed, from any thread.
/// It should schedule [`legato_snapshot`] and return quickly. Null removes it.
#[unsafe(no_mangle)]
pub extern "C" fn legato_set_observer(observer: Option<extern "C" fn()>) {
    *lock(&OBSERVER) = observer;
    PENDING.store(false, Ordering::Release);
}

// The two live panels have independent subscriptions. A meter tick mustn't rebuild
// the desk, or serialize anything for a window that's closed or covered.
struct PanelWatch<T> {
    latest: watch::Receiver<T>,
    pending: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl<T: Clone + Send + Sync + 'static> PanelWatch<T> {
    #[allow(
        clippy::redundant_closure,
        reason = "Rust 1.99 requires a Rust closure to call an extern C function as Fn()"
    )]
    fn observe(updates: watch::Receiver<T>, observer: Option<extern "C" fn()>) -> Option<Self> {
        let notify = observer?;
        Some(Self::new(updates, move || notify()))
    }

    fn new(mut updates: watch::Receiver<T>, notify: impl Fn() + Send + 'static) -> Self {
        let latest = updates.clone();
        let pending = Arc::new(AtomicBool::new(false));
        let waiting = pending.clone();
        let task = runtime().spawn(async move {
            // Announce the initial value even if the channel never changes.
            loop {
                if !waiting.swap(true, Ordering::AcqRel) {
                    notify();
                }
                if updates.changed().await.is_err() {
                    break;
                }
            }
        });
        Self {
            latest,
            pending,
            task,
        }
    }

    fn snapshot(&self) -> T {
        self.pending.store(false, Ordering::Release);
        self.latest.borrow().clone()
    }
}

impl<T> Drop for PanelWatch<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start observing the mixer, or pass null to unsubscribe. Like the main
/// observer, callbacks can arrive on any thread and only signal a pending read.
#[unsafe(no_mangle)]
pub extern "C" fn legato_watch_audio(observer: Option<extern "C" fn()>) {
    let _ = catch_unwind(|| {
        if let Some(b) = lock(&BRIDGE).as_mut() {
            b.audio = PanelWatch::observe(b.engine.audio_updates(), observer);
        }
    });
}

/// Read the latest mixer state even without subscribing to live meter updates.
#[unsafe(no_mangle)]
pub extern "C" fn legato_audio_snapshot() -> *mut c_char {
    let state = catch_unwind(|| {
        let bridge = lock(&BRIDGE);
        let b = bridge.as_ref()?;
        Some(match &b.audio {
            Some(watch) => watch.snapshot(),
            None => b.engine.audio_updates().borrow().clone(),
        })
    });
    encoded(&state.unwrap_or_default())
}

/// Start observing the diagnostics dashboard, or pass null to unsubscribe.
#[unsafe(no_mangle)]
pub extern "C" fn legato_watch_diagnostics(observer: Option<extern "C" fn()>) {
    let _ = catch_unwind(|| {
        if let Some(b) = lock(&BRIDGE).as_mut() {
            b.diagnostics = PanelWatch::observe(b.engine.diagnostics_updates(), observer);
        }
    });
}

/// Returns the latest dashboard, or JSON null after unsubscribing.
#[unsafe(no_mangle)]
pub extern "C" fn legato_diagnostics_snapshot() -> *mut c_char {
    let state = catch_unwind(|| Some(lock(&BRIDGE).as_ref()?.diagnostics.as_ref()?.snapshot()));
    encoded(&state.unwrap_or_default())
}

// ---- Snapshots ----

fn settings(config: &Config) -> Settings {
    let key_mappings = config
        .keys
        .mappings
        .iter()
        .filter_map(|mapping| {
            let from = keys::name(mapping.from.0)?;
            let to = keys::name(mapping.to.0)?;
            Some(KeyMappingView {
                target: mapping.target,
                from,
                from_label: keys::label(mapping.from.0, Os::MacOs),
                to,
                to_label: keys::label(mapping.to.0, mapping.target.os()),
            })
        })
        .collect();
    Settings {
        clipboard: config.clipboard.enabled,
        remap: config.keys.remap == Remap::Auto,
        invert_wheel: config.scrolling.invert_wheel,
        push_distance: config.switching.push_distance,
        controller: config.control.controller,
        key_mappings,
    }
}

fn snapshot(engine: &Engine, state: &State) -> Snapshot {
    let desktop = engine.desktop();
    let config = engine.config();
    let editor = desktop.editor(&engine.screen_updates().borrow(), &config);
    let mut problems = editor.problems;
    for p in &desktop.paired {
        if desktop
            .known
            .get(&p.device.id)
            .is_none_or(|s| s.displays.is_empty())
        {
            problems.push(format!(
                r#"Waiting to connect to "{}" once to learn its displays."#,
                p.device.name
            ));
        }
    }
    let nearby = desktop
        .nearby
        .iter()
        .filter(|n| desktop.paired(&n.id).is_none())
        .map(|n| Device {
            id: n.id.to_string(),
            name: n.name.clone(),
            os: n.os.map(os_name),
            connected: false,
            path: None,
            issue: None,
            active: false,
        })
        .collect();
    Snapshot {
        ready: true,
        error: None,
        version: env!("CARGO_PKG_VERSION").into(),
        id: engine.net().id().to_string(),
        name: engine.net().config().name.clone(),
        state_dir: engine.dir().to_string_lossy().into_owned(),
        sharing: desktop.sharing,
        settings: settings(&config),
        paired: desktop
            .paired
            .iter()
            .map(|p| Device {
                id: p.device.id.to_string(),
                name: p.device.name.clone(),
                os: p.device.os.map(os_name),
                connected: p.connected(),
                path: match p.connection {
                    Connection::Connected(path) => format_path(path),
                    _ => None,
                },
                issue: match &p.connection {
                    Connection::Issue(text) => Some(text.clone()),
                    _ => None,
                },
                active: desktop.active == Some(p.device.id),
            })
            .collect(),
        nearby,
        pairing: desktop.pairing,
        notice: state.notices.last().cloned(),
        failures: state.failures.clone(),
        reveal: state.reveal.clone(),
        arrangement: Arrangement {
            local: editor.local,
            local_primary: editor.primary,
            peers: editor
                .peers
                .into_iter()
                .map(|p| ArrangedPeer {
                    id: p.id.to_string(),
                    name: p.name,
                    placed: p.placed,
                    displays: p.displays,
                    primary: p.primary,
                })
                .collect(),
            problems,
        },
    }
}

/// Returns a newly allocated JSON [`Snapshot`]. Free it using [`legato_free`].
#[unsafe(no_mangle)]
pub extern "C" fn legato_snapshot() -> *mut c_char {
    // Taken before reading, so a change while reading notifies again.
    PENDING.store(false, Ordering::Release);
    let result = catch_unwind(|| {
        let (engine, state) = match lock(&BRIDGE).as_ref() {
            Some(b) => (b.engine.clone(), b.state.clone()),
            None => {
                return Snapshot {
                    error: lock(&START_ERROR).clone(),
                    ..Snapshot::default()
                };
            }
        };
        let state = lock(&state);
        snapshot(&engine, &state)
    });
    match result {
        Ok(snapshot) => encoded(&snapshot),
        Err(_) => encoded(&Snapshot {
            error: Some("Legato couldn't read its state. See the log for details.".into()),
            ..Snapshot::default()
        }),
    }
}

// ---- Commands ----

fn command(command: Command, engine: Arc<Engine>, state: Shared) -> Result<Option<PathBuf>> {
    let _entered = runtime().enter();
    match command {
        Command::Audio { command } => engine.audio_command(command)?,
        Command::SaveDiagnostics => return engine.save_diagnostics().map(Some),
        Command::Sharing { enabled: true } => engine.start_sharing()?,
        Command::Sharing { enabled: false } => runtime().block_on(engine.stop_sharing()),
        Command::Pair { id } => engine.pair(id)?,
        Command::ConfirmPair { accept } => engine.confirm_pair(accept)?,
        Command::Unpair { id } => engine.forget(id)?,
        Command::Setting(setting) => engine.edit(setting)?,
        Command::Place { id, x, y } => engine.place(id, Point::new(x, y))?,
        Command::SendFiles { id, paths } => {
            if paths.is_empty() {
                bail!("select files or folders first");
            }
            if let Err(e) = engine.send_files(id, paths) {
                let name = engine.desktop().name_of(&id);
                lock(&state).failed(format!("Couldn't send files to \"{name}\": {e:#}"));
            }
        }
        Command::DismissFailure { index } => {
            let mut s = lock(&state);
            if index < s.failures.len() {
                s.failures.remove(index);
            }
        }
        Command::DismissNotice => lock(&state).notices.clear(),
        Command::AddingDevice { open } => engine.listen_for_pairing(open),
        Command::AddKeyMapping { target, from, to } => {
            let mapping = parse_key_mapping(target, &from, &to)?;
            engine.update_config(|c| c.add_key_mapping(mapping))?;
        }
        Command::RemoveKeyMapping { target, from, to } => {
            let mapping = parse_key_mapping(target, &from, &to)?;
            engine.update_config(|c| c.remove_key_mapping(mapping))?;
        }
    }
    Ok(None)
}

fn parse_key_mapping(target: Target, from: &str, to: &str) -> Result<KeyMapping> {
    let from = keys::from_name(from).with_context(|| format!("unknown key `{from}`"))?;
    let to = keys::from_name(to).with_context(|| format!("unknown key `{to}`"))?;
    Ok(KeyMapping {
        target,
        from: Key(from),
        to: Key(to),
    })
}

fn key_option(usage: u16, os: Os) -> Option<KeyOption> {
    Some(KeyOption {
        code: keys::name(usage)?,
        label: keys::label(usage, os),
    })
}

fn mac_key_option(keycode: u16) -> Option<KeyOption> {
    let usage = keys::hid_from_mac_keycode(keycode)?;
    key_option(usage, Os::MacOs)
}

fn key_targets() -> KeyTargets {
    KeyTargets {
        mac: keys::targets(Os::MacOs)
            .into_iter()
            .filter_map(|usage| key_option(usage, Os::MacOs))
            .collect(),
        windows: keys::targets(Os::Windows)
            .into_iter()
            .filter_map(|usage| key_option(usage, Os::Windows))
            .collect(),
    }
}

/// Converts a macOS virtual key code (`NSEvent.keyCode`) into its saved key name and
/// Mac keyboard label, as JSON `{"code":"…","label":"…"}` or `null` if unsupported.
/// Free the returned string with [`legato_free`].
#[unsafe(no_mangle)]
pub extern "C" fn legato_mac_key(keycode: u16) -> *mut c_char {
    let result = catch_unwind(|| mac_key_option(keycode)).unwrap_or(None);
    encoded(&result)
}

/// Returns the keys offered as key-mapping targets for Macs and Windows PCs, as JSON.
/// Free the returned string with [`legato_free`].
#[unsafe(no_mangle)]
pub extern "C" fn legato_key_targets() -> *mut c_char {
    let result = catch_unwind(key_targets).unwrap_or(KeyTargets {
        mac: Vec::new(),
        windows: Vec::new(),
    });
    encoded(&result)
}

#[derive(Serialize)]
struct Reply {
    ok: bool,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
}

/// Runs a JSON [`Command`] and returns a JSON reply, `{"ok":true}` or
/// `{"ok":false,"error":"…"}`. Free it using [`legato_free`].
///
/// # Safety
/// `input` must be null or a NUL-terminated string that stays readable for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn legato_command(input: *const c_char) -> *mut c_char {
    let run = || -> Result<Option<PathBuf>> {
        if input.is_null() {
            bail!("null command");
        }
        // SAFETY: the caller supplies a valid C string for the duration of this call.
        let input = unsafe { CStr::from_ptr(input) }.to_str()?;
        let cmd: Command = serde_json::from_str(input)?;
        let (engine, state) = {
            let bridge = lock(&BRIDGE);
            let b = bridge.as_ref().context("Legato isn't running")?;
            (b.engine.clone(), b.state.clone())
        };
        command(cmd, engine, state)
    };
    let result = catch_unwind(AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error; see the log for details")));
    changed();
    encoded(&match result {
        Ok(path) => Reply {
            ok: true,
            error: None,
            path,
        },
        Err(e) => Reply {
            ok: false,
            error: Some(format!("{e:#}")),
            path: None,
        },
    })
}

/// Stops sharing and networking, returning native input before the app exits.
#[unsafe(no_mangle)]
pub extern "C" fn legato_shutdown() {
    let _ = catch_unwind(|| {
        *lock(&OBSERVER) = None;
        let Some(mut bridge) = lock(&BRIDGE).take() else {
            return;
        };
        bridge.audio = None;
        bridge.diagnostics = None;
        runtime().block_on(async {
            bridge.engine.listen_for_pairing(false);
            let _ = bridge.engine.confirm_pair(false);
            bridge.engine.stop_sharing().await;
            bridge.engine.net().clone().shutdown().await;
        });
        for task in bridge.tasks {
            task.abort();
        }
    });
}

/// # Safety
/// `string` must be null or a pointer returned by this library, not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn legato_free(string: *mut c_char) {
    if !string.is_null() {
        // SAFETY: ownership of this allocation is returned exactly once by the caller.
        drop(unsafe { CString::from_raw(string) });
    }
}

#[cfg(test)]
mod tests;
