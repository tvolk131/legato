//! Tests against the real input system. They move the cursor, so they're ignored by
//! default: `cargo test -p legato-windows -- --ignored --test-threads=1`. CI runs them.
#![cfg(windows)]

use std::sync::mpsc;
use std::time::Duration;

use legato_core::controller::{Action, Controller, ControllerConfig, Event, Portal};
use legato_core::{Align, Layout, MachineId, Side};
use legato_proto::{Control, Display, Rect, Screens};
use legato_windows::{Capture, CaptureOptions, Command, screens};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

const PEER: MachineId = MachineId(1);

/// A peer with one display of `width` × `height` points, placed to the right of this PC's
/// rightmost display, which is returned too.
fn peer_to_the_right(local: &Screens, width: f64, height: f64) -> (Layout, Rect) {
    let rightmost = (0..local.displays.len())
        .max_by(|&a, &b| {
            local.displays[a]
                .bounds
                .right()
                .total_cmp(&local.displays[b].bounds.right())
        })
        .unwrap();
    let mut layout = Layout::new(local.clone());
    let peer = Screens {
        displays: vec![Display {
            id: 1,
            bounds: Rect::new(0.0, 0.0, width, height),
            pixel_scale: 2.0,
            ui_scale: 1.0,
            primary: true,
            name: "peer".into(),
        }],
        native_per_desk: 1.0,
    };
    assert!(layout.place_next_to_local(PEER, peer, rightmost, Side::Right, Align::Center, 0.0));
    (layout, local.displays[rightmost].bounds)
}

/// Crossing without having to push past the edge.
fn no_push() -> ControllerConfig {
    ControllerConfig {
        push_distance: 0.0,
        ..Default::default()
    }
}

/// Captures this PC's input, taking the test's injected input as the user's own. The
/// controller's actions arrive on the receiver.
fn start_capture(config: ControllerConfig, layout: Layout) -> (Capture, mpsc::Receiver<Action>) {
    let (tx, rx) = mpsc::channel();
    let capture = Capture::start(
        Controller::new(config, layout),
        CaptureOptions {
            accept_injected: true,
        },
        move |action| {
            let _ = tx.send(action);
        },
        |_, _| {},
    )
    .unwrap();
    (capture, rx)
}

fn centered_window(primary: Rect) -> (i32, i32, i32, i32) {
    let (w, h) = (640, 360);
    (
        primary.center().x as i32 - w / 2,
        primary.center().y as i32 - h / 2,
        w,
        h,
    )
}

fn set_portal(capture: &Capture, window: HWND, remote: Rect) {
    capture.send(Command::SetPortal(Some(Portal {
        peer: PEER,
        remote,
        window: window.0 as usize as u64,
    })));
}

/// What went to the peer since the last call: (entered, clicks, this key's events).
fn sent_counts(
    rx: &mpsc::Receiver<Action>,
    key_usage: u16,
    wait: Duration,
) -> (usize, usize, usize) {
    std::thread::sleep(wait);
    let actions: Vec<Action> = rx.try_iter().collect();
    let count = |matches: &dyn Fn(&Control) -> bool| {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Send { to: PEER, msg } if matches(msg)))
            .count()
    };
    (
        count(&|m| matches!(m, Control::Enter { .. })),
        count(&|m| matches!(m, Control::Button { .. })),
        count(&|m| matches!(m, Control::Key { usage, .. } if *usage == key_usage)),
    )
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).unwrap() };
    p
}

fn send(inputs: &[INPUT]) {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "SendInput was blocked");
    std::thread::sleep(Duration::from_millis(30));
}

fn mouse_input(mi: MOUSEINPUT) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    }
}

fn keyboard_input(ki: KEYBDINPUT) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

fn mouse_move(dx: i32, dy: i32) {
    send(&[mouse_input(MOUSEINPUT {
        dx,
        dy,
        dwFlags: MOUSEEVENTF_MOVE,
        ..Default::default()
    })]);
}

fn key(scancode: u16, down: bool) {
    let mut flags = KEYEVENTF_SCANCODE;
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    send(&[keyboard_input(KEYBDINPUT {
        wVk: VIRTUAL_KEY(0),
        wScan: scancode,
        dwFlags: flags,
        ..Default::default()
    })]);
}

#[test]
fn reports_displays() {
    let s = screens();
    assert!(!s.displays.is_empty());
    assert_eq!(s.displays.iter().filter(|d| d.primary).count(), 1, "{s:?}");
    assert!(s.native_per_desk >= 1.0, "{s:?}");
    for [left, right] in s.displays.array_windows() {
        assert!(
            left.bounds.x <= right.bounds.x,
            "sorted left to right: {s:?}"
        );
    }
}

