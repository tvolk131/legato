//! The Legato app: a tray icon plus a window for pairing, arranging and settings.

// No console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::sync::{Arc, Mutex, OnceLock};

use iced::futures::{SinkExt, Stream};
use iced::{Size, Subscription, Task, window};
use iced_m3::{Element, Theme};
use legato_engine::Engine;
use legato_engine::audio::Command;
use legato_engine::desktop::{Notification, Setting};
use legato_net::EndpointId;

mod audio;
mod editor;
mod icons;
mod keys;
mod model;
mod platform;
mod restart;
mod tray;
mod view;
mod viewer;

use model::{Device, Model, Page, Report};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Networking and input run on their own runtime, independent of the UI's executor.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("legato-engine")
            .build()
            .expect("starting the engine runtime")
    })
}

/// Runs the future `f` makes on the engine runtime, and resolves to its output.
///
/// `f` is called on the runtime, not here: the UI thread isn't in the runtime, and making
/// some futures outside it (a `tokio::time::sleep`) panics.
fn on_runtime<T, F>(f: impl FnOnce() -> F + Send + 'static) -> impl Future<Output = T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let handle = runtime().spawn(async move { f().await });
    async move { handle.await.expect("engine task panicked") }
}

/// Resolves after `delay`, for acting on the last of a burst of events.
fn after(delay: std::time::Duration) -> impl Future<Output = ()> {
    on_runtime(move || tokio::time::sleep(delay))
}

/// Native device enumeration and disk I/O must not block either event loop.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    runtime()
        .spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[derive(Debug, Clone)]
pub enum Message {
    Init,
    OpenWindow,
    WindowOpened(window::Id),
    WindowClosed(window::Id),
    Minimized(window::Id, bool),
    CancelDrag(window::Id),
    Tray(tray::Event),
    Quit,
    Page(Page),
    /// Expand or collapse the navigation rail.
    ToggleRail,
    ToggleSharing(bool),
    Sharing(Result<(), String>),
    DesktopChanged,
    Notification(Notification),
    ConfigChanged,
    ScreensChanged,
    AudioPicker(bool),
    AudioChanged,
    Audio(Command),
    AudioComplete(Result<(), String>),
    Volume(String, u8),
    VolumeReleased(String),
    DiagnosticsChanged,
    SaveDiagnostics,
    DiagnosticsSaved(Result<std::path::PathBuf, String>),
    /// Open or close the "Add a device" dialog.
    AddDevice(bool),
    Pair(EndpointId),
    ConfirmPair(bool),
    Unpair(EndpointId),
    ConfirmUnpair(bool),
    DropPeer(EndpointId, legato_proto::Point),
    PushDistance(f32),
    SaveSettings,
    Remap(bool),
    /// Open the dialog for adding a key mapping.
    AddKeyMapping,
    KeyMappingChanged(model::KeyMappingDraft),
    /// A key was pressed in a window while the dialog was waiting for one.
    KeyMappingPressed(window::Id, u16),
    /// Close the dialog, adding the mapping (`true`) or not.
    KeyMappingDone(bool),
    RemoveKeyMapping(legato_engine::config::KeyMapping),
    InvertWheel(bool),
    Autostart(bool),
    ControlMode(Option<EndpointId>),
    Clipboard(bool),
    SendFiles(EndpointId),
    FilesPicked(EndpointId, Vec<std::path::PathBuf>),
    FileDropped(std::path::PathBuf),
    FlushDrops,
    DismissNotice,
    DismissTransferFailure(String),
    /// Virtual monitor mode: show this Mac's extra display in a window here.
    ShowDisplay(EndpointId),
    StopDisplay,
    ViewerOpened(window::Id),
    ViewerHandle(window::Id, Option<u64>),
    /// The viewer has pictures to show (or has stopped having them).
    ViewerShowing(Option<u64>),
    /// Wake the UI even if neither video nor the local pointer moved. The view reads
    /// the latest watch value, so a queued notification cannot restore an old shape.
    ViewerCursorChanged,
    ToggleFullscreen(window::Id),
    Stats(bool),
    ToggleStats(window::Id),
    DisplayOptions(EndpointId),
    DisplayOptionsChanged(model::DisplayOptions),
    DisplayOptionsDone(bool),
    /// The viewer window moved (`position`) or was resized (`size`), in logical units.
    ViewerChanged(window::Id, Option<iced::Point>, Option<Size>),
    ViewerScale(window::Id, f32),
    /// No move or resize for a moment: act on the latest. Carries the change it's for.
    ViewerSettled(window::Id, u64),
    ViewerStats,
    /// The system's light or dark appearance, at startup and whenever it changes.
    SystemTheme(iced::theme::Mode),
}

