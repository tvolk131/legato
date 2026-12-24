//! Shows a small, nearly invisible window for a moment and checks which window a click
//! there would go to. Doesn't click, move the cursor or take focus. Runs on AppKit's main
//! thread, and only with `--ignored`.
#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use legato_proto::Point;
    use legato_screen::mac::clicks::target_at;
    use objc2::{MainThreadMarker, MainThreadOnly, rc::autoreleasepool};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor,
        NSStatusWindowLevel, NSWindow, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
    use objc2_foundation::{NSDate, NSRunLoop};

    if !std::env::args().any(|a| a == "--ignored" || a == "--include-ignored") {
        eprintln!("skipped: shows a window (run with --ignored)");
        return;
    }
    autoreleasepool(|_| {
        let main = MainThreadMarker::new().unwrap();
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let settle =
            || NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.2));
        let screen = CGDisplayBounds(CGMainDisplayID()).size;
        // Away from the middle, so mixing up AppKit's and Quartz's y directions fails.
        let (x, top) = (screen.width / 2.0, screen.height / 4.0);
        let at = Point::new(x + 15.0, top + 15.0);
        let me = std::env::current_exe().unwrap();
        let me = me.file_name().unwrap().to_string_lossy().into_owned();
        for click_through in [true, false] {
            // SAFETY: a plain window, kept alive by its `Retained` and not released on close.
            let window = unsafe {
                let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(main),
                    CGRect::new(
                        CGPoint::new(x, screen.height - top - 30.0),
                        CGSize::new(30.0, 30.0),
                    ),
                    NSWindowStyleMask::Borderless,
                    NSBackingStoreType::Buffered,
                    false,
                );
                window.setReleasedWhenClosed(false);
                window
            };
            window.setOpaque(false);
            window.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(0.5, 0.3)));
            window.setLevel(NSStatusWindowLevel);
            window.setIgnoresMouseEvents(click_through);
            window.orderFrontRegardless();
            settle();
            let target = target_at(at, main);
            window.orderOut(None);
            settle();
            eprintln!("click through: {click_through}, target: {target:?}");
            // macOS shortens long process names.
            let mine = target.is_some_and(|t| {
                !t.app.is_empty() && me.starts_with(&t.app) && t.layer == NSStatusWindowLevel as i64
            });
            assert_eq!(mine, !click_through);
        }
    });
}