#[test]
#[ignore = "moves the cursor"]
fn crossing_an_edge_captures_forwards_input_and_a_yield_parks() {
    let local = screens();
    let (layout, edge) = peer_to_the_right(&local, 1000.0, 800.0);
    let (capture, rx) = start_capture(no_push(), layout);

    let start = POINT {
        x: edge.right() as i32 - 3,
        y: edge.center().y as i32,
    };
    unsafe { SetCursorPos(start.x, start.y).unwrap() };
    for _ in 0..10 {
        mouse_move(25, 0);
    }
    let actions: Vec<Action> = rx.try_iter().collect();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Send {
                to: PEER,
                msg: Control::Enter { .. }
            }
        )),
        "never entered the peer: {actions:?}, cursor at {:?}",
        cursor()
    );

    // Captured: the cursor is pinned in the middle of the primary display...
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let pinned = cursor();
    assert!(
        (pinned.x - primary.center().x as i32).abs() <= 1
            && (pinned.y - primary.center().y as i32).abs() <= 1,
        "cursor not pinned: {pinned:?}"
    );
    // ...and motion and keys go to the peer instead of Windows.
    mouse_move(-10, 5);
    mouse_move(-10, 5);
    key(0x64, true); // F13
    key(0x64, false);
    let actions: Vec<Action> = rx.try_iter().collect();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Datagram { to: PEER, .. })),
        "{actions:?}"
    );
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Send {
                msg: Control::Key {
                    usage: 0x68,
                    down: true
                },
                ..
            }
        )),
        "{actions:?}"
    );
    assert_eq!(
        cursor(),
        pinned,
        "swallowed motion must not move the cursor"
    );

    // The peer's own mouse takes over: the pointer is still over there, so this PC's
    // cursor stays parked and hidden...
    capture.send(Command::Event(Event::PeerYield(PEER)));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(cursor(), pinned, "a yield must leave the cursor parked");
    // ...while the peer says where its own mouse takes the pointer...
    capture.send(Command::Event(Event::PeerPointer {
        peer: PEER,
        seq: 1,
        pos: legato_proto::Point::new(700.0, 300.0),
    }));
    std::thread::sleep(Duration::from_millis(100));
    let actions: Vec<Action> = rx.try_iter().collect();
    assert!(
        !actions.iter().any(|a| matches!(
            a,
            Action::Release { .. }
                | Action::Send {
                    msg: Control::Leave | Control::Enter { .. },
                    ..
                }
        )),
        "{actions:?}"
    );
    // ...and this PC's mouse carries on from there, not from where it last was.
    mouse_move(-10, 0);
    let actions: Vec<Action> = rx.try_iter().collect();
    let resumed_at = actions.iter().find_map(|a| match a {
        Action::Send {
            msg: Control::Enter { pos, .. },
            ..
        } => Some(*pos),
        _ => None,
    });
    assert_eq!(
        resumed_at,
        Some(legato_proto::Point::new(700.0, 300.0)),
        "{actions:?}"
    );
    assert_eq!(cursor(), pinned, "resuming must keep the cursor parked");

    // Losing the peer brings the cursor back where it left Windows.
    capture.send(Command::Event(Event::PeerLost(PEER)));
    std::thread::sleep(Duration::from_millis(200));
    let back = cursor();
    assert!(
        back.x >= edge.right() as i32 - 2,
        "cursor not returned to the edge: {back:?}"
    );

    drop(capture);
}

#[test]
#[ignore = "moves the cursor"]
fn injected_moves_land_exactly_and_are_not_local_input() {
    use legato_core::{Inject, LocalInput};
    let local = screens();
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let (tx, rx) = mpsc::channel::<LocalInput>();
    let capture = Capture::start(
        Controller::new(ControllerConfig::default(), Layout::new(local)),
        CaptureOptions {
            accept_injected: true,
        },
        |_| {},
        move |input, _| {
            let _ = tx.send(input);
        },
    )
    .unwrap();
    let mut injector = legato_windows::Injector::new();
    let target = legato_proto::Point::new(primary.center().x + 37.0, primary.center().y + 11.0);
    injector.apply(&Inject::MoveTo { pos: target });
    std::thread::sleep(Duration::from_millis(100));
    let p = cursor();
    assert!(
        (p.x - target.x as i32).abs() <= 1 && (p.y - target.y as i32).abs() <= 1,
        "cursor at {p:?}, wanted {target:?}"
    );
    assert_eq!(
        rx.try_iter().count(),
        0,
        "our own injection counted as local input"
    );

    // Untagged input (like the user's mouse) is reported.
    mouse_move(8, 0);
    assert!(
        rx.try_iter()
            .any(|i| matches!(i, LocalInput::Motion { .. }))
    );
    drop(capture);
}