/// The window showing a Mac's extra display.
struct Viewer {
    generation: u64,
    peer: EndpointId,
    window: window::Id,
    /// The Mac's pictures, and whether the first has come.
    pictures: viewer::Source,
    cursor: tokio::sync::watch::Receiver<legato_proto::CursorShape>,
    showing: bool,
    /// Repaints the window for each new picture, while it's open.
    repaint: Option<tokio::task::AbortHandle>,
    stats: Option<legato_engine::ViewerStats>,
    fullscreen: bool,
    /// Go full screen once open (full screen on a chosen display).
    full_screen_on_open: bool,
    /// The window's scale factor, position and size (logical), as last reported.
    scale: f32,
    position: Option<iced::Point>,
    size: Option<Size>,
    /// Counts moves and resizes, so only the last one in a burst is acted on.
    changes: u64,
    /// The display size last asked for.
    asked: (u32, u32),
}

impl Drop for Viewer {
    fn drop(&mut self) {
        if let Some(repaint) = self.repaint.take() {
            repaint.abort();
        }
    }
}

/// How long a window must stay put before its new size or place is acted on.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(500);

struct App {
    engine: Arc<Engine>,
    model: Model,
    window: Option<window::Id>,
    minimized: bool,
    tray: Option<tray::Tray>,
    next_notice: u64,
    /// Files dropped on the window, gathered into one send.
    dropped: Vec<std::path::PathBuf>,
    viewer: Option<Viewer>,
    /// Follows the system's appearance. Kept here because iced asks for the theme on every
    /// redraw: looking it up there must cost nothing.
    dark: bool,
}

/// Hashes by identity, so subscriptions can be keyed on the engine.
#[derive(Clone)]
struct EngineRef(Arc<Engine>);

impl std::hash::Hash for EngineRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

impl App {
    fn new(engine: Arc<Engine>) -> Self {
        let net = engine.net();
        let model = Model {
            page: Page::Devices,
            rail_expanded: false,
            this: Device {
                id: net.id(),
                name: net.config().name.clone(),
                os: Some(legato_engine::this_os()),
            },
            version: VERSION.into(),
            state_dir: engine.dir().display().to_string(),
            desktop: engine.desktop(),
            audio: audio::Panel::new(engine.audio_updates().borrow().clone()),
            diagnostics: engine.diagnostics_updates().borrow().clone(),
            report: Report::Idle,
            pairing: None,
            pairing_open: false,
            add_device_open: false,
            unpair: None,
            unpair_open: false,
            config: engine.config(),
            push_distance: None,
            local: engine.screen_updates().borrow().clone(),
            transfer_failures: Vec::new(),
            notice: None,
            autostart: platform::autostart_enabled(),
            viewing: None,
            display_options: None,
            display_options_open: false,
            key_mapping: None,
            key_mapping_open: false,
        };
        Self {
            engine,
            model,
            window: None,
            minimized: false,
            tray: None,
            next_notice: 0,
            dropped: Vec::new(),
            viewer: None,
            dark: false,
        }
    }

    fn boot(engine: Arc<Engine>) -> (Self, Task<Message>) {
        let app = Self::new(engine);
        let open = if std::env::args().any(|a| a == "--hidden") {
            Task::none()
        } else {
            Task::done(Message::OpenWindow)
        };
        let theme = iced::system::theme().map(Message::SystemTheme);
        (app, Task::batch([theme, Task::done(Message::Init), open]))
    }

    fn notify(&mut self, text: impl Into<String>) {
        self.next_notice += 1;
        self.model.notice = Some((self.next_notice, text.into()));
    }

    fn transfer_failed(&mut self, text: String) {
        if !self.model.transfer_failures.contains(&text) {
            self.model.transfer_failures.push(text);
        }
    }

    fn start_sharing(&self) -> Task<Message> {
        let engine = self.engine.clone();
        Task::perform(
            on_runtime(move || async move { engine.start_sharing().map_err(|e| format!("{e:#}")) }),
            Message::Sharing,
        )
    }

