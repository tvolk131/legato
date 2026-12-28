//! Capturing the local keyboard and mouse with low-level hooks.
//!
//! A dedicated thread installs `WH_MOUSE_LL` and `WH_KEYBOARD_LL` hooks and runs the
//! [`Controller`] inside the hook callbacks, which must decide synchronously whether each
//! event reaches the rest of the system. Everything in the callbacks is quick: network
//! sends don't block. (Windows silently removes hooks that take longer than ~1 s.)
//!
//! While the cursor is on another machine, the local cursor is pinned in the middle of the
//! primary display under a tiny, invisible, never-activated window that hides it, and each
//! swallowed mouse move is reported as its offset from the pin.

use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Instant;

use legato_core::controller::{Action, CaptureCommand, Controller, Event, Verdict};
use legato_core::keymap;
use legato_core::{LocalInput, Origin};
use legato_proto::{Button, Point, Rect, Scroll};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, VK_RSHIFT};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GA_ROOT,
    GetAncestor, GetCursorPos, GetForegroundWindow, GetMessageW, HHOOK, HWND_TOPMOST,
    KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, LWA_ALPHA, MSG,
    MSLLHOOKSTRUCT, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PostThreadMessageW, RegisterClassW,
    SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor, SetCursorPos, SetLayeredWindowAttributes,
    SetTimer, SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WM_APP, WM_INPUT, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_POWERBROADCAST, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SYSKEYDOWN, WM_TIMER,
    WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP, WindowFromPoint, XBUTTON1,
};
use windows::core::w;

/// Sent to the capture thread from other threads.
pub type Command = CaptureCommand;

#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureOptions {
    /// Treat injected input (e.g. from `SendInput`) like real input. For tests.
    pub accept_injected: bool,
}

/// A running capture thread. Stops when dropped.
pub struct Capture {
    thread_id: u32,
    commands: mpsc::Sender<Command>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    /// Starts capturing. `sink` receives every controller action on the capture thread
    /// (`Capture` and `Release` are also carried out here); it must not block.
    /// `local_input` hears about the user's own input while it isn't being captured (for
    /// handing control back when this machine is being driven).
    pub fn start(
        controller: Controller,
        options: CaptureOptions,
        sink: impl FnMut(Action) + Send + 'static,
        local_input: impl FnMut(LocalInput, Origin) + Send + 'static,
    ) -> windows::core::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("legato-capture".into())
            .spawn(move || {
                run(
                    controller,
                    options,
                    Box::new(sink),
                    Box::new(local_input),
                    command_rx,
                    ready_tx,
                )
            })
            .expect("spawning the capture thread");
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                commands,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(windows::core::Error::from_thread()),
        }
    }

    pub fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            // SAFETY: plain message post to our own thread's queue.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct State {
    controller: Controller,
    sink: Box<dyn FnMut(Action) + Send>,
    local_input: Box<dyn FnMut(LocalInput, Origin) + Send>,
    options: CaptureOptions,
    commands: mpsc::Receiver<Command>,
    out: Vec<Action>,
    draining: Vec<Action>,
    window: HWND,
    /// Where the cursor is pinned while captured.
    pin: Option<POINT>,
    last_pos: Option<POINT>,
    /// Raw device motion since the last mouse hook event.
    raw: (i32, i32),
    raw_seen: bool,
    /// The user's left button is down.
    left_down: bool,
    /// The drop catcher is under the cursor.
    catching: bool,
    /// Where the pointer was relative to a portal's picture, as last logged.
    where_: Option<Where>,
    /// When a key that went here instead of the portal was last logged.
    key_noted: Option<Instant>,
    /// The peer driving this PC moved the cursor while it was parked for driving the
    /// peer: when the peer then hands back, leave the cursor where the peer put it.
    peer_moved: bool,
}

/// Where the pointer is relative to a portal's picture, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Where {
    Picture,
    /// Over the picture, but another window (by raw HWND value) is in front of it there.
    Covered(isize),
    Off,
}

#[derive(Clone, Copy)]
enum PortalProbe {
    Hit(Point),
    Covered(HWND),
    Off,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Side effects that must run outside the state borrow (they can pump messages).
#[derive(Debug)]
enum Effect {
    Pin(POINT),
    Unpin(POINT),
    /// Put the drop catcher under the cursor, or take it away.
    Catch(POINT),
    StopCatching,
}

impl State {
    fn handle(&mut self, event: Event) -> (Verdict, Vec<Effect>) {
        let verdict = self.controller.handle(Instant::now(), event, &mut self.out);
        (verdict, self.drain())
    }