mod viewer {
    //! A stand-in for the app's viewer window: shown on its own thread, like iced's UI
    //! thread, optionally slow to handle its messages, like a thread busy drawing.

    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
        GetMessageW, GetWindowThreadProcessId, MSG, PostThreadMessageW, RegisterClassW,
        SetForegroundWindow, TranslateMessage, WM_QUIT, WNDCLASSW, WS_EX_TOPMOST, WS_POPUP,
        WS_VISIBLE,
    };
    use windows::core::w;

    unsafe extern "system" fn proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub struct Viewer {
        pub hwnd: HWND,
        thread_id: u32,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Viewer {
        /// A borderless window at `(x, y, w, h)` whose thread takes `busy` over each
        /// message.
        pub fn open(x: i32, y: i32, w: i32, h: i32, busy: Duration) -> Self {
            Self::open_with(x, y, w, h, busy, false)
        }

        /// As [`Viewer::open`], with the thread registered for raw mouse and keyboard
        /// input the way winit registers the app's UI thread (delivered while in front).
        pub fn open_with_raw_input(x: i32, y: i32, w: i32, h: i32) -> Self {
            Self::open_with(x, y, w, h, Duration::ZERO, true)
        }

        fn open_with(x: i32, y: i32, w: i32, h: i32, busy: Duration, raw_input: bool) -> Self {
            let (tx, rx) = mpsc::channel();
            let thread = std::thread::spawn(move || unsafe {
                let instance = GetModuleHandleW(None).unwrap().into();
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    hInstance: instance,
                    lpszClassName: w!("LegatoTestViewer"),
                    ..Default::default()
                });
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST,
                    w!("LegatoTestViewer"),
                    w!("Legato test viewer"),
                    WS_POPUP | WS_VISIBLE,
                    x,
                    y,
                    w,
                    h,
                    None,
                    None,
                    Some(instance),
                    None,
                )
                .unwrap();
                if raw_input {
                    use windows::Win32::UI::Input::{
                        RAWINPUTDEVICE, RIDEV_DEVNOTIFY, RegisterRawInputDevices,
                    };
                    // winit targets a hidden window of the UI thread.
                    let target = CreateWindowExW(
                        Default::default(),
                        w!("LegatoTestViewer"),
                        w!("raw input target"),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(instance),
                        None,
                    )
                    .unwrap();
                    let devices = [0x02u16, 0x06].map(|usage| RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: usage,
                        dwFlags: RIDEV_DEVNOTIFY,
                        hwndTarget: target,
                    });
                    RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32).unwrap();
                }
                tx.send((hwnd.0 as usize, GetCurrentThreadId())).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    if !busy.is_zero() {
                        std::thread::sleep(busy);
                    }
                }
                let _ = DestroyWindow(hwnd);
            });
            let (hwnd, thread_id) = rx.recv().unwrap();
            std::thread::sleep(Duration::from_millis(200));
            Self {
                hwnd: HWND(hwnd as *mut _),
                thread_id,
                thread: Some(thread),
            }
        }

        /// Tries to make this the foreground window (Windows may refuse). Returns whether
        /// it is.
        pub fn focus(&self) -> bool {
            focus(self.hwnd)
        }
    }

    /// Tries to make `hwnd` the foreground window. Returns whether it is.
    pub fn focus(hwnd: HWND) -> bool {
        unsafe {
            let current = GetForegroundWindow();
            let theirs = GetWindowThreadProcessId(current, None);
            let ours = GetCurrentThreadId();
            let attached = theirs != 0 && AttachThreadInput(ours, theirs, true).as_bool();
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(ours, theirs, false);
            }
            std::thread::sleep(Duration::from_millis(200));
            GetForegroundWindow() == hwnd
        }
    }

    impl Drop for Viewer {
        fn drop(&mut self) {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

fn click(down: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP};
    send(&[mouse_input(MOUSEINPUT {
        dwFlags: if down {
            MOUSEEVENTF_LEFTDOWN
        } else {
            MOUSEEVENTF_LEFTUP
        },
        ..Default::default()
    })]);
}

/// What `WindowFromPoint` (which the portal goes by) finds at `(x, y)`: `viewer`, or
/// what else and why.
fn window_at(x: i32, y: i32, viewer: windows::Win32::Foundation::HWND) -> String {
    use windows::Win32::Foundation::{CloseHandle, RECT};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GW_HWNDNEXT, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
        GetTopWindow, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW,
        GetWindowThreadProcessId, IsWindowVisible, WindowFromPoint,
    };
    unsafe {
        let under = WindowFromPoint(POINT { x, y });
        let root = GetAncestor(under, GA_ROOT);
        if root == viewer {
            return "the viewer".into();
        }
        let mut name = [0u16; 128];
        let len = GetClassNameW(root, &mut name) as usize;
        let mut cloaked = 0u32;
        let cloak = DwmGetWindowAttribute(
            root,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        );
        let mut r = RECT::default();
        let _ = GetWindowRect(root, &mut r);
        // Where it and the viewer come in the z-order, from the top.
        let (mut at, mut viewer_at, mut i) = (None, None, 0);
        let mut next = GetTopWindow(None).ok();
        while let Some(h) = next.filter(|h| !h.is_invalid() && i < 4096) {
            if h == root {
                at = Some(i);
            }
            if h == viewer {
                viewer_at = Some(i);
            }
            next = GetWindow(h, GW_HWNDNEXT).ok();
            i += 1;
        }
        let mut title = [0u16; 128];
        let title_len = GetWindowTextW(root, &mut title) as usize;
        let mut pid = 0u32;
        GetWindowThreadProcessId(root, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .ok()
            .and_then(|p| {
                let mut path = [0u16; 260];
                let mut size = path.len() as u32;
                let ok = QueryFullProcessImageNameW(
                    p,
                    PROCESS_NAME_WIN32,
                    windows::core::PWSTR(path.as_mut_ptr()),
                    &mut size,
                )
                .is_ok();
                let _ = CloseHandle(p);
                ok.then(|| String::from_utf16_lossy(&path[..size as usize]))
            })
            .unwrap_or_default();
        format!(
            "{} \"{}\" of {} (foreground {}, visible {}, cloaked {cloaked} {}, extended style \
             {:#x}, at {},{} to {},{}, z-order {at:?} vs the viewer's {viewer_at:?})",
            String::from_utf16_lossy(&name[..len]),
            String::from_utf16_lossy(&title[..title_len]),
            process.rsplit('\\').next().unwrap_or_default(),
            GetForegroundWindow() == root,
            IsWindowVisible(root).as_bool(),
            if cloak.is_ok() {
                "(read)"
            } else {
                "(unreadable)"
            },
            GetWindowLongW(root, GWL_EXSTYLE) as u32,
            r.left,
            r.top,
            r.right,
            r.bottom
        )
    }
}

fn windows_key(down: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_EXTENDEDKEY, VK_LWIN};
    let mut flags = KEYEVENTF_EXTENDEDKEY;
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    send(&[keyboard_input(KEYBDINPUT {
        wVk: VK_LWIN,
        wScan: 0x5b,
        dwFlags: flags,
        ..Default::default()
    })]);
}

/// The low-level hook can report a position above the monitor while the visible
/// pointer stays on its top row. That still belongs to the full-screen viewer.
#[test]
#[ignore = "moves the cursor and shows a window"]
fn pushing_above_the_full_screen_viewer_keeps_the_drag_at_the_top() {
    use legato_proto::{Button, Datagram};

    let local = screens();
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let (layout, _) = peer_to_the_right(&local, 1512.0, 982.0);
    let (x, y) = (primary.x as i32, primary.y as i32);
    let (w, h) = (primary.width as i32, primary.height as i32);
    let viewer = viewer::Viewer::open(x, y, w, h, Duration::ZERO);
    viewer.focus();
    let cx = x + w / 2;
    let under = window_at(cx, y, viewer.hwnd);
    if under != "the viewer" {
        eprintln!("skipped: the viewer's top edge is covered by {under}");
        return;
    }
    let remote = Rect::new(0.0, -primary.height, primary.width, primary.height);
    let (capture, rx) = start_capture(ControllerConfig::default(), layout);
    set_portal(&capture, viewer.hwnd, remote);
    std::thread::sleep(Duration::from_millis(100));
    // Establish the portal and a held button just below the monitor's top edge.
    unsafe { SetCursorPos(cx, y + 1).unwrap() };
    mouse_move(0, -1);
    click(true);
    std::thread::sleep(Duration::from_millis(100));
    let started: Vec<_> = rx.try_iter().collect();
    for _ in 0..10 {
        mouse_move(0, -30);
    }
    // Release before asserting so a failure cannot leave the runner's button held.
    click(false);
    std::thread::sleep(Duration::from_millis(100));
    let actions: Vec<_> = rx.try_iter().collect();
    assert!(
        started.iter().any(|a| matches!(
            a,
            Action::Send {
                msg: Control::Button {
                    button: Button::Left,
                    down: true,
                    ..
                },
                ..
            }
        )),
        "the drag did not start: {started:?}"
    );

    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor).unwrap() };
    eprintln!("top-edge drag: cursor {cursor:?}, actions {actions:?}");
    assert_eq!(cursor.y, y, "the pointer left the monitor's top edge");
    assert!(
        !actions.iter().any(|a| matches!(
            a,
            Action::Capture
                | Action::EnterPortal { .. }
                | Action::Send {
                    msg: Control::Leave,
                    ..
                }
        )),
        "the drag left the viewer: {actions:?}"
    );
    let moves: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Datagram {
                msg: Datagram::Motion { pos, .. },
                ..
            } => Some(pos),
            _ => None,
        })
        .collect();
    assert!(!moves.is_empty(), "no motion reached the Mac: {actions:?}");
    assert!(
        moves.iter().all(|p| (p.y - remote.top()).abs() < 1.0),
        "motion wrapped away from the top: {moves:?}"
    );
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Send {
                msg: Control::Button {
                    button: Button::Left,
                    down: false,
                    ..
                },
                ..
            }
        )),
        "the Mac did not receive the release: {actions:?}"
    );
}