    fn show_page(&mut self, page: Page) {
        self.model.page = page;
        self.model.audio.drag = None;
        self.model.audio.picker_open = false;
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ScreensChanged => {
                self.model.local = self.engine.screen_updates().borrow().clone()
            }
            Message::ConfigChanged => self.model.config = self.engine.config(),
            Message::Init => {
                let _entered = runtime().enter();
                self.engine.discover(true);
                match tray::Tray::new(self.model.desktop.sharing, &self.model.audio.state) {
                    Ok(tray) => self.tray = Some(tray),
                    Err(e) => tracing::warn!("no tray icon: {e:#}"),
                }
                let startup = if self.model.desktop.paired.is_empty() {
                    Task::none()
                } else {
                    self.start_sharing()
                };
                // The sharing worker enumerates speakers at startup. Populate
                // the tray directly when there's no sharing run yet.
                if self.tray.is_some() && self.model.desktop.paired.is_empty() {
                    return Task::batch([startup, self.audio_command(Command::Refresh)]);
                }
                return startup;
            }
            Message::OpenWindow => {
                if let Some(id) = self.window {
                    if self.minimized {
                        return window::minimize(id, false).chain(window::gain_focus(id));
                    }
                    return window::gain_focus(id);
                }
                let (id, open) = window::open(window::Settings {
                    size: Size::new(920.0, 640.0),
                    min_size: Some(Size::new(640.0, 480.0)),
                    ..Default::default()
                });
                self.window = Some(id);
                platform::show_in_dock(true);
                return open.map(Message::WindowOpened);
            }
            Message::WindowOpened(_) => {}
            Message::WindowClosed(id) => {
                if self.window == Some(id) {
                    self.window = None;
                    self.minimized = false;
                    self.model.audio.drag = None;
                    self.model.audio.picker_open = false;
                    self.engine.listen_for_pairing(false);
                    self.model.add_device_open = false;
                    // And listening for a key to map.
                    self.model.key_mapping_open = false;
                    platform::show_in_dock(false);
                }
                if let Some(viewer) = self.viewer.take_if(|v| v.window == id) {
                    self.engine.stop_extend(viewer.generation);
                    self.model.viewing = None;
                }
            }
            Message::Minimized(id, minimized) => {
                if self.window == Some(id) {
                    self.minimized = minimized;
                }
            }
            Message::CancelDrag(id) => {
                if self.window == Some(id) {
                    self.model.audio.drag = None;
                }
            }
            Message::Tray(event) => match event {
                tray::Event::Open => return self.update(Message::OpenWindow),
                tray::Event::OpenAudio => {
                    self.show_page(Page::Audio);
                    return self.update(Message::OpenWindow);
                }
                tray::Event::Audio(command) => return self.audio_command(command),
                tray::Event::ToggleSharing => {
                    return self.update(Message::ToggleSharing(!self.model.desktop.sharing));
                }
                tray::Event::Quit => return self.update(Message::Quit),
            },
            Message::Quit => {
                let engine = self.engine.clone();
                return Task::perform(
                    on_runtime(move || async move {
                        engine.listen_for_pairing(false);
                        let _ = engine.confirm_pair(false);
                        engine.stop_sharing().await;
                        engine.net().clone().shutdown().await;
                    }),
                    |()| (),
                )
                .then(|()| iced::exit());
            }
            Message::Page(page) => self.show_page(page),
            Message::AudioPicker(open) => {
                self.model.audio.picker_open = open;
                if open {
                    return self.audio_command(Command::Refresh);
                }
            }
            Message::AudioChanged => self.sync_audio(),
            Message::Audio(command) => return self.audio_command(command),
            Message::AudioComplete(result) => return self.audio_complete(result),
            Message::Volume(id, volume) => self.model.audio.drag = Some((id, volume)),
            Message::VolumeReleased(id) => {
                if let Some(command) = self.model.audio.release(&id) {
                    return self.audio_command(command);
                }
            }
            Message::DiagnosticsChanged => {
                self.model.diagnostics = self.engine.diagnostics_updates().borrow().clone();
            }
            Message::SaveDiagnostics => {
                if self.model.report != Report::Saving {
                    self.model.report = Report::Saving;
                    let engine = self.engine.clone();
                    return Task::perform(
                        blocking(move || engine.save_diagnostics()),
                        Message::DiagnosticsSaved,
                    );
                }
            }
            Message::DiagnosticsSaved(result) => {
                self.model.report = match result {
                    Ok(path) => Report::Saved(path),
                    Err(error) => Report::Failed(error),
                }
            }
            Message::ToggleRail => self.model.rail_expanded = !self.model.rail_expanded,
            Message::ToggleSharing(on) => {
                if on {
                    return self.start_sharing();
                }
                let engine = self.engine.clone();
                return Task::perform(
                    on_runtime(move || async move {
                        engine.stop_sharing().await;
                        Ok(())
                    }),
                    Message::Sharing,
                );
            }
            Message::Sharing(Err(e)) => self.notify(format!("Couldn't start sharing: {e}")),
            Message::Sharing(Ok(())) => {}
            Message::Notification(event) => return self.notification(event),
            Message::DesktopChanged => {
                let next = self.engine.desktop();
                if next.sharing != self.model.desktop.sharing
                    && let Some(tray) = &self.tray
                {
                    tray.set_sharing(next.sharing);
                }
                let opening = next.pairing.is_some() && !self.model.pairing_open;
                self.model.pairing_open = next.pairing.is_some();
                if let Some(pairing) = &next.pairing {
                    self.model.pairing = Some(pairing.clone());
                }
                self.model.desktop = next;
                if opening {
                    self.engine.listen_for_pairing(false);
                    self.model.add_device_open = false;
                    if self.window.is_none() {
                        return self.update(Message::OpenWindow);
                    }
                }
            }
            Message::AddDevice(open) => {
                let _entered = runtime().enter();
                self.engine.listen_for_pairing(open);
                self.model.add_device_open = open;
            }
            Message::Pair(id) => {
                let _entered = runtime().enter();
                if let Err(e) = self.engine.pair(id) {
                    self.notify(format!("Couldn't pair: {e:#}"));
                }
                return self.update(Message::DesktopChanged);
            }
            Message::ConfirmPair(accept) => {
                let _entered = runtime().enter();
                if let Err(e) = self.engine.confirm_pair(accept) {
                    self.notify(format!("{e:#}"));
                }
                return self.update(Message::DesktopChanged);
            }
            Message::Unpair(id) => {
                self.model.unpair = self.model.desktop.paired(&id).map(|p| p.device.clone());
                self.model.unpair_open = self.model.unpair.is_some();
            }
            Message::ConfirmUnpair(accept) => {
                if !self.model.unpair_open {
                    return Task::none();
                }
                self.model.unpair_open = false;
                let Some(device) = self.model.unpair.as_ref().filter(|_| accept) else {
                    return Task::none();
                };
                let id = device.id;
                if let Err(e) = self.engine.forget(id) {
                    self.notify(format!("{e:#}"));
                }
                self.model.config = self.engine.config();
                return self.update(Message::DesktopChanged);
            }
            Message::DropPeer(id, top_left) => {
                let result = self.engine.place(id, top_left);
                self.saved(result);
            }
            Message::PushDistance(v) => self.model.push_distance = Some(v.into()),
            Message::SaveSettings => {
                if let Some(distance) = self.model.push_distance.take() {
                    self.edit(Setting::PushDistance(distance));
                }
            }
            Message::Remap(on) => self.edit(Setting::Remap(on)),
            Message::AddKeyMapping => {
                self.model.key_mapping = Some(model::KeyMappingDraft::new(self.model.this.os));
                self.model.key_mapping_open = true;
            }
            Message::KeyMappingChanged(draft) => {
                if self.model.key_mapping_open {
                    self.model.key_mapping = Some(draft);
                }
            }
            Message::KeyMappingPressed(window, key) => {
                // Only keys pressed in the window showing the dialog, not the viewer.
                if let Some(draft) = &mut self.model.key_mapping
                    && self.model.key_mapping_open
                    && draft.listening
                    && self.window == Some(window)
                {
                    draft.from = Some(key);
                    draft.listening = false;
                }
            }
            Message::KeyMappingDone(add) => {
                if !self.model.key_mapping_open {
                    return Task::none();
                }
                self.model.key_mapping_open = false;
                let mapping = self.model.key_mapping.as_ref().and_then(|d| d.mapping());
                let Some(mapping) = mapping.filter(|_| add) else {
                    return Task::none();
                };
                if !self.save_config(|c| c.add_key_mapping(mapping)) {
                    self.model.key_mapping_open = true;
                }
            }
            Message::RemoveKeyMapping(mapping) => {
                self.save_config(|c| c.remove_key_mapping(mapping));
            }
            Message::InvertWheel(on) => self.edit(Setting::InvertWheel(on)),
            Message::Autostart(on) => match platform::set_autostart(on) {
                Ok(()) => self.model.autostart = Some(on),
                Err(e) => self.notify(format!("Couldn't change login item: {e:#}")),
            },
            Message::ControlMode(controller) => self.edit(Setting::Controller(controller)),
            Message::Clipboard(on) => self.edit(Setting::Clipboard(on)),
            Message::SendFiles(id) => {
                let name = self.model.desktop.name_of(&id);
                return Task::perform(
                    async move {
                        rfd::AsyncFileDialog::new()
                            .set_title(format!("Send to \"{name}\""))
                            .pick_files()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|f| f.path().to_path_buf())
                            .collect::<Vec<_>>()
                    },
                    move |paths| Message::FilesPicked(id, paths),
                );
            }
            Message::FilesPicked(id, paths) => {
                if !paths.is_empty()
                    && let Err(e) = self.engine.send_files(id, paths)
                {
                    self.transfer_failed(format!(
                        "Couldn't send files to \"{}\": {e:#}",
                        self.model.desktop.name_of(&id)
                    ));
                }
            }
            Message::FileDropped(path) => {
                self.dropped.push(path);
                // Files dropped together arrive one event at a time; gather them first.
                return Task::perform(after(std::time::Duration::from_millis(200)), |()| {
                    Message::FlushDrops
                });
            }
            Message::FlushDrops => {
                if self.dropped.is_empty() {
                    return Task::none();
                }
                let paths = std::mem::take(&mut self.dropped);
                let target = self
                    .model
                    .desktop
                    .active
                    .filter(|id| self.model.desktop.paired(id).is_some_and(|p| p.connected()))
                    .or_else(|| self.model.connected().next().map(|p| p.device.id));
                match target {
                    Some(id) => {
                        if let Err(e) = self.engine.send_files(id, paths) {
                            self.transfer_failed(format!(
                                "Couldn't send files to \"{}\": {e:#}",
                                self.model.desktop.name_of(&id)
                            ));
                        }
                    }
                    None => self.transfer_failed("Connect a device first to send it files.".into()),
                }
            }
            Message::DismissNotice => self.model.notice = None,
            Message::DismissTransferFailure(text) => {
                self.model.transfer_failures.retain(|p| p != &text)
            }
            Message::SystemTheme(mode) => self.dark = mode == iced::theme::Mode::Dark,
            Message::ShowDisplay(peer) => {
                if let Some(viewer) = &self.viewer {
                    return window::gain_focus(viewer.window);
                }
                if self.model.config.extend.placement.is_none() {
                    // First time: ask where and how.
                    return self.update(Message::DisplayOptions(peer));
                }
                return self.start_display(peer);
            }
            Message::DisplayOptions(peer) => {
                self.model.display_options = Some(model::DisplayOptions::from_config(
                    peer,
                    &self.model.config.extend,
                ));
                self.model.display_options_open = true;
            }
            Message::DisplayOptionsChanged(options) => self.model.display_options = Some(options),
            Message::DisplayOptionsDone(show) => {
                self.model.display_options_open = false;
                let Some(options) = self.model.display_options.clone().filter(|_| show) else {
                    return Task::none();
                };
                if !self.save_config(|c| options.save_to(&mut c.extend)) {
                    self.model.display_options_open = true;
                    return Task::none();
                }
                // Showing already: start over with the new choices.
                let restart = self.viewer.take().map(|viewer| {
                    self.engine.stop_extend(viewer.generation);
                    window::close(viewer.window)
                });
                return Task::batch(
                    restart
                        .into_iter()
                        .chain([self.start_display(options.peer)]),
                );
            }
            Message::ViewerChanged(id, position, size) => {
                let Some(viewer) = self.viewer.as_mut().filter(|v| v.window == id) else {
                    return Task::none();
                };
                viewer.position = position.or(viewer.position);
                viewer.size = size.or(viewer.size);
                viewer.changes += 1;
                let changes = viewer.changes;
                return Task::perform(after(SETTLE), move |()| Message::ViewerSettled(id, changes));
            }
            Message::ViewerScale(id, scale) => {
                if let Some(viewer) = self.viewer.as_mut().filter(|v| v.window == id) {
                    viewer.scale = scale;
                }
            }
            Message::ViewerSettled(id, changes) => {
                let Some(viewer) = self
                    .viewer
                    .as_mut()
                    .filter(|v| v.window == id && v.changes == changes)
                else {
                    return Task::none();
                };
                let (Some(position), Some(size)) = (viewer.position, viewer.size) else {
                    return Task::none();
                };
                let s = viewer.scale.max(0.1);
                let area = legato_proto::Rect::new(
                    (position.x * s) as f64,
                    (position.y * s) as f64,
                    (size.width * s) as f64,
                    (size.height * s) as f64,
                );
                self.engine.set_viewer_area(viewer.generation, Some(area));
                let shown = (area.width as u32, area.height as u32);
                let wanted = legato_core::extend::usable_size(
                    self.model.config.extend.size_for(shown).0,
                    self.model.config.extend.size_for(shown).1,
                );
                if wanted != viewer.asked {
                    viewer.asked = wanted;
                    self.engine
                        .resize_extend(viewer.generation, wanted.0, wanted.1);
                }
            }
            Message::StopDisplay => {
                if let Some(viewer) = &self.viewer {
                    return window::close(viewer.window);
                }
            }
            Message::ViewerOpened(id) => {
                let full_screen = self
                    .viewer
                    .as_mut()
                    .filter(|v| v.window == id && v.full_screen_on_open)
                    .map(|v| {
                        v.fullscreen = true;
                        window::set_mode(id, window::Mode::Fullscreen)
                    });
                let scale = window::scale_factor(id).map(move |s| Message::ViewerScale(id, s));
                // Input over the picture goes to the Mac: the capture needs the window.
                let handle = window::run(id, |w| {
                    #[cfg(windows)]
                    if let Ok(iced::window::raw_window_handle::RawWindowHandle::Win32(h)) =
                        w.window_handle().map(|h| h.as_raw())
                    {
                        return Some(h.hwnd.get() as u64);
                    }
                    let _ = w;
                    None
                })
                .map(move |handle| Message::ViewerHandle(id, handle));
                return Task::batch([handle, scale].into_iter().chain(full_screen));
            }
            Message::ViewerHandle(id, handle) => {
                let Some(viewer) = self.viewer.as_mut().filter(|v| v.window == id) else {
                    return Task::none();
                };
                self.engine.set_viewer_window(viewer.generation, handle);
                if let Some(handle) = handle {
                    viewer.repaint =
                        platform::repaint_on_new_pictures(handle, viewer.pictures.clone());
                }
            }
            Message::ViewerShowing(generation) => {
                if let Some(viewer) = &mut self.viewer
                    && viewer.pictures.borrow().as_ref().map(|f| f.generation) == generation
                {
                    viewer.showing = generation == Some(viewer.generation);
                }
            }
            Message::ViewerCursorChanged => {}
            Message::Stats(on) => {
                if !on && let Some(viewer) = &mut self.viewer {
                    viewer.stats = None;
                }
                self.save_config(|c| c.extend.stats = on);
            }
            Message::ToggleStats(id) => {
                if self.viewer.as_ref().is_some_and(|v| v.window == id) {
                    return self.update(Message::Stats(!self.model.config.extend.stats));
                }
            }
            Message::ViewerStats => {
                if let Some(viewer) = &mut self.viewer {
                    viewer.stats = if viewer.showing {
                        *self.engine.viewer_stats().borrow()
                    } else {
                        None
                    };
                }
            }
            Message::ToggleFullscreen(id) => {
                if let Some(viewer) = self.viewer.as_mut().filter(|v| v.window == id) {
                    viewer.fullscreen = !viewer.fullscreen;
                    let mode = if viewer.fullscreen {
                        window::Mode::Fullscreen
                    } else {
                        window::Mode::Windowed
                    };
                    return window::set_mode(id, mode);
                }
            }
        }
        Task::none()
    }

    /// Opens the viewer for `peer` as the `[extend]` settings say, and asks for the display.
    fn start_display(&mut self, peer: EndpointId) -> Task<Message> {
        use legato_engine::config::Placement;
        let extend = self.model.config.extend.clone();
        let displays = self.model.displays();
        // Window positions are logical: the primary display's scale converts them.
        let scale = displays
            .iter()
            .find(|d| d.primary)
            .map_or(1.0, |d| d.ui_scale);
        let target = match extend.placement.unwrap_or(Placement::Window) {
            Placement::FullScreen => displays
                .get(extend.display.saturating_sub(1))
                .or(displays.first())
                .cloned(),
            Placement::Window => None,
        };
        let size = Size::new(1280.0, 720.0);
        let shown = match &target {
            Some(d) => (d.bounds.width as u32, d.bounds.height as u32),
            None => (
                (size.width as f64 * scale) as u32,
                (size.height as f64 * scale) as u32,
            ),
        };
        let (w, h) = extend.size_for(shown);
        let generation = match self.engine.extend(peer, w, h) {
            Ok(generation) => generation,
            Err(e) => {
                self.notify(format!("Couldn't show the display: {e:#}"));
                return Task::none();
            }
        };
        let position = match &target {
            Some(d) => {
                let c = d.bounds.center();
                window::Position::Specific(iced::Point::new(
                    (c.x / scale) as f32 - size.width / 2.0,
                    (c.y / scale) as f32 - size.height / 2.0,
                ))
            }
            None => window::Position::default(),
        };
        let (id, open) = window::open(window::Settings {
            size,
            min_size: Some(Size::new(480.0, 270.0)),
            position,
            ..Default::default()
        });
        self.viewer = Some(Viewer {
            generation,
            peer,
            window: id,
            pictures: self.engine.viewer_frames(),
            cursor: self.engine.viewer_cursor(),
            showing: false,
            repaint: None,
            stats: None,
            fullscreen: false,
            full_screen_on_open: target.is_some(),
            scale: scale as f32,
            position: None,
            size: None,
            changes: 0,
            asked: legato_core::extend::usable_size(w, h),
        });
        self.model.viewing = Some(peer);
        open.map(Message::ViewerOpened)
    }

    fn save_config(&mut self, change: impl FnOnce(&mut legato_engine::Config)) -> bool {
        self.saved(self.engine.update_config(change))
    }

    fn edit(&mut self, setting: Setting) {
        self.saved(self.engine.edit(setting));
    }

    fn saved(&mut self, result: anyhow::Result<()>) -> bool {
        let saved = match result {
            Ok(()) => true,
            Err(e) => {
                self.notify(format!("Couldn't save settings: {e:#}"));
                false
            }
        };
        self.model.config = self.engine.config();
        saved
    }

    fn notification(&mut self, event: Notification) -> Task<Message> {
        match event {
            Notification::Notice(text) => self.notify(text),
            Notification::TransferFailed(text) => self.transfer_failed(text),
            Notification::Received { message, reveal } => {
                self.notify(message);
                if !reveal.is_empty() {
                    platform::reveal(&reveal);
                }
            }
            Notification::ExtendEnded {
                id,
                generation,
                reason,
            } => {
                if let Some(viewer) = self
                    .viewer
                    .take_if(|v| v.peer == id && v.generation == generation)
                {
                    self.model.viewing = None;
                    let name = self.model.desktop.name_of(&id);
                    if !reason.is_empty() {
                        self.notify(format!("\"{name}\" stopped its display: {reason}"));
                    }
                    return window::close(viewer.window);
                }
            }
        }
        Task::none()
    }

    fn view(&self, window: window::Id) -> Element<'_, Message> {
        match &self.viewer {
            Some(viewer) if viewer.window == window => {
                let stats = viewer
                    .stats
                    .filter(|_| self.model.config.extend.stats)
                    .as_ref()
                    .map(view::stats_text);
                view::viewer(
                    &self.model.desktop.name_of(&viewer.peer),
                    viewer.showing.then(|| viewer::Picture {
                        frames: viewer.pictures.clone(),
                        cursor: *viewer.cursor.borrow(),
                    }),
                    stats,
                )
            }
            _ => view::root(&self.model),
        }
    }

    fn title(&self, window: window::Id) -> String {
        match &self.viewer {
            Some(viewer) if viewer.window == window => {
                format!("{} · Legato", self.model.desktop.name_of(&viewer.peer))
            }
            _ => "Legato".into(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let engine = EngineRef(self.engine.clone());
        let visible = self.window.is_some() && !self.minimized;
        let audio_visible = visible && self.model.page == Page::Audio;
        Subscription::batch([
            Subscription::run_with(engine.clone(), notification_stream),
            Subscription::run_with(engine.clone(), config_stream),
            Subscription::run_with(engine.clone(), screens_stream),
            Subscription::run_with(engine.clone(), desktop_stream),
            if audio_visible || self.tray.is_some() {
                Subscription::run_with((engine.clone(), audio_visible), audio::stream)
            } else {
                Subscription::none()
            },
            if visible && self.model.page == Page::Diagnostics {
                Subscription::run_with(engine.clone(), diagnostics_stream)
            } else {
                Subscription::none()
            },
            Subscription::run(tray::events).map(Message::Tray),
            iced::system::theme_changes().map(Message::SystemTheme),
            if self.viewer.is_some() {
                Subscription::batch([
                    Subscription::run_with(engine.clone(), frames_stream),
                    Subscription::run_with(engine.clone(), cursor_stream),
                    if self.model.config.extend.stats {
                        Subscription::run_with(engine, stats_stream)
                    } else {
                        Subscription::none()
                    },
                ])
            } else {
                Subscription::none()
            },
            // Only while the key mapping dialog waits for a key.
            if self
                .model
                .key_mapping
                .as_ref()
                .is_some_and(|d| d.listening && self.model.key_mapping_open)
            {
                iced::event::listen_with(|event, _, window| match event {
                    iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                        physical_key,
                        repeat: false,
                        ..
                    }) => keys::from_physical(physical_key)
                        // Escape closes the dialog instead.
                        .filter(|&key| key != keys::ESCAPE)
                        .map(|key| Message::KeyMappingPressed(window, key)),
                    _ => None,
                })
            } else {
                Subscription::none()
            },
            window::close_events().map(Message::WindowClosed),
            // Windows reports zero client area while minimized.
            window::resize_events()
                .with(self.window)
                .filter_map(|(main, (id, size))| {
                    (main == Some(id)).then_some(Message::Minimized(
                        id,
                        size.width == 0.0 || size.height == 0.0,
                    ))
                }),
            if self.model.audio.drag.is_some() {
                iced::event::listen_with(|event, _, window| match event {
                    iced::Event::Window(window::Event::Unfocused)
                    | iced::Event::Mouse(iced::mouse::Event::CursorLeft) => {
                        Some(Message::CancelDrag(window))
                    }
                    _ => None,
                })
            } else {
                Subscription::none()
            },
            // Keep FileDropped active for both the main window and the viewer window.
            iced::event::listen_with(|event, _, _| match event {
                iced::Event::Window(window::Event::FileDropped(path)) => {
                    Some(Message::FileDropped(path))
                }
                _ => None,
            }),
            if self.viewer.is_some() {
                iced::event::listen_with(|event, _, window| match event {
                    iced::Event::Window(window::Event::Opened { position, size }) => {
                        Some(Message::ViewerChanged(window, position, Some(size)))
                    }
                    iced::Event::Window(window::Event::Moved(position)) => {
                        Some(Message::ViewerChanged(window, Some(position), None))
                    }
                    iced::Event::Window(window::Event::Resized(size)) => {
                        Some(Message::ViewerChanged(window, None, Some(size)))
                    }
                    iced::Event::Window(window::Event::Rescaled(scale)) => {
                        Some(Message::ViewerScale(window, scale))
                    }
                    iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                        key: iced::keyboard::Key::Named(iced::keyboard::key::Named::F11),
                        ..
                    }) => Some(Message::ToggleFullscreen(window)),
                    iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                        key: iced::keyboard::Key::Named(iced::keyboard::key::Named::F10),
                        ..
                    }) => Some(Message::ToggleStats(window)),
                    _ => None,
                })
            } else {
                Subscription::none()
            },
        ])
    }
}