    fn drain(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        let mut actions = std::mem::take(&mut self.draining);
        std::mem::swap(&mut actions, &mut self.out);
        for action in actions.drain(..) {
            if matches!(
                action,
                Action::Capture
                    | Action::Release { .. }
                    | Action::EnterPortal { .. }
                    | Action::Unpark
            ) {
                // Raw motion counted before the cursor was pinned or unpinned belongs to
                // the previous mode: as a push it could send the pointer straight back.
                self.raw = (0, 0);
            }
            match action {
                Action::Capture => {
                    let pin = pin_point(&self.controller);
                    self.pin = Some(pin);
                    self.catching = false;
                    self.peer_moved = false;
                    effects.push(Effect::Pin(pin));
                    (self.sink)(Action::Capture);
                }
                Action::Release { warp } => {
                    self.pin = None;
                    if std::mem::take(&mut self.peer_moved) {
                        // The peer took over this PC before saying it took its own
                        // cursor back, and has placed ours: leave it there.
                        effects.push(Effect::StopCatching);
                    } else {
                        let to = clamp_to_displays(&self.controller, warp);
                        self.last_pos = Some(to);
                        effects.push(Effect::Unpin(to));
                    }
                    (self.sink)(Action::Release { warp });
                }
                Action::EnterPortal { at } => {
                    // Back over the portal's picture, where the peer's cursor now is.
                    self.pin = None;
                    let to = self.portal_picture().map_or_else(
                        || pin_point(&self.controller),
                        |p| POINT {
                            x: (p.x + at.x * p.width) as i32,
                            y: (p.y + at.y * p.height) as i32,
                        },
                    );
                    self.last_pos = Some(to);
                    effects.push(Effect::Unpin(to));
                    (self.sink)(Action::EnterPortal { at });
                }
                Action::Unpark => {
                    // The peer's pointer came across and put the cursor where it is.
                    self.pin = None;
                    self.peer_moved = false;
                    effects.push(Effect::StopCatching);
                    (self.sink)(Action::Unpark);
                }
                Action::ShowOnPortal { at } => {
                    // The peer's own pointer, on the display the portal shows: this PC's
                    // cursor shows it, far quicker than the picture.
                    if let Some(p) = self.portal_picture() {
                        let to = Point::new(
                            (p.x + at.x * p.width).min(p.right() - 1.0),
                            (p.y + at.y * p.height).min(p.bottom() - 1.0),
                        );
                        crate::inject::move_cursor(to);
                        self.last_pos = Some(POINT {
                            x: to.x as i32,
                            y: to.y as i32,
                        });
                    }
                    (self.sink)(Action::ShowOnPortal { at });
                }
                other => (self.sink)(other),
            }
        }
        self.draining = actions;
        effects
    }