/// Virtual monitor mode: with the pointer over the viewer's picture, clicks and keys go
/// to the Mac whether or not the viewer window has focus, however busy its thread is, and
/// even with no motion since the viewer appeared or since the Mac took its cursor back.
#[test]
#[ignore = "moves the cursor and shows a window"]
fn keys_go_through_the_portal_whether_or_not_the_viewer_has_focus() {
    let local = screens();
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let (layout, _) = peer_to_the_right(&local, 1512.0, 982.0);
    let (capture, rx) = start_capture(ControllerConfig::default(), layout);

    let (x, y, w, h) = centered_window(primary);
    let (cx, cy) = (x + w / 2, y + h / 2);
    let sent = || sent_counts(&rx, 0x68, Duration::from_millis(100));
    let press = || {
        key(0x64, true); // F13
        key(0x64, false);
    };
    let mut failures = Vec::new();
    for (focused, busy_ms) in [(false, 0), (true, 0), (false, 40), (true, 40)] {
        let viewer = viewer::Viewer::open(x, y, w, h, Duration::from_millis(busy_ms));
        let has_focus = focused && viewer.focus();
        let under = window_at(cx, cy, viewer.hwnd);
        let case = format!(
            "viewer focused: {has_focus} (asked {focused}), its thread busy {busy_ms} ms per \
             message, WindowFromPoint says: {under}"
        );
        eprintln!("{case}");
        if under != "the viewer" {
            // Some runner images show a window above everything (a sign-in prompt).
            eprintln!("  skipped: something else covers the viewer here");
            continue;
        }
        let mut check = |what: &str, got: (usize, usize, usize), want: (usize, usize, usize)| {
            let line = format!(
                "  {what}: entered {}, clicks {}, keys {}",
                got.0, got.1, got.2
            );
            eprintln!("{line}");
            if got != want {
                failures.push(format!("{case}\n{line}, wanted {want:?}"));
            }
        };

        // The viewer appears under a resting pointer.
        unsafe { SetCursorPos(cx, cy).unwrap() };
        std::thread::sleep(Duration::from_millis(50));
        set_portal(
            &capture,
            viewer.hwnd,
            Rect::new(1512.0, 0.0, 1920.0, 1080.0),
        );
        let _ = sent();
        press();
        check("typing before any motion", sent(), (1, 0, 2));

        mouse_move(3, 0);
        mouse_move(-3, 0);
        click(true);
        click(false);
        press();
        check("moving, clicking and typing", sent(), (0, 2, 2));

        // The Mac's own trackpad or keyboard was used, so it took its cursor back.
        capture.send(Command::Event(Event::PeerYield(PEER)));
        let _ = sent();
        click(true);
        click(false);
        press();
        check(
            "clicking after the Mac took over, without moving",
            sent(),
            (1, 2, 2),
        );

        capture.send(Command::Event(Event::PeerYield(PEER)));
        let _ = sent();
        press();
        check(
            "typing after the Mac took over, without moving",
            sent(),
            (1, 0, 2),
        );

        // Off the picture before the next case.
        unsafe { SetCursorPos(x - 50, y - 50).unwrap() };
        mouse_move(-3, 0);
        capture.send(Command::SetPortal(None));
        let _ = sent();
        drop(viewer);
    }

    // Full screen, like the user's: off the picture, the Windows key opens Start (and the
    // taskbar over the viewer); then Start is closed in a few ways, and typing on the
    // picture should reach the Mac each time.
    let (fx, fy, fw, fh) = (
        primary.x as i32,
        primary.y as i32,
        primary.width as i32,
        primary.height as i32,
    );
    let (mx, my) = (fx + fw / 2, fy + fh / 3);
    let taskbar = unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect};
        let mut r = windows::Win32::Foundation::RECT::default();
        FindWindowW(windows::core::w!("Shell_TrayWnd"), None)
            .ok()
            .and_then(|t| GetWindowRect(t, &mut r).ok())
            .map(|()| r)
    };
    eprintln!("taskbar at {taskbar:?}");
    for close in ["Escape", "a click outside Start", "a click on the taskbar"] {
        let viewer = viewer::Viewer::open(fx, fy, fw, fh, Duration::ZERO);
        set_portal(
            &capture,
            viewer.hwnd,
            Rect::new(1512.0, 0.0, 1920.0, 1080.0),
        );
        let before = window_at(mx, my, viewer.hwnd);
        if before != "the viewer" {
            eprintln!("[{close}] skipped: something else covers the viewer: {before}");
            capture.send(Command::SetPortal(None));
            continue;
        }
        // Off the picture: onto a taskbar, or anywhere, then back.
        unsafe { SetCursorPos(fx + fw - 2, fy + 2).unwrap() };
        std::thread::sleep(Duration::from_millis(50));
        capture.send(Command::Event(Event::PeerYield(PEER)));
        let _ = sent();
        windows_key(true);
        windows_key(false);
        std::thread::sleep(Duration::from_millis(1500));
        eprintln!(
            "[{close}] with Start open, at the middle: {}",
            window_at(mx, my, viewer.hwnd)
        );
        match close {
            "Escape" => {
                key(0x01, true);
                key(0x01, false);
            }
            "a click outside Start" => {
                unsafe { SetCursorPos(fx + 20, fy + 20).unwrap() };
                click(true);
                click(false);
            }
            _ => {
                if let Some(t) = taskbar {
                    unsafe {
                        SetCursorPos(t.left + (t.right - t.left) / 4, (t.top + t.bottom) / 2)
                            .unwrap()
                    };
                    click(true);
                    click(false);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1000));
        for (name, (px, py)) in [
            ("the middle", (mx, my)),
            ("top left", (fx + 40, fy + 40)),
            ("bottom middle", (fx + fw / 2, fy + fh - 80)),
        ] {
            eprintln!(
                "[{close}] with Start closed, at {name}: {}",
                window_at(px, py, viewer.hwnd)
            );
        }
        let _ = sent();
        unsafe { SetCursorPos(mx, my).unwrap() };
        mouse_move(3, 0);
        mouse_move(-3, 0);
        press();
        let got = sent();
        let line = format!(
            "[{close}]   moving onto the picture and typing: entered {}, clicks {}, keys {}",
            got.0, got.1, got.2
        );
        eprintln!("{line}");
        if got != (1, 0, 2) {
            failures.push(format!(
                "after closing Start with {close}: {line}, wanted (1, 0, 2)"
            ));
        }
        capture.send(Command::SetPortal(None));
        drop(viewer);
        std::thread::sleep(Duration::from_millis(300));
    }
    drop(capture);
    assert!(failures.is_empty(), "{failures:#?}");
}