/// Notifications carry no snapshot: the UI always reads the latest config, even if
/// an earlier notification was queued before its own settings edit.
fn config_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    watch_stream(engine.0.config_updates(), |_| Message::ConfigChanged)
}

fn screens_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    watch_stream(engine.0.screen_updates(), |_| Message::ScreensChanged)
}

fn diagnostics_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    watch_stream(engine.0.diagnostics_updates(), |_| {
        Message::DiagnosticsChanged
    })
}

/// Coalesce watch updates while the UI is busy, without holding a read lock while
/// waiting for it. Config/screens remain notifications; stats carry the latest value.
fn watch_stream<T: Send + Sync + 'static>(
    mut updates: tokio::sync::watch::Receiver<T>,
    message: impl Fn(&T) -> Message + Send + 'static,
) -> impl Stream<Item = Message> {
    iced::stream::channel(1, async move |mut out| {
        loop {
            let latest = message(&updates.borrow_and_update());
            if out.send(latest).await.is_err() || updates.changed().await.is_err() {
                return;
            }
        }
    })
}

fn desktop_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    watch_stream(engine.0.desktop_updates(), |_| Message::DesktopChanged)
}

fn notification_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    let engine = engine.0.clone();
    iced::stream::channel(16, async move |mut out| {
        while out
            .send(Message::Notification(engine.next_notification().await))
            .await
            .is_ok()
        {}
    })
}

