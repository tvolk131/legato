//! Capturing the Mac's own keyboard and mouse with an active event tap, so it can drive
//! other machines.
//!
//! The tap runs the [`Controller`] synchronously for every event and drops the ones it
//! swallows. While the cursor is on another machine, the Mac's cursor is hidden and
//! warped to a park point. Real trackpads can still move it despite dropped events;
//! motion uses per-event deltas, with a correction for the first event after a warp.

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Instant;

use legato_core::controller::{Action, CaptureCommand, Controller, Event, Shown, Verdict};
use legato_core::keymap::{self, usage};
use legato_core::{LocalInput, Origin};
use legato_proto::{Button, Point, Scroll};
use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource,
    CFRunLoopSourceContext, CFRunLoopTimer, CFRunLoopTimerContext, CGPoint, kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayHideCursor, CGDisplayShowCursor, CGEvent, CGEventField, CGEventFlags,
    CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy,
    CGEventType, CGMainDisplayID, CGWarpMouseCursorPosition,
};

use crate::INJECTED_TAG;
use crate::locks::CAPS_EVENTS;

/// Distant fire date used to park the on-demand report timer when idle.
const DISTANT_FUTURE: f64 = 1.0e10;

/// A running capture tap. Stops (and shows the cursor again) when dropped.
pub struct Capture {
    commands: mpsc::Sender<CaptureCommand>,
    wake: SendWake,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct SendWake {
    run_loop: CFRetained<CFRunLoop>,
    source: CFRetained<CFRunLoopSource>,
}
// SAFETY: CFRunLoopSourceSignal and CFRunLoopWakeUp are thread-safe.
unsafe impl Send for SendWake {}
unsafe impl Sync for SendWake {}

impl Capture {
    /// Starts capturing on its own thread. `sink` receives every controller action (the
    /// cursor side of `Capture` and `Release` is also handled here); it must not block.
    /// `local_input` hears about the user's own input while it isn't being captured.
    pub fn start(
        controller: Controller,
        sink: impl FnMut(Action) + Send + 'static,
        local_input: impl FnMut(LocalInput, Origin) + Send + 'static,
    ) -> Result<Self, &'static str> {
        let (commands, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let sink: Box<dyn FnMut(Action) + Send> = Box::new(sink);
        let local_input: Box<dyn FnMut(LocalInput, Origin) + Send> = Box::new(local_input);
        let thread = std::thread::Builder::new()
            .name("legato-capture".into())
            .spawn(move || {
                CAPS_EVENTS.expect(crate::caps_lock());
                // Built on the tap thread: it holds CF objects that must stay there.
                let state = TapState {
                    controller,
                    sink,
                    local_input,
                    commands: command_rx,
                    out: Vec::new(),
                    applying: Vec::new(),
                    port: None,
                    report_timer: None,
                    report_timer_armed: false,
                    pin: None,
                    warped_to: None,
                    hidden: false,
                    flags: 0,
                };
                run(state, ready_tx)
            })
            .map_err(|_| "could not start the capture thread")?;
        match ready_rx.recv() {
            Ok(Ok(wake)) => Ok(Self {
                commands,
                wake,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("the capture thread exited"),
        }
    }

    pub fn send(&self, command: CaptureCommand) {
        if self.commands.send(command).is_ok() {
            self.wake.source.signal();
            self.wake.run_loop.wake_up();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.send(CaptureCommand::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct TapState {
    controller: Controller,
    sink: Box<dyn FnMut(Action) + Send>,
    local_input: Box<dyn FnMut(LocalInput, Origin) + Send>,
    commands: mpsc::Receiver<CaptureCommand>,
    out: Vec<Action>,
    applying: Vec<Action>,
    port: Option<CFRetained<CFMachPort>>,
    report_timer: Option<CFRetained<CFRunLoopTimer>>,
    report_timer_armed: bool,
    /// Where the cursor is held while captured.
    pin: Option<CGPoint>,
    /// Where the cursor was last warped to, until the next motion event: that event's
    /// delta fields can't be trusted (see [`TapState::motion`]).
    warped_to: Option<CGPoint>,
    hidden: bool,
    /// Last seen modifier flags, to tell presses from releases.
    flags: u64,
}

impl TapState {
    fn handle(&mut self, event: Event) -> Verdict {
        let verdict = self.controller.handle(Instant::now(), event, &mut self.out);
        self.apply();
        self.sync_report_timer();
        verdict
    }

    fn apply(&mut self) {
        let mut actions = std::mem::take(&mut self.applying);
        std::mem::swap(&mut actions, &mut self.out);
        for action in actions.drain(..) {
            match &action {
                Action::Capture => {
                    let b = CGDisplayBounds(CGMainDisplayID());
                    let pin = CGPoint::new(
                        b.origin.x + b.size.width / 2.0,
                        b.origin.y + b.size.height / 2.0,
                    );
                    self.pin = Some(pin);
                    warp(pin);
                    self.warped_to = Some(pin);
                    self.set_hidden(true);
                }
                Action::Release { warp } => {
                    self.pin = None;
                    let to = CGPoint::new(warp.x, warp.y);
                    self::warp(to);
                    self.warped_to = Some(to);
                    self.set_hidden(false);
                }
                // The peer's pointer came across and put the cursor where it is.
                Action::Unpark => {
                    self.pin = None;
                    self.warped_to = None;
                    self.set_hidden(false);
                }
                _ => {}
            }
            (self.sink)(action);
        }
        self.applying = actions;
    }

    /// Arms the 20 ms timer only while a paced pointer report is pending, so an idle
    /// capture thread has zero periodic wakeups.
    fn sync_report_timer(&mut self) {
        let Some(timer) = &self.report_timer else {
            return;
        };
        let waiting = self.controller.report_waiting();
        if waiting && !self.report_timer_armed {
            timer.set_next_fire_date(CFAbsoluteTimeGetCurrent() + 0.02);
            self.report_timer_armed = true;
        } else if !waiting && self.report_timer_armed {
            timer.set_next_fire_date(CFAbsoluteTimeGetCurrent() + DISTANT_FUTURE);
            self.report_timer_armed = false;
        }
    }

    fn set_hidden(&mut self, hidden: bool) {
        if hidden == self.hidden {
            return;
        }
        self.hidden = hidden;
        if hidden {
            allow_hiding_cursor_in_background();
            let _ = CGDisplayHideCursor(CGMainDisplayID());
        } else {
            let _ = CGDisplayShowCursor(CGMainDisplayID());
        }
    }

    /// Returns false to stop.
    fn drain_commands(&mut self) -> bool {
        while let Ok(command) = self.commands.try_recv() {
            match command {
                CaptureCommand::Event(event) => {
                    self.handle(event);
                }
                CaptureCommand::SetLayout(layout) => {
                    self.controller.set_layout(layout, &mut self.out);
                    self.apply();
                }
                CaptureCommand::SetRemap(peer, remap) => self.controller.set_remap(peer, remap),
                CaptureCommand::SetConfig(config) => self.controller.set_config(config),
                // Portals are shown on Windows only.
                CaptureCommand::SetPortal(_) => {}
                CaptureCommand::SetShown(shown) => self.controller.set_shown(shown),
                CaptureCommand::SetShownPicture(picture) => {
                    self.controller.set_shown_picture(picture);
                }
                CaptureCommand::Stop => return false,
            }
        }
        self.sync_report_timer();
        true
    }

    fn on_event(&mut self, ty: CGEventType, ev: &CGEvent) -> Verdict {
        let int = |field| CGEvent::integer_value_field(Some(ev), field);
        let captured = self.pin.is_some();
        match ty {
            t if t == CGEventType::MouseMoved
                || t == CGEventType::LeftMouseDragged
                || t == CGEventType::RightMouseDragged
                || t == CGEventType::OtherMouseDragged =>
            {
                let (dx, dy) = self.motion(ev);
                if self.pin.is_some() {
                    // Forward per-event motion: dropping the event does not guarantee
                    // the hidden cursor stays at the park point.
                    self.handle(Event::CapturedMotion {
                        delta: Point::new(dx, dy),
                    })
                } else {
                    self.local(LocalInput::Motion { dx, dy }, ty, ev);
                    let loc = CGEvent::location(Some(ev));
                    self.follow_shown();
                    self.handle(Event::LocalMotion {
                        pos: Point::new(loc.x, loc.y),
                        attempted: Point::new(dx, dy),
                    })
                }
            }
            t if t == CGEventType::LeftMouseDown || t == CGEventType::LeftMouseUp => self.button(
                captured,
                Button::Left,
                t == CGEventType::LeftMouseDown,
                t,
                ev,
            ),
            t if t == CGEventType::RightMouseDown || t == CGEventType::RightMouseUp => self.button(
                captured,
                Button::Right,
                t == CGEventType::RightMouseDown,
                t,
                ev,
            ),
            t if t == CGEventType::OtherMouseDown || t == CGEventType::OtherMouseUp => {
                let button = match int(CGEventField::MouseEventButtonNumber) {
                    3 => Button::Back,
                    4 => Button::Forward,
                    _ => Button::Middle,
                };
                self.button(captured, button, t == CGEventType::OtherMouseDown, t, ev)
            }
            t if t == CGEventType::KeyDown || t == CGEventType::KeyUp => {
                let Some(hid) =
                    keymap::hid_from_mac_keycode(int(CGEventField::KeyboardEventKeycode) as u16)
                else {
                    return Verdict::Pass;
                };
                // Physical Caps Lock reports the accepted toggle in FlagsChanged.
                if hid == usage::CAPS_LOCK {
                    return Verdict::Pass;
                }
                if !captured {
                    self.local(LocalInput::Other, ty, ev);
                }
                self.handle(Event::Key {
                    usage: hid,
                    down: t == CGEventType::KeyDown,
                })
            }
            t if t == CGEventType::FlagsChanged => self.flags_changed(captured, ev),
            t if t == CGEventType::ScrollWheel => {
                if !captured {
                    self.local(LocalInput::Other, ty, ev);
                }
                let continuous = int(CGEventField::ScrollWheelEventIsContinuous) != 0;
                let scroll = if continuous {
                    Scroll::Pixels {
                        x: int(CGEventField::ScrollWheelEventPointDeltaAxis2) as f64,
                        y: int(CGEventField::ScrollWheelEventPointDeltaAxis1) as f64,
                    }
                } else {
                    Scroll::Wheel {
                        x: -(int(CGEventField::ScrollWheelEventDeltaAxis2) as f64) * 120.0,
                        y: int(CGEventField::ScrollWheelEventDeltaAxis1) as f64 * 120.0,
                    }
                };
                self.handle(Event::Scroll(scroll))
            }
            _ => Verdict::Pass,
        }
    }

    /// How far a motion event moved the pointer.
    ///
    /// macOS's delta fields are wrong for the first event after a warp: they include the
    /// warp's jump (rdar://11757097). Warping to the pin when taking over another machine
    /// then read as a big push back towards this one, and warping back as a big push
    /// towards the other machine, so the pointer bounced between them on every other event.
    /// So the first event after a warp is measured from where the warp put the cursor.
    /// Every other one uses the delta fields: the hidden cursor isn't really held at the
    /// pin (a trackpad moves it though its events are dropped), so its location can't
    /// stand in for them.
    fn motion(&mut self, ev: &CGEvent) -> (f64, f64) {
        if let Some(from) = self.warped_to.take() {
            let loc = CGEvent::location(Some(ev));
            return (loc.x - from.x, loc.y - from.y);
        }
        let int = |field| CGEvent::integer_value_field(Some(ev), field);
        (
            int(CGEventField::MouseEventDeltaX) as f64,
            int(CGEventField::MouseEventDeltaY) as f64,
        )
    }

    /// Keeps the bounds of the display a peer shows current: it moves when it's arranged
    /// to match where it's shown.
    fn follow_shown(&mut self) {
        let Some(shown) = self.controller.shown().copied() else {
            return;
        };
        let b = CGDisplayBounds(shown.id);
        let display = legato_proto::Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height);
        if display != shown.display && display.width > 0.0 {
            self.controller.set_shown(Some(Shown { display, ..shown }));
        }
    }

    /// Tells `local_input` about the user's own input, with where the OS says it came
    /// from.
    ///
    /// Keys another program posts (dictation, voice control, text expanders) aren't the
    /// user's hands, so they don't take control from a peer. Motion and clicks still do,
    /// whoever posts them: they move the shared pointer, and the peer has to hear where.
    /// So does scrolling, which scroll-smoothing tools post again as their own.
    fn local(&mut self, input: LocalInput, ty: CGEventType, ev: &CGEvent) {
        let int = |field| CGEvent::integer_value_field(Some(ev), field);
        let origin = Origin {
            event: Some(event_name(ty)),
            pid: Some(int(CGEventField::EventSourceUnixProcessID)),
            source_state: Some(int(CGEventField::EventSourceStateID)),
        };
        // Events from real devices have no source process.
        if is_key(ty) && origin.pid.is_some_and(|pid| pid != 0) {
            tracing::debug!("a program posted a key, which doesn't take control: {origin:?}");
            return;
        }
        (self.local_input)(input, origin);
    }

    fn button(
        &mut self,
        captured: bool,
        button: Button,
        down: bool,
        ty: CGEventType,
        ev: &CGEvent,
    ) -> Verdict {
        if !captured {
            self.local(LocalInput::Other, ty, ev);
        }
        self.handle(Event::Button { button, down })
    }

    /// Modifier keys arrive as flag changes; work out which key went down or up.
    fn flags_changed(&mut self, captured: bool, ev: &CGEvent) -> Verdict {
        let keycode =
            CGEvent::integer_value_field(Some(ev), CGEventField::KeyboardEventKeycode) as u16;
        let flags = CGEvent::flags(Some(ev)).0;
        let previous = std::mem::replace(&mut self.flags, flags);
        if keycode == CAPS_LOCK_KEYCODE
            && (CGEvent::integer_value_field(Some(ev), CGEventField::EventSourceUnixProcessID) != 0
                || !CAPS_EVENTS.changed(flags & CGEventFlags::MaskAlphaShift.0 != 0))
        {
            return Verdict::Pass;
        }
        if !captured {
            self.local(LocalInput::Other, CGEventType::FlagsChanged, ev);
        }
        if keycode == CAPS_LOCK_KEYCODE {
            // Caps Lock reports each press as a toggle: forward a full press.
            self.handle(Event::Key {
                usage: usage::CAPS_LOCK,
                down: true,
            });
            return self.handle(Event::Key {
                usage: usage::CAPS_LOCK,
                down: false,
            });
        }
        let Some((hid, bit)) = modifier(keycode) else {
            return Verdict::Pass;
        };
        let down = flags & bit != 0;
        if down == (previous & bit != 0) {
            return Verdict::Pass;
        }
        self.handle(Event::Key { usage: hid, down })
    }
}

const CAPS_LOCK_KEYCODE: u16 = 57;

fn is_key(ty: CGEventType) -> bool {
    ty == CGEventType::KeyDown || ty == CGEventType::KeyUp || ty == CGEventType::FlagsChanged
}

/// What a tapped event is, for the log.
fn event_name(ty: CGEventType) -> &'static str {
    match ty {
        t if t == CGEventType::MouseMoved => "mouse moved",
        t if t == CGEventType::LeftMouseDragged => "left drag",
        t if t == CGEventType::RightMouseDragged => "right drag",
        t if t == CGEventType::OtherMouseDragged => "other drag",
        t if t == CGEventType::LeftMouseDown => "left button down",
        t if t == CGEventType::LeftMouseUp => "left button up",
        t if t == CGEventType::RightMouseDown => "right button down",
        t if t == CGEventType::RightMouseUp => "right button up",
        t if t == CGEventType::OtherMouseDown => "other button down",
        t if t == CGEventType::OtherMouseUp => "other button up",
        t if t == CGEventType::KeyDown => "key down",
        t if t == CGEventType::KeyUp => "key up",
        t if t == CGEventType::FlagsChanged => "modifier key",
        t if t == CGEventType::ScrollWheel => "scroll",
        _ => "other event",
    }
}

/// Moves the cursor without the default quarter-second freeze of the user's own input
/// that normally follows a warp.
fn warp(to: CGPoint) {
    use objc2_core_graphics::{CGEventSource, CGEventSourceStateID};
    if let Some(source) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) {
        CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
    }
    let _ = CGWarpMouseCursorPosition(to);
}

/// HID usage and device-specific flag bit (IOKit's NX_DEVICE*KEYMASK) for a modifier key.
/// fn has no device-specific bit: its own flag (`MaskSecondaryFn`) says it's held.
pub(crate) fn modifier(keycode: u16) -> Option<(u16, u64)> {
    Some(match keycode {
        59 => (usage::LEFT_CTRL, 0x0001),
        56 => (usage::LEFT_SHIFT, 0x0002),
        60 => (usage::RIGHT_SHIFT, 0x0004),
        55 => (usage::LEFT_GUI, 0x0008),
        54 => (usage::RIGHT_GUI, 0x0010),
        58 => (usage::LEFT_ALT, 0x0020),
        61 => (usage::RIGHT_ALT, 0x0040),
        62 => (usage::RIGHT_CTRL, 0x2000),
        63 => (usage::FN, 0x0080_0000),
        _ => return None,
    })
}

/// Lets a background app hide the cursor (a private window-server connection property
/// also used by Barrier and lan-mouse). Looked up at runtime so a missing symbol only
/// means the cursor stays visible.
fn allow_hiding_cursor_in_background() {
    type DefaultConnection = unsafe extern "C" fn() -> i32;
    type SetProperty = unsafe extern "C" fn(i32, i32, *const c_void, *const c_void) -> i32;
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
        static kCFBooleanTrue: *const c_void;
    }
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    let lookup = |name: &CStr| {
        // SAFETY: dlsym with a valid C string; RTLD_DEFAULT searches loaded images.
        unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) }
    };
    let connection = lookup(c"_CGSDefaultConnection");
    let set = lookup(c"CGSSetConnectionProperty");
    if connection.is_null() || set.is_null() {
        tracing::debug!("can't hide the cursor in the background on this macOS");
        return;
    }
    let key = objc2_core_foundation::CFString::from_static_str("SetsCursorInBackground");
    // SAFETY: the symbols have these signatures; the key and value are valid CF objects.
    unsafe {
        let connection: DefaultConnection = std::mem::transmute(connection);
        let set: SetProperty = std::mem::transmute(set);
        let cid = connection();
        set(
            cid,
            cid,
            CFRetained::as_ptr(&key).as_ptr().cast(),
            kCFBooleanTrue,
        );
    }
}

fn mask(types: &[CGEventType]) -> CGEventMask {
    types.iter().fold(0, |m, t| m | (1u64 << t.0))
}

fn run(state: TapState, ready: mpsc::Sender<Result<SendWake, &'static str>>) {
    let state = Box::into_raw(Box::new(state));
    let events = mask(&[
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
        CGEventType::ScrollWheel,
    ]);
    // SAFETY: `state` outlives the tap: it's freed after the run loop exits.
    let port = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::HIDEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            events,
            Some(tap_callback),
            state.cast(),
        )
    };
    let Some(port) = port else {
        // SAFETY: never shared.
        drop(unsafe { Box::from_raw(state) });
        let _ = ready.send(Err(
            "could not capture input: grant Accessibility access in System Settings",
        ));
        return;
    };
    // SAFETY: only this thread touches `state` (the callbacks run here too).
    unsafe { (*state).port = Some(port.clone()) };
    let (Some(source), Some(run_loop)) = (
        CFMachPort::new_run_loop_source(None, Some(&port), 0),
        CFRunLoop::current(),
    ) else {
        drop(unsafe { Box::from_raw(state) });
        let _ = ready.send(Err("could not attach the event tap"));
        return;
    };
    // Commands wake the run loop immediately via a version-0 source instead of polling
    // on a periodic timer.
    let mut source_context = CFRunLoopSourceContext {
        version: 0,
        info: state.cast(),
        retain: None,
        release: None,
        copyDescription: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(command_callback),
    };
    // SAFETY: the context is copied by CFRunLoopSourceCreate; `state` outlives the source.
    let Some(command_source) = (unsafe { CFRunLoopSource::new(None, 0, &mut source_context) })
    else {
        drop(unsafe { Box::from_raw(state) });
        let _ = ready.send(Err("could not create the command wakeup source"));
        return;
    };
    // Parked in the distant future until `Controller::report_waiting()` needs a tick.
    let mut timer_context = CFRunLoopTimerContext {
        version: 0,
        info: state.cast(),
        retain: None,
        release: None,
        copyDescription: None,
    };
    // SAFETY: the context is copied by CFRunLoopTimerCreate; `state` outlives the timer.
    let timer = unsafe {
        CFRunLoopTimer::new(
            None,
            CFAbsoluteTimeGetCurrent() + DISTANT_FUTURE,
            DISTANT_FUTURE,
            0,
            0,
            Some(timer_callback),
            &mut timer_context,
        )
    };
    // SAFETY: `state` is owned by this thread until `CFRunLoop::run` returns.
    unsafe { (*state).report_timer = timer.clone() };
    // SAFETY: the mode constant is a valid static CFString.
    let modes = unsafe { kCFRunLoopCommonModes };
    run_loop.add_source(Some(&source), modes);
    run_loop.add_source(Some(&command_source), modes);
    if let Some(timer) = &timer {
        run_loop.add_timer(Some(timer), modes);
    }
    CGEvent::tap_enable(&port, true);
    let _ = ready.send(Ok(SendWake {
        run_loop,
        source: command_source.clone(),
    }));

    CFRunLoop::run();

    CGEvent::tap_enable(&port, false);
    command_source.invalidate();
    if let Some(timer) = timer {
        timer.invalidate();
    }
    // SAFETY: the run loop has exited, so no callback can run any more.
    let mut state = unsafe { Box::from_raw(state) };
    state.set_hidden(false);
}