    fn on_mouse(&mut self, msg: u32, info: &MSLLHOOKSTRUCT) -> (Verdict, Vec<Effect>) {
        if info.dwExtraInfo == crate::INJECTED_TAG
            || (info.flags & LLMHF_INJECTED != 0 && !self.options.accept_injected)
        {
            if info.dwExtraInfo == crate::INJECTED_TAG && msg == WM_MOUSEMOVE && self.pin.is_some()
            {
                self.peer_moved = true;
            }
            return (Verdict::Pass, vec![]);
        }
        if self.pin.is_none() {
            let input = match (msg, self.last_pos) {
                (WM_MOUSEMOVE, Some(last)) => LocalInput::Motion {
                    dx: (info.pt.x - last.x) as f64,
                    dy: (info.pt.y - last.y) as f64,
                },
                (WM_MOUSEMOVE, None) => LocalInput::Motion { dx: 0.0, dy: 0.0 },
                _ => LocalInput::Other,
            };
            (self.local_input)(input, Origin::default());
        }
        let pos = info.pt;
        let wheel = ((info.mouseData >> 16) as u16 as i16) as f64;
        let x_button = if (info.mouseData >> 16) as u16 == XBUTTON1 {
            Button::Back
        } else {
            Button::Forward
        };
        let event = match msg {
            WM_MOUSEMOVE => match self.pin {
                Some(pin) => {
                    // Captured motion is measured from the pin, not raw input. Raw input
                    // keeps arriving while pinned and must not pile up for the first
                    // local move after release.
                    self.raw = (0, 0);
                    let delta = Point::new((pos.x - pin.x) as f64, (pos.y - pin.y) as f64);
                    if delta.x == 0.0 && delta.y == 0.0 {
                        return (Verdict::Swallow, vec![]);
                    }
                    Event::CapturedMotion { delta }
                }
                None => {
                    // Prefer raw device motion: it keeps coming when the cursor is stuck
                    // against a screen edge, which is what push-through measures.
                    let attempted = if self.raw_seen {
                        Point::new(self.raw.0 as f64, self.raw.1 as f64)
                    } else {
                        self.last_pos.map_or(Point::default(), |last| {
                            Point::new((pos.x - last.x) as f64, (pos.y - last.y) as f64)
                        })
                    };
                    self.raw = (0, 0);
                    self.last_pos = Some(pos);
                    // The hook reports where the pointer would have gone before Windows
                    // stopped it at the edge of the screens: the controller wants where it
                    // is, and gets the push from `attempted`.
                    let on_screen =
                        clamp_to_displays(&self.controller, Point::new(pos.x as f64, pos.y as f64));
                    let at = Point::new(on_screen.x as f64, on_screen.y as f64);
                    let probe = self.probe_portal(on_screen);
                    self.note_where(probe);
                    if let Some(PortalProbe::Hit(picture_at)) = probe {
                        return self.handle(Event::PortalMotion {
                            at: picture_at,
                            pos: at,
                            attempted,
                        });
                    }
                    // Dragging against an edge that leads somewhere: offer to catch files.
                    let catch = self.left_down
                        && !self.controller.is_carrying()
                        && self.controller.neighbor_at_edge(at).is_some();
                    let (verdict, mut effects) =
                        self.handle(Event::LocalMotion { pos: at, attempted });
                    if catch && self.pin.is_none() {
                        self.catching = true;
                        effects.push(Effect::Catch(pos));
                    } else if self.catching && self.pin.is_none() && !catch {
                        self.catching = false;
                        effects.push(Effect::StopCatching);
                    }
                    return (verdict, effects);
                }
            },
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                if self.can_reenter_portal() =>
            {
                // A click on the picture is meant for the peer, even with no motion since
                // it took its cursor back.
                let mut effects = self.reenter_portal(pos);
                let event = match msg {
                    WM_LBUTTONDOWN => {
                        self.left_down = true;
                        button(Button::Left, true)
                    }
                    WM_RBUTTONDOWN => button(Button::Right, true),
                    WM_MBUTTONDOWN => button(Button::Middle, true),
                    _ => button(x_button, true),
                };
                let (verdict, more) = self.handle(event);
                effects.extend(more);
                return (verdict, effects);
            }
            WM_LBUTTONDOWN => {
                self.left_down = true;
                button(Button::Left, true)
            }
            WM_LBUTTONUP => {
                self.left_down = false;
                let (verdict, mut effects) = self.handle(button(Button::Left, false));
                if self.catching {
                    self.catching = false;
                    effects.push(Effect::StopCatching);
                }
                return (verdict, effects);
            }
            WM_RBUTTONDOWN => button(Button::Right, true),
            WM_RBUTTONUP => button(Button::Right, false),
            WM_MBUTTONDOWN => button(Button::Middle, true),
            WM_MBUTTONUP => button(Button::Middle, false),
            WM_XBUTTONDOWN => button(x_button, true),
            WM_XBUTTONUP => button(x_button, false),
            WM_MOUSEWHEEL => Event::Scroll(Scroll::Wheel { x: 0.0, y: wheel }),
            WM_MOUSEHWHEEL => Event::Scroll(Scroll::Wheel { x: wheel, y: 0.0 }),
            _ => return (Verdict::Pass, vec![]),
        };
        self.handle(event)
    }

    fn on_key(&mut self, msg: u32, info: &KBDLLHOOKSTRUCT) -> (Verdict, Vec<Effect>) {
        if info.dwExtraInfo == crate::INJECTED_TAG
            || (info.flags.contains(LLKHF_INJECTED) && !self.options.accept_injected)
        {
            return (Verdict::Pass, vec![]);
        }
        if self.pin.is_none() {
            (self.local_input)(LocalInput::Other, Origin::default());
        }
        let Some(usage) = key_usage(info) else {
            return (Verdict::Pass, vec![]);
        };
        let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let mut effects = Vec::new();
        if down && self.can_reenter_portal() {
            // Typing with the pointer resting on the picture is meant for the peer too.
            let mut pos = POINT::default();
            // SAFETY: writes the cursor position into `pos`.
            if unsafe { GetCursorPos(&mut pos) }.is_ok() {
                effects = self.reenter_portal(pos);
            }
        }
        let (verdict, more) = self.handle(Event::Key { usage, down });
        effects.extend(more);
        if down && verdict == Verdict::Pass {
            self.note_key_kept();
        }
        (verdict, effects)
    }

    /// Logs when the pointer moves onto, off or behind something over a portal's
    /// picture: when input goes to the wrong machine, this says why.
    fn note_where(&mut self, probe: Option<PortalProbe>) {
        let Some(probe) = probe else {
            self.where_ = None;
            return;
        };
        let now = match probe {
            PortalProbe::Hit(_) => Where::Picture,
            PortalProbe::Covered(root) => Where::Covered(root.0 as isize),
            PortalProbe::Off => Where::Off,
        };
        if self.where_ == Some(now) {
            return;
        }
        match probe {
            PortalProbe::Hit(_) => {
                tracing::info!("The pointer is on the Mac's display: input goes there.")
            }
            PortalProbe::Covered(root) => tracing::info!(
                "The Mac's display is covered here by {}, so input stays on this PC.",
                describe(root)
            ),
            PortalProbe::Off if self.where_.is_some() => {
                tracing::info!("The pointer left the Mac's display.");
            }
            PortalProbe::Off => {}
        }
        self.where_ = Some(now);
    }