/// The latest pictures of the Mac's extra display. Pictures that arrive while the UI is
/// busy are skipped.
/// Tells the viewer when pictures start and stop coming.
///
/// Not each picture: every update redraws every window of the app, and the main window's
/// redraws then crowd out the viewer's. On Windows the main window's, when it's in front,
/// always went first, so the picture froze. New pictures repaint just the viewer instead
/// (see [`platform::repaint_on_new_pictures`]); elsewhere they still come through here.
fn frames_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    frame_updates(engine.0.viewer_frames())
}

fn frame_updates(mut frames: viewer::Source) -> impl Stream<Item = Message> {
    iced::stream::channel(1, async move |mut out| {
        let mut showing = None;
        loop {
            let now = frames.borrow_and_update().as_ref().map(|f| f.generation);
            if (showing != Some(now) || !cfg!(windows))
                && out.send(Message::ViewerShowing(now)).await.is_err()
            {
                return;
            }
            showing = Some(now);
            if frames.changed().await.is_err() {
                return;
            }
        }
    })
}

fn stats_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    watch_stream(engine.0.viewer_stats(), |_| Message::ViewerStats)
}

fn cursor_stream(engine: &EngineRef) -> impl Stream<Item = Message> + use<> {
    watch_stream(engine.0.viewer_cursor(), |_| Message::ViewerCursorChanged)
}