mod winit_viewer {
    //! The app's viewer is a winit window: this is one, on its own thread.

    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::Foundation::HWND;
    use winit::application::ApplicationHandler;
    use winit::dpi::{PhysicalPosition, PhysicalSize};
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
    use winit::platform::windows::EventLoopBuilderExtWindows;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::{Window, WindowAttributes, WindowId, WindowLevel};

    struct App {
        attributes: Option<WindowAttributes>,
        window: Option<Window>,
        hwnd: mpsc::Sender<isize>,
    }

    impl ApplicationHandler for App {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if let Some(attributes) = self.attributes.take() {
                let window = event_loop.create_window(attributes).unwrap();
                if let Ok(handle) = window.window_handle()
                    && let RawWindowHandle::Win32(h) = handle.as_raw()
                {
                    let _ = self.hwnd.send(h.hwnd.get());
                }
                self.window = Some(window);
            }
        }

        fn user_event(&mut self, event_loop: &ActiveEventLoop, (): ()) {
            event_loop.exit();
        }

        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    pub struct WinitViewer {
        pub hwnd: HWND,
        proxy: EventLoopProxy<()>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl WinitViewer {
        /// A borderless, always-on-top winit window at `(x, y, w, h)`. Only one per
        /// process: winit allows a single event loop.
        pub fn open(x: i32, y: i32, w: u32, h: u32) -> Self {
            let (hwnd_tx, hwnd_rx) = mpsc::channel();
            let (proxy_tx, proxy_rx) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                let event_loop = EventLoop::with_user_event()
                    .with_any_thread(true)
                    .build()
                    .unwrap();
                proxy_tx.send(event_loop.create_proxy()).unwrap();
                let attributes = Window::default_attributes()
                    .with_title("Legato test winit viewer")
                    .with_decorations(false)
                    .with_position(PhysicalPosition::new(x, y))
                    .with_inner_size(PhysicalSize::new(w, h))
                    .with_window_level(WindowLevel::AlwaysOnTop);
                let mut app = App {
                    attributes: Some(attributes),
                    window: None,
                    hwnd: hwnd_tx,
                };
                event_loop.run_app(&mut app).unwrap();
            });
            let proxy = proxy_rx.recv().unwrap();
            let hwnd = hwnd_rx.recv().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            Self {
                hwnd: HWND(hwnd as *mut _),
                proxy,
                thread: Some(thread),
            }
        }
    }

    impl Drop for WinitViewer {
        fn drop(&mut self) {
            let _ = self.proxy.send_event(());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

/// The app's viewer registers the process for raw keyboard input (winit does, for device
/// events) and is a winit window. With it focused and the pointer on its picture, keys
/// still have to reach the Mac.
#[test]
#[ignore = "moves the cursor and shows windows"]
fn keys_go_through_the_portal_to_a_focused_winit_viewer() {
    let local = screens();
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let layout = || peer_to_the_right(&local, 1512.0, 982.0).0;
    let (x, y, w, h) = centered_window(primary);
    let (cx, cy) = (x + w / 2, y + h / 2);

    // Types on a focused window shown as a portal; returns what reached the peer. The
    // window is `hwnd`, or opened by `open` once sharing has started.
    type Open = dyn Fn() -> viewer::Viewer;
    let try_typing = |what: &str, hwnd: Option<windows::Win32::Foundation::HWND>, open: &Open| {
        let (capture, rx) = start_capture(ControllerConfig::default(), layout());
        let late = hwnd.is_none().then(open);
        let hwnd = hwnd.or(late.as_ref().map(|v| v.hwnd)).unwrap();
        set_portal(&capture, hwnd, Rect::new(1512.0, 0.0, 1920.0, 1080.0));
        let focused = viewer::focus(hwnd);
        unsafe { SetCursorPos(cx, cy).unwrap() };
        mouse_move(3, 0);
        mouse_move(-3, 0);
        for _ in 0..3 {
            key(0x1e, true); // A
            key(0x1e, false);
        }
        let (entered, _, keys) = sent_counts(&rx, 0x04, Duration::from_millis(150));
        let under = window_at(cx, cy, hwnd);
        eprintln!(
            "{what}: focused {focused}, under the pointer: {under}; entered {entered}, keys {keys}/6"
        );
        unsafe { SetCursorPos(x - 50, y - 50).unwrap() };
        mouse_move(-3, 0);
        capture.send(Command::SetPortal(None));
        drop(capture);
        drop(late);
        (under == "the viewer", entered, keys)
    };
    let open_raw = move || viewer::Viewer::open_with_raw_input(x, y, w, h);

    let mut failures = Vec::new();
    // Registered first, as winit's event loop is before sharing starts.
    let raw = open_raw();
    let (shown, entered, keys) = try_typing(
        "a window registered for raw input",
        Some(raw.hwnd),
        &open_raw,
    );
    if shown && (entered, keys) != (1, 6) {
        failures.push(format!("raw input window: entered {entered}, keys {keys}"));
    }
    drop(raw);
    // Registered after sharing started: taken back when the portal is set.
    let (shown, entered, keys) = try_typing(
        "a window registered for raw input after sharing started",
        None,
        &open_raw,
    );
    if shown && (entered, keys) != (1, 6) {
        failures.push(format!(
            "late raw input window: entered {entered}, keys {keys}"
        ));
    }
    let winit = winit_viewer::WinitViewer::open(x, y, w as u32, h as u32);
    let (shown, entered, keys) = try_typing("a winit window", Some(winit.hwnd), &open_raw);
    if shown && (entered, keys) != (1, 6) {
        failures.push(format!("winit window: entered {entered}, keys {keys}"));
    }
    drop(winit);
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Why the viewer froze while the app's main window was in front: both are windows of
/// the app's UI thread. After every update the UI redraws both, and winit paints one
/// window per turn of its loop, taking whichever `WM_PAINT` Windows hands out first.
/// This mimics that and counts which window gets painted, with each one in front.
#[test]
#[ignore = "shows windows"]
fn which_of_a_threads_windows_gets_painted_when_both_need_it() {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{RDW_INTERNALPAINT, RedrawWindow};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE,
        PeekMessageW, RegisterClassW, TranslateMessage, WM_PAINT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        WS_VISIBLE,
    };
    use windows::core::w;

    unsafe extern "system" fn proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
    let primary = screens()
        .displays
        .into_iter()
        .find(|d| d.primary)
        .unwrap()
        .bounds;
    let (x, y) = (primary.x as i32 + 40, primary.y as i32 + 40);
    unsafe {
        let instance = GetModuleHandleW(None).unwrap().into();
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: w!("LegatoPaintOrder"),
            ..Default::default()
        });
        let window = |title, dx| {
            CreateWindowExW(
                Default::default(),
                w!("LegatoPaintOrder"),
                title,
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x + dx,
                y,
                300,
                200,
                None,
                None,
                Some(instance),
                None,
            )
            .unwrap()
        };
        let (main, viewer) = (window(w!("main"), 0), window(w!("viewer"), 340));
        let mut summary = Vec::new();
        for (name, front) in [("main window in front", main), ("viewer in front", viewer)] {
            let focused = viewer::focus(front);
            let (mut main_paints, mut viewer_paints) = (0, 0);
            for _ in 0..300 {
                let _ = RedrawWindow(Some(main), None, None, RDW_INTERNALPAINT);
                let _ = RedrawWindow(Some(viewer), None, None, RDW_INTERNALPAINT);
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    if msg.message == WM_PAINT {
                        if msg.hwnd == main {
                            main_paints += 1;
                        } else if msg.hwnd == viewer {
                            viewer_paints += 1;
                        }
                        break;
                    }
                }
            }
            let line = format!(
                "{name} (focused {focused}): main painted {main_paints}, viewer {viewer_paints}"
            );
            eprintln!("{line}");
            summary.push(line);
        }
        // Only the viewer asks to be painted: it always is.
        let mut viewer_paints = 0;
        for _ in 0..300 {
            let _ = RedrawWindow(Some(viewer), None, None, RDW_INTERNALPAINT);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                if msg.message == WM_PAINT {
                    viewer_paints += usize::from(msg.hwnd == viewer);
                    break;
                }
            }
        }
        eprintln!("only the viewer repainted: viewer painted {viewer_paints}");
        let _ = DestroyWindow(main);
        let _ = DestroyWindow(viewer);
        assert_eq!(viewer_paints, 300, "{summary:?}");
    }
}