unsafe extern "C-unwind" fn command_callback(info: *mut c_void) {
    // SAFETY: `info` is the TapState, used only on this thread.
    let state = unsafe { &mut *info.cast::<TapState>() };
    if !state.drain_commands() {
        state.set_hidden(false);
        if let Some(rl) = CFRunLoop::current() {
            rl.stop();
        }
        return;
    }
    state.sync_report_timer();
}

unsafe extern "C-unwind" fn timer_callback(_timer: *mut CFRunLoopTimer, info: *mut c_void) {
    // SAFETY: `info` is the TapState, used only on this thread.
    let state = unsafe { &mut *info.cast::<TapState>() };
    state.report_timer_armed = false;
    // A pointer report held back to keep pace, now due (see `Controller::tick`).
    if state.controller.report_waiting() {
        state.controller.tick(Instant::now(), &mut state.out);
        state.apply();
    }
    state.sync_report_timer();
}

unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    ty: CGEventType,
    event: NonNull<CGEvent>,
    info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: `info` is the TapState, used only on this thread.
    let state = unsafe { &mut *info.cast::<TapState>() };
    // SAFETY: Quartz passes a valid event for the duration of the callback.
    let ev = unsafe { event.as_ref() };
    if ty == CGEventType::TapDisabledByTimeout || ty == CGEventType::TapDisabledByUserInput {
        if let Some(port) = &state.port {
            CGEvent::tap_enable(port, true);
        }
        return event.as_ptr();
    }
    if CGEvent::integer_value_field(Some(ev), CGEventField::EventSourceUserData) == INJECTED_TAG {
        return event.as_ptr();
    }
    if !state.drain_commands() {
        if let Some(rl) = CFRunLoop::current() {
            rl.stop();
        }
        return event.as_ptr();
    }
    match state.on_event(ty, ev) {
        Verdict::Pass => event.as_ptr(),
        Verdict::Swallow => std::ptr::null_mut(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use legato_core::Layout;
    use legato_core::controller::ControllerConfig;
    use legato_proto::{Display, Rect, Screens};
    use objc2_core_graphics::{CGMouseButton, CGScrollEventUnit};

    use super::*;

    const A_KEYCODE: u16 = 0;
    const LEFT_SHIFT_KEYCODE: u16 = 56;
    const PROGRAM: i64 = 4321;

    /// What the tap reports as local input for an event that `pid` posted (0 for a real
    /// device), and whether the event still reaches the Mac's apps. Nothing is posted.
    fn reported(ty: CGEventType, ev: &CGEvent, pid: i64) -> (Vec<LocalInput>, Verdict) {
        CGEvent::set_type(Some(ev), ty);
        CGEvent::set_integer_value_field(Some(ev), CGEventField::EventSourceUnixProcessID, pid);
        assert_eq!(
            CGEvent::integer_value_field(Some(ev), CGEventField::EventSourceUnixProcessID),
            pid
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (_commands, command_rx) = mpsc::channel();
        let screens = Screens {
            displays: vec![Display {
                id: 1,
                bounds: Rect::new(0.0, 0.0, 1512.0, 982.0),
                pixel_scale: 2.0,
                ui_scale: 1.0,
                primary: true,
                name: "Built-in".into(),
            }],
            native_per_desk: 1.0,
        };
        let mut state = TapState {
            controller: Controller::new(ControllerConfig::default(), Layout::new(screens)),
            sink: Box::new(|_| {}),
            local_input: Box::new({
                let seen = seen.clone();
                move |input, _| seen.lock().unwrap().push(input)
            }),
            commands: command_rx,
            out: Vec::new(),
            applying: Vec::new(),
            port: None,
            report_timer: None,
            report_timer_armed: false,
            pin: None,
            warped_to: None,
            hidden: false,
            flags: 0,
        };
        let verdict = state.on_event(ty, ev);
        let seen = seen.lock().unwrap().clone();
        (seen, verdict)
    }

    #[test]
    fn only_keys_from_a_real_keyboard_count_as_local_input() {
        for (ty, keycode) in [
            (CGEventType::KeyDown, A_KEYCODE),
            (CGEventType::KeyUp, A_KEYCODE),
            (CGEventType::FlagsChanged, LEFT_SHIFT_KEYCODE),
        ] {
            let name = event_name(ty);
            let ev = CGEvent::new_keyboard_event(None, keycode, true).unwrap();
            let (seen, verdict) = reported(ty, &ev, 0);
            assert_eq!(seen, [LocalInput::Other], "{name} from the keyboard");
            assert_eq!(verdict, Verdict::Pass);

            let (seen, verdict) = reported(ty, &ev, PROGRAM);
            assert!(seen.is_empty(), "{name} from a program: {seen:?}");
            assert_eq!(verdict, Verdict::Pass, "{name} still reaches the Mac");
        }
    }

    #[test]
    fn only_an_accepted_physical_caps_transition_reaches_the_controller() {
        let ev = CGEvent::new_keyboard_event(None, CAPS_LOCK_KEYCODE, true).unwrap();
        CGEvent::set_flags(Some(&ev), CGEventFlags::MaskAlphaShift);
        CAPS_EVENTS.expect(false);
        let seen = |pid| reported(CGEventType::FlagsChanged, &ev, pid).0;
        assert!(seen(PROGRAM).is_empty());
        assert_eq!(seen(0), [LocalInput::Other]);
        assert!(seen(0).is_empty(), "duplicate flags");
        CAPS_EVENTS.expect(false);
        CGEvent::set_flags(Some(&ev), CGEventFlags::empty());
        assert!(seen(0).is_empty(), "our HID write");
        CGEvent::set_flags(Some(&ev), CGEventFlags::MaskAlphaShift);
        assert_eq!(seen(0), [LocalInput::Other], "immediate reversal");
    }

    #[test]
    fn a_programs_pointer_input_and_scrolling_still_count_as_local_input() {
        let at = CGPoint::new(10.0, 10.0);
        for ty in [
            CGEventType::MouseMoved,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
        ] {
            let ev = CGEvent::new_mouse_event(None, ty, at, CGMouseButton::Left).unwrap();
            let (seen, _) = reported(ty, &ev, PROGRAM);
            assert_eq!(seen.len(), 1, "{}", event_name(ty));
        }
        let ev = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Line, 1, 1, 0, 0);
        let (seen, _) = reported(CGEventType::ScrollWheel, &ev.unwrap(), PROGRAM);
        assert_eq!(seen, [LocalInput::Other]);
    }
}