fn theme(app: &App, _window: window::Id) -> Theme {
    app_theme(app.dark)
}

/// Legato's colors, with Material 3 Expressive motion: springs, and buttons that change
/// shape as they're pressed or selected.
pub(crate) fn app_theme(dark: bool) -> Theme {
    Theme::from_accent(iced::Color::from_rgb8(0x3d, 0x5a, 0xfe), dark).expressive()
}

fn main() -> iced::Result {
    restart::wait_for_crashed_instance();
    platform::prefer_low_latency_presentation();
    let filter = tracing_subscriber::EnvFilter::try_from_env("LEGATO_LOG").unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "error,legato=info,legato_app=info,legato_engine=info,legato_net=info",
        )
    });
    let home: Option<std::path::PathBuf> =
        std::env::var_os(legato_net::store::HOME_ENV).map(Into::into);
    // The Windows app has no console, so also log to a file next to the settings.
    let log_file = home
        .clone()
        .or_else(|| legato_net::store::default_dir().ok())
        .and_then(|dir| {
            std::fs::create_dir_all(&dir).ok()?;
            // Keep the last run's log: after a crash, it's the one that says why.
            let log = dir.join("legato-app.log");
            let _ = std::fs::rename(&log, dir.join("legato-app.previous.log"));
            std::fs::File::create(log).ok()
        });
    match log_file {
        Some(file) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .init(),
        None => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
    // The Windows app has no console, so a crash would otherwise leave no trace.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        tracing::error!(
            "crashed on thread {}: {info}",
            thread.name().unwrap_or("unnamed")
        );
        report(info);
        if thread.name() == Some("main") {
            // That ends the app; start it again, so sharing carries on.
            restart::after_crash();
        }
    }));
    // Debug builds only: crash here, for the restart test (tests/restart.rs).
    if cfg!(debug_assertions) && std::env::var_os("LEGATO_TEST_CRASH").is_some() {
        panic!("crashing for the restart test");
    }
    platform::log_gpus();
    platform::init();

    let engine = match runtime().block_on(Engine::start(home, VERSION)) {
        Ok(engine) => engine,
        Err(e) => {
            tracing::error!("couldn't start Legato: {e:#}");
            std::process::exit(1);
        }
    };

    iced::daemon(move || App::boot(engine.clone()), App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .theme(theme)
        .default_font(iced_m3::fonts::REGULAR)
        .run()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "settings_tests.rs"]
mod settings_tests;