/// Windows' own view of the cursor: showing, suppressed (Windows hides it after touch or
/// pen until real mouse input), and whether it has an image (a window set none).
fn cursor_state() -> String {
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSOR_SUPPRESSED, CURSORINFO, GetCursorInfo,
    };
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info).unwrap() };
    format!(
        "showing {}, suppressed {}, image {}, at {},{}",
        info.flags.0 & CURSOR_SHOWING.0 != 0,
        info.flags.0 & CURSOR_SUPPRESSED.0 != 0,
        !info.hCursor.is_invalid(),
        info.ptScreenPos.x,
        info.ptScreenPos.y
    )
}

/// When the Mac takes over the PC (its trackpad pushed past the MacBook's edge), the PC's
/// cursor has to show where the Mac put it: whether or not the PC was driving the Mac
/// just before, and whichever of the Mac's "take it back" and "here's the pointer" comes
/// first.
#[test]
#[ignore = "moves the cursor"]
fn the_cursor_shows_when_the_peer_takes_over() {
    use legato_core::Inject;

    let local = screens();
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let (layout, edge) = peer_to_the_right(&local, 1000.0, 800.0);
    let (capture, _actions) = start_capture(no_push(), layout);
    let mut injector = legato_windows::Injector::new();
    // Where the peer puts the pointer when it takes over (the receiver's `MoveTo`).
    let target =
        |dx: f64| legato_proto::Point::new(primary.center().x + dx, primary.center().y - 120.0);
    let mut report = Vec::new();
    let mut note = |what: &str| {
        std::thread::sleep(Duration::from_millis(150));
        let line = format!("{what}: {}", cursor_state());
        eprintln!("{line}");
        report.push(line);
    };
    let drive_the_peer = || {
        unsafe { SetCursorPos(edge.right() as i32 - 3, edge.center().y as i32).unwrap() };
        for _ in 0..4 {
            mouse_move(25, 0);
        }
    };

    unsafe { SetCursorPos(primary.center().x as i32, primary.center().y as i32).unwrap() };
    mouse_move(5, 0);
    note("to start with");

    // How the peer takes over: its `Enter` reaches the capture (`PeerEntered`) and the
    // receiver (the `MoveTo`), in either order.
    let entered = || capture.send(Command::Event(Event::PeerEntered { peer: PEER, seq: 1 }));

    // 1. The PC wasn't driving the Mac: the Mac just takes over.
    entered();
    injector.apply(&Inject::MoveTo { pos: target(0.0) });
    note("1. the peer takes over an idle PC");
    injector.apply(&Inject::MoveTo { pos: target(40.0) });
    note("1. ...and moves it");

    // 2. The PC was driving the Mac, and gets its cursor back first (the usual order).
    drive_the_peer();
    note("2. driving the peer (cursor parked and hidden)");
    capture.send(Command::Event(Event::PeerYield(PEER)));
    note("2. the peer took its cursor back (still parked)");
    entered();
    injector.apply(&Inject::MoveTo { pos: target(80.0) });
    note("2. then the peer takes over");
    injector.apply(&Inject::MoveTo { pos: target(120.0) });
    note("2. ...and moves it");

    // 3. The PC was driving the Mac, and the Mac takes over before saying so.
    drive_the_peer();
    note("3. driving the peer again");
    entered();
    injector.apply(&Inject::MoveTo { pos: target(160.0) });
    note("3. the peer takes over before taking its cursor back");
    injector.apply(&Inject::MoveTo { pos: target(200.0) });
    note("3. ...and moves it");
    capture.send(Command::Event(Event::PeerYield(PEER)));
    note("3. then it says it took its cursor back");
    // Handing back late mustn't move the cursor from where the peer put it.
    let (after, placed) = (cursor(), target(200.0));
    let moved_back = (after.x - placed.x as i32).abs() > 2 || (after.y - placed.y as i32).abs() > 2;
    injector.apply(&Inject::MoveTo { pos: target(240.0) });
    note("3. ...and moves it again");

    // 4. Parked, and the peer's pointer arrives before the capture hears it came across.
    drive_the_peer();
    capture.send(Command::Event(Event::PeerYield(PEER)));
    note("4. driving the peer, which took its cursor back");
    injector.apply(&Inject::MoveTo { pos: target(280.0) });
    std::thread::sleep(Duration::from_millis(50));
    entered();
    note("4. the peer takes over, its pointer here first");
    // Coming out of parking mustn't move the cursor from where the peer put it.
    let (unparked, put) = (cursor(), target(280.0));
    let unpark_moved =
        (unparked.x - put.x as i32).abs() > 2 || (unparked.y - put.y as i32).abs() > 2;
    injector.apply(&Inject::MoveTo { pos: target(320.0) });
    note("4. ...and moves it");

    drop(capture);
    assert!(
        !moved_back,
        "the late hand-back moved the cursor to {after:?}, from where the peer put it ({placed:?})"
    );
    assert!(
        !unpark_moved,
        "coming out of parking moved the cursor to {unparked:?}, from where the peer put it ({put:?})"
    );
    let hidden: Vec<_> = report
        .iter()
        .filter(|l| {
            (l.contains("takes over") || l.contains("moves it"))
                && !(l.contains("showing true") && l.contains("image true"))
        })
        .collect();
    assert!(hidden.is_empty(), "cursor not shown: {hidden:#?}");
}