    /// Logs (now and then) when a key stays on this PC while a portal's window has focus,
    /// which is when typing was probably meant for the peer.
    fn note_key_kept(&mut self) {
        let Some(portal) = self.controller.portal().copied() else {
            return;
        };
        let viewer = HWND(portal.window as usize as *mut core::ffi::c_void);
        // SAFETY: no preconditions.
        if unsafe { GetForegroundWindow() } != viewer
            || self
                .key_noted
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5))
        {
            return;
        }
        self.key_noted = Some(Instant::now());
        let why = if self.controller.layout().machine(portal.peer).is_none() {
            "this PC may not drive the Mac (see the control mode in Settings)".to_string()
        } else if self.pin.is_some() {
            "the pointer is on the Mac's own screens".to_string()
        } else {
            match &self.where_ {
                Some(Where::Covered(by)) => format!("{by} covers the picture where the pointer is"),
                Some(Where::Picture) => "the pointer is on the picture, but it isn't driving the \
                                         Mac"
                .to_string(),
                _ => "the pointer isn't on the picture".to_string(),
            }
        };
        tracing::info!("A key stayed on this PC although the Mac's display has focus: {why}.");
    }

    /// Whether the pointer is free on this machine while a portal is shown: it may be
    /// resting on the picture without being in it, because the peer took its cursor back
    /// (its own keyboard or mouse was used) or because the pointer hasn't moved since the
    /// viewer appeared under it.
    fn can_reenter_portal(&self) -> bool {
        self.pin.is_none()
            && self.controller.active_peer().is_none()
            && self.controller.portal().is_some()
    }

    /// Goes into the portal if `pos` is on its uncovered picture, as if the pointer had
    /// just moved there, so the input that follows goes to the peer.
    fn reenter_portal(&mut self, pos: POINT) -> Vec<Effect> {
        let Some(at) = self.portal_hit(pos) else {
            return Vec::new();
        };
        self.last_pos = Some(pos);
        self.handle(Event::PortalMotion {
            at,
            pos: Point::new(pos.x as f64, pos.y as f64),
            attempted: Point::default(),
        })
        .1
    }

    /// Checks whether `pos` is over the portal's picture, covered by another window, or
    /// outside the picture, querying the OS window hierarchy only when inside the rect.
    fn probe_portal(&self, pos: POINT) -> Option<PortalProbe> {
        let portal = self.controller.portal()?;
        let Some(picture) = self.portal_picture() else {
            return Some(PortalProbe::Off);
        };
        let p = Point::new(pos.x as f64, pos.y as f64);
        if !picture.contains(p) {
            return Some(PortalProbe::Off);
        }
        let window = HWND(portal.window as usize as *mut core::ffi::c_void);
        // SAFETY: window queries; a stale handle just fails them.
        let under = unsafe { WindowFromPoint(pos) };
        let root = if under.is_invalid() {
            HWND::default()
        } else {
            // SAFETY: as above.
            unsafe { GetAncestor(under, GA_ROOT) }
        };
        if !under.is_invalid() && root == window {
            Some(PortalProbe::Hit(Point::new(
                (p.x - picture.x) / picture.width,
                (p.y - picture.y) / picture.height,
            )))
        } else {
            Some(PortalProbe::Covered(root))
        }
    }

    /// Where on the portal's picture `pos` is (0..1 each way), if it's over it and the
    /// portal window isn't covered there.
    fn portal_hit(&self, pos: POINT) -> Option<Point> {
        match self.probe_portal(pos) {
            Some(PortalProbe::Hit(at)) => Some(at),
            _ => None,
        }
    }

    /// Where the portal window draws the peer's display, in screen coordinates.
    fn portal_picture(&self) -> Option<Rect> {
        let portal = self.controller.portal()?;
        let area = crate::client_area(portal.window)?;
        Some(legato_core::controller::fit_picture(
            (portal.remote.width, portal.remote.height),
            area,
        ))
    }

    fn on_command(&mut self, command: Command) -> Option<Vec<Effect>> {
        match command {
            Command::Event(event) => Some(self.handle(event).1),
            Command::SetLayout(layout) => {
                self.controller.set_layout(layout, &mut self.out);
                Some(self.drain())
            }
            Command::SetRemap(peer, remap) => {
                self.controller.set_remap(peer, remap);
                Some(vec![])
            }
            Command::SetConfig(config) => {
                self.controller.set_config(config);
                Some(vec![])
            }
            Command::SetShown(_) | Command::SetShownPicture(_) => Some(vec![]),
            Command::SetPortal(portal) => {
                if portal.is_some() {
                    // The viewer's window exists by now, and so does whatever registered
                    // raw input for it.
                    if let Err(e) = claim_raw_input(self.window) {
                        tracing::warn!("couldn't set up raw input: {e}");
                    }
                }
                self.controller.set_portal(portal, &mut self.out);
                Some(self.drain())
            }
            Command::Stop => None,
        }
    }
}

