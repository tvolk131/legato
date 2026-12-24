//! Which window a peer's click lands on, for the log.
//!
//! While another app shares the extra display, its border, toolbar or drawing layer can
//! sit over everything and take clicks meant for the window below. Legato only knows
//! where it posted the click, so ask macOS what is there.

use std::sync::atomic::{AtomicBool, Ordering};

use legato_proto::{Point, Rect};
use objc2::MainThreadMarker;
use objc2_app_kit::NSWindow;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint};
use objc2_core_graphics::{
    CGDisplayBounds, CGMainDisplayID, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowLayer, kCGWindowOwnerName,
};

use super::display::legato_displays;

/// The window that takes clicks at some point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The app the window belongs to.
    pub app: String,
    /// 0 for ordinary windows; panels, menus and overlays are higher.
    pub layer: i64,
}

/// Set while a lookup waits for the main thread, so a busy one can't collect a backlog.
static WAITING: AtomicBool = AtomicBool::new(false);

/// While this Mac shows an extra display, describes what a click at `pos` (global
/// coordinates) lands on, such as `the extra display at (10, 20), on Slack (window layer
/// 25)`. Call it just before posting the click, which may change the windows there.
/// `reply` runs on the main thread, or isn't called when there's no extra display.
pub fn describe_click(pos: Point, reply: impl FnOnce(String) + Send + 'static) {
    let displays = legato_displays();
    if displays.is_empty() {
        return;
    }
    let extra = displays.into_iter().any(|id| {
        let b = CGDisplayBounds(id);
        Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height).contains(pos)
    });
    if WAITING.swap(true, Ordering::AcqRel) {
        reply(describe(extra, pos, None));
        return;
    }
    dispatch2::DispatchQueue::main().exec_async(move || {
        let target = objc2::rc::autoreleasepool(|_| {
            target_at(pos, MainThreadMarker::new().expect("main queue"))
        });
        WAITING.store(false, Ordering::Release);
        reply(describe(extra, pos, target.as_ref()));
    });
}

fn describe(extra: bool, pos: Point, target: Option<&Target>) -> String {
    let display = if extra {
        "the extra display"
    } else {
        "another of this Mac's displays"
    };
    let on = match target {
        Some(Target { app, layer }) => format!("{app} (window layer {layer})"),
        None => "an unknown window".into(),
    };
    format!("{display} at ({:.0}, {:.0}), on {on}", pos.x, pos.y)
}

/// The window a click at `pos` (global coordinates) would go to. AppKit's hit test skips
/// windows that let clicks through, which the window list can't tell apart.
pub fn target_at(pos: Point, main: MainThreadMarker) -> Option<Target> {
    // AppKit measures up from the bottom of the main display.
    let height = CGDisplayBounds(CGMainDisplayID()).size.height;
    let number = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(
        CGPoint::new(pos.x, height - pos.y),
        0,
        main,
    );
    let number = u32::try_from(number).ok().filter(|n| *n > 0)?;
    let windows = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, number)?;
    if windows.count() == 0 {
        return None;
    }
    // SAFETY: the array holds a dictionary with string keys per window, and `windows`
    // keeps the one retained here alive.
    let window: CFRetained<CFDictionary<CFString, CFType>> = unsafe {
        CFRetained::retain(std::ptr::NonNull::new(
            windows.value_at_index(0).cast_mut().cast(),
        )?)
    };
    // SAFETY: the keys are valid static strings.
    let (name, layer) = unsafe { (kCGWindowOwnerName, kCGWindowLayer) };
    Some(Target {
        app: window.get(name)?.downcast_ref::<CFString>()?.to_string(),
        layer: window.get(layer)?.downcast_ref::<CFNumber>()?.as_i64()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_name_the_display_and_the_window() {
        let slack = Target {
            app: "Slack".into(),
            layer: 25,
        };
        assert_eq!(
            describe(true, Point::new(10.4, -20.0), Some(&slack)),
            "the extra display at (10, -20), on Slack (window layer 25)"
        );
        assert_eq!(
            describe(false, Point::new(0.0, 0.0), None),
            "another of this Mac's displays at (0, 0), on an unknown window"
        );
    }
}