/// The Mac's own trackpad or mouse moves its pointer onto its extra display, shown here:
/// this PC's cursor goes to the same place on the picture, as the cursor of the machine
/// the screen belongs to, without handing this PC's input to the Mac.
#[test]
#[ignore = "moves the cursor and shows a window"]
fn the_pcs_cursor_follows_the_macs_own_pointer_on_its_display() {
    let local = screens();
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let (layout, edge) = peer_to_the_right(&local, 1512.0, 982.0);
    let (capture, rx) = start_capture(no_push(), layout);
    let (x, y, w, h) = centered_window(primary);
    let viewer = viewer::Viewer::open(x, y, w, h, Duration::ZERO);
    // The Mac's extra display, above its MacBook, shown here in the window.
    let remote = Rect::new(-96.0, -1080.0, 1920.0, 1080.0);
    set_portal(&capture, viewer.hwnd, remote);
    std::thread::sleep(Duration::from_millis(100));
    let under = window_at(x + w / 2, y + h / 2, viewer.hwnd);
    if under != "the viewer" {
        eprintln!("skipped: something else covers the viewer: {under}");
        return;
    }
    // This PC's own pointer is elsewhere, idle.
    unsafe { SetCursorPos(x - 50, y - 50).unwrap() };
    mouse_move(-2, 0);
    std::thread::sleep(Duration::from_millis(100));
    let _ = rx.try_iter().count();
    let report = |seq: u32, px: f64, py: f64| {
        capture.send(Command::Event(Event::PeerPointer {
            peer: PEER,
            seq,
            pos: legato_proto::Point::new(px, py),
        }));
        std::thread::sleep(Duration::from_millis(150));
        cursor()
    };
    let near = |p: POINT, qx: i32, qy: i32| (p.x - qx).abs() <= 2 && (p.y - qy).abs() <= 2;

    let middle = report(1, remote.center().x, remote.center().y);
    eprintln!("the Mac's pointer in the middle of its display: this PC's cursor at {middle:?}");
    assert!(near(middle, x + w / 2, y + h / 2), "{middle:?}");
    let stale = report(1, remote.x + 10.0, remote.y + 10.0);
    assert!(
        near(stale, middle.x, middle.y),
        "an older report moved it: {stale:?}"
    );
    let corner = report(2, remote.x, remote.y);
    eprintln!("...at its top-left corner: {corner:?}");
    assert!(near(corner, x, y), "{corner:?}");
    let entered = rx
        .try_iter()
        .filter(|a| {
            matches!(
                a,
                Action::Send {
                    msg: Control::Enter { .. },
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        entered, 0,
        "showing the Mac's pointer handed this PC's input to the Mac"
    );

    // While this PC drives the Mac, its cursor stays parked.
    unsafe { SetCursorPos(edge.right() as i32 - 3, edge.center().y as i32).unwrap() };
    for _ in 0..4 {
        mouse_move(25, 0);
    }
    std::thread::sleep(Duration::from_millis(100));
    let parked = cursor();
    // A corner, so moving there couldn't be mistaken for staying parked.
    let still = report(3, remote.x, remote.y);
    eprintln!("while driving the Mac: parked at {parked:?}, then {still:?}");
    assert!(near(still, parked.x, parked.y), "{still:?}");

    // The Mac's own trackpad takes over (parked), and moves the pointer onto its extra
    // display: the pointer is on this PC's screen, so this PC's cursor shows it there.
    capture.send(Command::Event(Event::PeerYield(PEER)));
    std::thread::sleep(Duration::from_millis(100));
    let onto = report(4, remote.center().x, remote.y + remote.height / 4.0);
    let state = cursor_state();
    eprintln!("parked, then the Mac's pointer onto its extra display: {onto:?}, {state}");
    assert!(near(onto, x + w / 2, y + h / 4), "{onto:?}");
    assert!(
        state.contains("showing true") && state.contains("image true"),
        "{state}"
    );
    // Then back onto the MacBook's own screen: this PC's cursor hides (parked), and this
    // PC's mouse carries on from where the trackpad left the pointer.
    let _ = rx.try_iter().count();
    let _ = report(5, 700.0, 300.0);
    mouse_move(3, 0);
    std::thread::sleep(Duration::from_millis(100));
    let actions: Vec<Action> = rx.try_iter().collect();
    let resumed_at = actions.iter().find_map(|a| match a {
        Action::Send {
            msg: Control::Enter { pos, .. },
            ..
        } => Some(*pos),
        _ => None,
    });
    eprintln!("...back on the MacBook's screen, then this PC's mouse: {resumed_at:?}");
    assert_eq!(
        resumed_at,
        Some(legato_proto::Point::new(700.0, 300.0)),
        "{actions:?}"
    );

    capture.send(Command::Event(Event::PeerLost(PEER)));
    std::thread::sleep(Duration::from_millis(100));
    capture.send(Command::SetPortal(None));
    drop(capture);
    drop(viewer);
}

/// A background reader must see system-wide changes. The live capture hook
/// must ignore our tagged SendInput even when accepting other injected keys.
#[test]
#[ignore = "toggles Caps Lock"]
fn caps_lock_is_read_and_set_system_wide() {
    use legato_windows::{caps_lock, set_caps_lock};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_capture, actions) = start_capture(no_push(), Layout::new(screens()));
    let before = caps_lock();
    // A long-lived reader, like the engine's checks.
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let reader = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let _ = tx.send(caps_lock());
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let wait_for = |want: bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if rx.recv_timeout(Duration::from_millis(100)) == Ok(want) {
                return true;
            }
        }
        false
    };
    std::thread::sleep(Duration::from_millis(200));
    set_caps_lock(!before);
    let changed = wait_for(!before);
    set_caps_lock(before);
    let restored = wait_for(before);
    stop.store(true, Ordering::SeqCst);
    let _ = reader.join();
    eprintln!("Caps Lock was {before}; the reader saw it change: {changed}, and back: {restored}");
    assert!(
        changed,
        "a background reader didn't see Caps Lock turn {}",
        !before
    );
    assert!(
        restored,
        "a background reader didn't see Caps Lock turn back"
    );
    assert_eq!(caps_lock(), before);
    assert!(
        !actions
            .try_iter()
            .any(|a| matches!(a, Action::CapsPress { .. }))
    );
}