/// A window, for the log: its class, title and program.
pub(crate) fn describe(window: HWND) -> String {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
    };
    if window.is_invalid() {
        return "no window".into();
    }
    // SAFETY: window and process queries into local buffers; stale handles just fail.
    unsafe {
        let mut buffer = [0u16; 128];
        let len = GetClassNameW(window, &mut buffer) as usize;
        let class = String::from_utf16_lossy(&buffer[..len]);
        let len = GetWindowTextW(window, &mut buffer) as usize;
        let title = String::from_utf16_lossy(&buffer[..len]);
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let program = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .ok()
            .and_then(|process| {
                let mut path = [0u16; 260];
                let mut len = path.len() as u32;
                let ok = QueryFullProcessImageNameW(
                    process,
                    PROCESS_NAME_WIN32,
                    windows::core::PWSTR(path.as_mut_ptr()),
                    &mut len,
                )
                .is_ok();
                let _ = CloseHandle(process);
                ok.then(|| String::from_utf16_lossy(&path[..len as usize]))
            })
            .map(|path| path.rsplit('\\').next().unwrap_or_default().to_string())
            .unwrap_or_else(|| "an unknown program".into());
        format!("\"{title}\" ({class}, {program})")
    }
}

fn button(button: Button, down: bool) -> Event {
    Event::Button { button, down }
}

/// HID usage for a low-level keyboard event.
fn key_usage(info: &KBDLLHOOKSTRUCT) -> Option<u16> {
    let mut scancode = info.scanCode as u16;
    if scancode == 0 {
        // Some keys (and some keyboards) report only a virtual key.
        // SAFETY: pure lookup.
        scancode = unsafe { MapVirtualKeyW(info.vkCode, MAPVK_VK_TO_VSC_EX) } as u16;
    } else if info.flags.contains(LLKHF_EXTENDED) {
        scancode |= 0xe000;
    }
    // Right Shift arrives flagged as extended, but its scancode isn't.
    if info.vkCode == u32::from(VK_RSHIFT.0) {
        scancode = 0x36;
    }
    keymap::hid_from_windows_scancode(scancode)
}

/// The middle of the primary display, in physical pixels.
fn pin_point(controller: &Controller) -> POINT {
    let displays = &controller.layout().local().screens.displays;
    let bounds = displays
        .iter()
        .find(|d| d.primary)
        .or(displays.first())
        .map_or(Rect::new(0.0, 0.0, 2.0, 2.0), |d| d.bounds);
    let c = bounds.center();
    POINT {
        x: c.x as i32,
        y: c.y as i32,
    }
}

/// Rounds a native point onto a real pixel of the nearest display.
fn clamp_to_displays(controller: &Controller, p: Point) -> POINT {
    let displays = &controller.layout().local().screens.displays;
    let best = displays
        .iter()
        .map(|d| {
            let b = d.bounds;
            let x = p.x.clamp(b.left(), b.right() - 1.0);
            let y = p.y.clamp(b.top(), b.bottom() - 1.0);
            ((x - p.x).powi(2) + (y - p.y).powi(2), x, y)
        })
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let (x, y) = best.map_or((p.x, p.y), |(_, x, y)| (x, y));
    POINT {
        x: x.round() as i32,
        y: y.round() as i32,
    }
}

fn apply(effects: Vec<Effect>) {
    let window = STATE.with_borrow(|s| s.as_ref().map(|s| s.window));
    let Some(window) = window else { return };
    for effect in effects {
        // SAFETY: plain window and cursor calls on our own window.
        unsafe {
            match effect {
                Effect::Pin(p) => {
                    let _ = SetWindowPos(
                        window,
                        Some(HWND_TOPMOST),
                        p.x - 32,
                        p.y - 32,
                        64,
                        64,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let _ = SetCursorPos(p.x, p.y);
                }
                Effect::Unpin(p) => {
                    let _ = ShowWindow(window, SW_HIDE);
                    let _ = SetCursorPos(p.x, p.y);
                }
                Effect::Catch(p) => {
                    let _ = SetWindowPos(
                        window,
                        Some(HWND_TOPMOST),
                        p.x - 24,
                        p.y - 24,
                        48,
                        48,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                Effect::StopCatching => {
                    let _ = ShowWindow(window, SW_HIDE);
                }
            }
        }
    }
}

/// Runs `f` on the state unless it's already borrowed (a re-entrant callback), in which
/// case the event passes through untouched.
fn with_state(f: impl FnOnce(&mut State) -> (Verdict, Vec<Effect>)) -> Verdict {
    let result = STATE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut state) => state.as_mut().map(|state| {
            let done = f(state);
            (
                done,
                state.controller.report_waiting().then_some(state.window),
            )
        }),
        Err(_) => None,
    });
    match result {
        Some(((verdict, effects), report_timer)) => {
            apply(effects);
            if let Some(window) = report_timer {
                // (Re)started with every move, so it fires once moves stop.
                // SAFETY: a timer on our own window.
                unsafe { SetTimer(Some(window), REPORT_TIMER, 20, None) };
            }
            verdict
        }
        None => Verdict::Pass,
    }
}