/// After this PC's own mouse takes over from the Mac, the Mac hears where this PC's
/// pointer is: about 60 times a second however fast the mouse reports, and where it
/// stopped once it stops (sent by a timer, as no move comes after the last).
#[test]
#[ignore = "moves the cursor"]
fn this_pcs_pointer_is_reported_at_a_pace_ending_where_it_stopped() {
    let local = screens();
    let primary = local.displays.iter().find(|d| d.primary).unwrap().bounds;
    let (layout, _) = peer_to_the_right(&local, 1512.0, 982.0);
    let (capture, rx) = start_capture(ControllerConfig::default(), layout);
    capture.send(Command::Event(Event::YieldedTo(PEER)));
    unsafe { SetCursorPos(primary.center().x as i32, primary.center().y as i32).unwrap() };
    mouse_move(1, 0);
    std::thread::sleep(Duration::from_millis(100));
    let _ = rx.try_iter().count();

    // 50 moves at once, as a fast mouse sends them.
    let moves: Vec<INPUT> = (0..50)
        .map(|_| {
            mouse_input(MOUSEINPUT {
                dx: 2,
                dy: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                ..Default::default()
            })
        })
        .collect();
    send(&moves);
    std::thread::sleep(Duration::from_millis(200));
    let stopped = cursor();
    let reports: Vec<legato_proto::Point> = rx
        .try_iter()
        .filter_map(|a| match a {
            Action::Datagram {
                to: PEER,
                msg: legato_proto::Datagram::Pointer { pos, .. },
            } => Some(pos),
            _ => None,
        })
        .collect();
    drop(capture);
    eprintln!(
        "50 moves, {} reports, the last {:?}; stopped at {stopped:?}",
        reports.len(),
        reports.last()
    );
    assert!(
        !reports.is_empty() && reports.len() < 10,
        "{} reports for 50 moves",
        reports.len()
    );
    let last = reports.last().unwrap();
    assert!(
        (last.x - f64::from(stopped.x)).abs() <= 1.0
            && (last.y - f64::from(stopped.y)).abs() <= 1.0,
        "the last report {last:?} isn't where the pointer stopped, {stopped:?}"
    );
}