/// The timer that sends a pointer report the controller held back (see
/// [`Controller::tick`]).
const REPORT_TIMER: usize = 1;

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for WH_MOUSE_LL with code >= 0, lparam points to an MSLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if with_state(|s| s.on_mouse(wparam.0 as u32, info)) == Verdict::Swallow {
            return LRESULT(1);
        }
    }
    // SAFETY: forwarding the unchanged hook arguments.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for WH_KEYBOARD_LL with code >= 0, lparam points to a KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if with_state(|s| s.on_key(wparam.0 as u32, info)) == Verdict::Swallow {
            return LRESULT(1);
        }
    }
    // SAFETY: forwarding the unchanged hook arguments.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // Hides the cursor while it's pinned under our window (not while catching drops).
        WM_SETCURSOR => {
            let pinned = STATE.with(|cell| {
                cell.try_borrow()
                    .map(|s| s.as_ref().is_some_and(|s| s.pin.is_some()))
                    .unwrap_or(true)
            });
            if pinned {
                // SAFETY: no preconditions.
                unsafe { SetCursor(None) };
                LRESULT(1)
            } else {
                // SAFETY: default handling with the unchanged arguments.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        // For the log: trouble after waking is easier to place.
        WM_TIMER if wparam.0 == REPORT_TIMER => {
            // SAFETY: our own timer on our own window.
            let _ = unsafe { KillTimer(Some(hwnd), REPORT_TIMER) };
            with_state(|s| {
                s.controller.tick(Instant::now(), &mut s.out);
                (Verdict::Pass, s.drain())
            });
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            match wparam.0 as u32 {
                PBT_APMSUSPEND => tracing::info!("This PC is going to sleep."),
                PBT_APMRESUMEAUTOMATIC => tracing::info!("This PC woke from sleep."),
                _ => {}
            }
            // SAFETY: default handling with the unchanged arguments.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_INPUT => {
            if let Some((dx, dy)) = read_raw_motion(HRAWINPUT(lparam.0 as *mut _)) {
                STATE.with(|cell| {
                    if let Ok(mut state) = cell.try_borrow_mut()
                        && let Some(state) = state.as_mut()
                    {
                        state.raw.0 += dx;
                        state.raw.1 += dy;
                        state.raw_seen = true;
                    }
                });
            }
            // SAFETY: WM_INPUT must still be passed on for cleanup.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // SAFETY: default handling with the unchanged arguments.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Takes this process's raw input for the capture: the mouse's (its motion keeps coming
/// when the cursor is stuck against a screen edge, which is what push-through measures),
/// and none of the keyboard's.
///
/// Windows doesn't call this process's low-level keyboard hook while one of its windows
/// is in front and the process is registered for raw keyboard input. winit registers every
/// app for it (for device events, which the app doesn't use), so with the viewer in
/// front, typing on the Mac's picture never reached the hook, or the Mac. Registrations
/// are per process, so the last one wins; this is also done again once a viewer exists.
fn claim_raw_input(window: HWND) -> windows::core::Result<()> {
    let size = size_of::<RAWINPUTDEVICE>() as u32;
    // SAFETY: registrations with valid structures; `window` is this thread's own.
    unsafe {
        RegisterRawInputDevices(
            &[RAWINPUTDEVICE {
                usUsagePage: 0x01, // generic desktop
                usUsage: 0x02,     // mouse
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: window,
            }],
            size,
        )?;
        // Fails harmlessly when nothing is registered for the keyboard.
        let _ = RegisterRawInputDevices(
            &[RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x06, // keyboard
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND::default(),
            }],
            size,
        );
    }
    Ok(())
}

fn read_raw_motion(handle: HRAWINPUT) -> Option<(i32, i32)> {
    let mut data = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: `data` is a buffer of `size` bytes.
    let read = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some((&raw mut data).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || data.header.dwType != RIM_TYPEMOUSE.0 {
        return None;
    }
    // SAFETY: dwType says this is the mouse variant.
    let mouse = unsafe { data.data.mouse };
    if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 {
        return None; // tablets, remote desktop: no relative motion
    }
    Some((mouse.lLastX, mouse.lLastY))
}

fn ole_init() {
    // SAFETY: once per thread, before any OLE use; balanced by OleUninitialize.
    if let Err(e) = unsafe { windows::Win32::System::Ole::OleInitialize(None) } {
        tracing::warn!("OLE unavailable, so file drags can't cross: {e}");
    }
}

fn run(
    controller: Controller,
    options: CaptureOptions,
    sink: Box<dyn FnMut(Action) + Send>,
    local_input: Box<dyn FnMut(LocalInput, Origin) + Send>,
    commands: mpsc::Receiver<Command>,
    ready: mpsc::Sender<windows::core::Result<u32>>,
) {
    crate::init_dpi_awareness();
    ole_init();
    // SAFETY: standard window-class registration and creation for this thread.
    let setup = unsafe {
        (|| -> windows::core::Result<(HWND, HHOOK, HHOOK)> {
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: w!("LegatoCapture"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WINDOW_EX_STYLE::default(),
                w!("LegatoCapture"),
                w!("Legato"),
                WS_POPUP,
                0,
                0,
                64,
                64,
                None,
                None,
                Some(instance),
                None,
            )?;
            // Alpha 1, not 0: fully transparent windows don't get mouse messages, and it's
            // WM_SETCURSOR on this window that hides the cursor.
            SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA)?;
            claim_raw_input(window)?;
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(instance), 0)?;
            let keyboard =
                match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(instance), 0) {
                    Ok(hook) => hook,
                    Err(e) => {
                        let _ = UnhookWindowsHookEx(mouse);
                        return Err(e);
                    }
                };
            Ok((window, mouse, keyboard))
        })()
    };
    let (window, mouse, keyboard) = match setup {
        Ok(handles) => handles,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    STATE.with_borrow_mut(|s| {
        *s = Some(State {
            controller,
            sink,
            local_input,
            options,
            commands,
            out: Vec::new(),
            draining: Vec::new(),
            window,
            pin: None,
            last_pos: None,
            raw: (0, 0),
            raw_seen: false,
            left_down: false,
            catching: false,
            where_: None,
            key_noted: None,
            peer_moved: false,
        });
    });
    if let Err(e) = crate::drop::register(window) {
        tracing::warn!("file drags can't cross: {e}");
    }
    // SAFETY: no preconditions.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    let mut msg = MSG::default();
    // SAFETY: standard message loop on this thread.
    'outer: while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        if msg.message == crate::drop::WM_FILES_ENTERED {
            if let Some(files) = crate::drop::ENTERED.with_borrow_mut(Option::take) {
                let effects = STATE.with_borrow_mut(|s| {
                    s.as_mut()
                        .map(|s| s.handle(Event::Carrying(Some(files))).1)
                        .unwrap_or_default()
                });
                apply(effects);
            }
            continue;
        }
        if msg.message == WM_APP {
            loop {
                let next = STATE.with_borrow_mut(|s| {
                    let s = s.as_mut()?;
                    let command = s.commands.try_recv().ok()?;
                    Some(s.on_command(command))
                });
                match next {
                    None => break,
                    Some(None) => break 'outer,
                    Some(Some(effects)) => apply(effects),
                }
            }
            continue;
        }
        // SAFETY: dispatching a message we just received.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Don't leave the cursor pinned and hidden.
    if let Some(pin) = STATE.with_borrow(|s| s.as_ref().and_then(|s| s.pin)) {
        apply(vec![Effect::Unpin(pin)]);
    }
    STATE.with_borrow_mut(|s| *s = None);
    crate::drop::unregister(window);
    // SAFETY: tearing down what `setup` created.
    unsafe {
        let _ = UnhookWindowsHookEx(keyboard);
        let _ = UnhookWindowsHookEx(mouse);
        let _ = DestroyWindow(window);
        windows::Win32::System::Ole::OleUninitialize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use legato_core::controller::ControllerConfig;
    use legato_core::{Layout, MachineId};
    use legato_proto::{Control, Datagram, Display, Screens};
    use std::assert_matches;

    fn layout(local: Rect) -> Layout {
        let screens = |bounds| Screens {
            displays: vec![Display {
                id: 1,
                bounds,
                pixel_scale: 1.0,
                ui_scale: 1.0,
                primary: true,
                name: String::new(),
            }],
            native_per_desk: 1.0,
        };
        let mut layout = Layout::new(screens(local));
        layout.place_at(
            MachineId(1),
            screens(Rect::new(0.0, 0.0, 1920.0, 1080.0)),
            Point::new(local.x, local.bottom()),
        );
        layout
    }

    fn state(local: Rect) -> (State, mpsc::Receiver<Action>) {
        let (sink, actions) = mpsc::channel();
        let (_, commands) = mpsc::channel();
        let state = State {
            controller: Controller::new(
                ControllerConfig {
                    push_distance: 0.0,
                    ..Default::default()
                },
                layout(local),
            ),
            sink: Box::new(move |action| {
                sink.send(action).unwrap();
            }),
            local_input: Box::new(|_, _| {}),
            options: CaptureOptions::default(),
            commands,
            out: vec![],
            draining: vec![],
            window: HWND::default(),
            pin: None,
            last_pos: None,
            raw: (0, 0),
            raw_seen: false,
            left_down: false,
            catching: false,
            where_: None,
            key_noted: None,
            peer_moved: false,
        };
        (state, actions)
    }

    #[test]
    fn caps_lock_counts_only_the_first_physical_down() {
        use windows::Win32::UI::WindowsAndMessaging::WM_KEYUP;
        let (mut state, actions) = state(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        let mut info = KBDLLHOOKSTRUCT {
            scanCode: 0x3a,
            ..Default::default()
        };
        info.dwExtraInfo = crate::INJECTED_TAG;
        state.on_key(WM_KEYDOWN, &info);
        info.dwExtraInfo = 0;
        info.flags = LLKHF_INJECTED;
        state.on_key(WM_KEYDOWN, &info);
        assert!(actions.try_recv().is_err());
        info.flags = Default::default();
        for msg in [WM_KEYDOWN, WM_KEYDOWN, WM_KEYUP] {
            assert_eq!(state.on_key(msg, &info).0, Verdict::Pass);
        }
        assert_eq!(
            actions.try_iter().collect::<Vec<_>>(),
            [Action::CapsPress { native: true }]
        );
    }

    #[test]
    fn raw_motion_while_driving_the_peer_is_not_a_push_after_release() {
        let (mut state, _actions) = state(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        state.handle(Event::LocalMotion {
            pos: Point::new(500.0, 1079.0),
            attempted: Point::new(0.0, 10.0),
        });
        let pin = state.pin.expect("pushing past the edge captures");

        // Raw input keeps counting while the cursor is pinned; captured moves use the pin.
        state.raw = (0, 4000);
        state.raw_seen = true;
        state.on_mouse(
            WM_MOUSEMOVE,
            &MSLLHOOKSTRUCT {
                pt: POINT {
                    x: pin.x + 3,
                    y: pin.y + 40,
                },
                ..Default::default()
            },
        );
        assert_eq!(state.raw, (0, 0));

        // Raw input that arrives after the last pinned move is dropped on release too.
        state.raw = (0, 4000);
        state.out.push(Action::Release {
            warp: Point::new(500.0, 1070.0),
        });
        state.drain();
        assert_eq!(state.pin, None);
        assert_eq!(state.raw, (0, 0));
    }

    #[test]
    fn display_changes_repin_capture_without_jumping_or_releasing_the_drag() {
        let (mut state, actions) = state(Rect::new(0.0, 0.0, 1920.0, 1080.0));
        state.handle(Event::LocalMotion {
            pos: Point::new(500.0, 1079.0),
            attempted: Point::new(0.0, 10.0),
        });
        assert_eq!(state.pin, Some(POINT { x: 960, y: 540 }));
        state.handle(Event::Button {
            button: Button::Left,
            down: true,
        });
        let before = actions
            .try_iter()
            .collect::<Vec<_>>()
            .into_iter()
            .find_map(|a| match a {
                Action::Send {
                    msg: Control::Enter { pos, .. },
                    ..
                } => Some(pos),
                _ => None,
            })
            .unwrap();
        // Move/shrink the primary display so its old anchor is no longer on any screen.
        let new_layout = layout(Rect::new(-1280.0, 0.0, 1280.0, 720.0));
        let effects = state
            .on_command(Command::SetLayout(new_layout.clone()))
            .unwrap();
        assert_matches!(&effects[..], [Effect::Pin(POINT { x: -640, y: 360 })]);
        assert_eq!(state.pin, Some(POINT { x: -640, y: 360 }));
        assert_eq!(actions.try_iter().collect::<Vec<_>>(), [Action::Capture]);
        assert!(
            state
                .on_command(Command::SetLayout(new_layout))
                .unwrap()
                .is_empty()
        );

        // No native calls: simulate the next hook position relative to the new anchor.
        let (verdict, _) = state.on_mouse(
            WM_MOUSEMOVE,
            &MSLLHOOKSTRUCT {
                pt: POINT { x: -636, y: 363 },
                ..Default::default()
            },
        );
        assert_eq!(verdict, Verdict::Swallow);
        let motion = actions
            .try_iter()
            .find_map(|a| match a {
                Action::Datagram {
                    msg: Datagram::Motion { pos, .. },
                    ..
                } => Some(pos),
                _ => None,
            })
            .unwrap();
        assert_eq!(motion, Point::new(before.x + 4.0, before.y + 3.0));
        state.handle(Event::Button {
            button: Button::Left,
            down: false,
        });
        assert!(actions.try_iter().any(|a| matches!(
            a,
            Action::Send {
                to: MachineId(1),
                msg: Control::Button { down: false, .. }
            }
        )));
    }
}
