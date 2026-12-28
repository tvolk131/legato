//! The per-OS pieces the sharing loop needs, behind one small interface.

use anyhow::{Context, Result};
use legato_core::controller::{Action, CaptureCommand, Controller};
use legato_core::{Inject, LocalInput, Origin};

#[cfg(target_os = "macos")]
mod imp {
    pub use legato_macos::{Capture as RawCapture, Injector as RawInjector};

    pub fn start(
        controller: super::Controller,
        sink: impl FnMut(super::Action) + Send + 'static,
        local: impl FnMut(super::LocalInput, super::Origin) + Send + 'static,
    ) -> anyhow::Result<RawCapture> {
        RawCapture::start(controller, sink, local).map_err(anyhow::Error::msg)
    }

    pub fn injector() -> Option<RawInjector> {
        RawInjector::new()
    }

    pub fn check_permissions() -> anyhow::Result<()> {
        let permissions = legato_macos::Permissions::check();
        if permissions.all_granted() {
            return Ok(());
        }
        legato_macos::request_missing(&permissions);
        let missing = permissions.missing().join(" and ");
        anyhow::bail!(
            "Legato needs {missing} access. Allow it in System Settings → Privacy & Security \
             → {missing}, then start sharing again. If Legato is already listed there and \
             switched on, it's for an earlier version: remove it with − and add Legato again \
             with +."
        );
    }

    pub use legato_macos::{app_name, clipboard_change_count, frontmost_app, receiver_config};

    pub fn cursor_state() -> Option<String> {
        None
    }

    pub fn window_area(_window: u64) -> Option<legato_proto::Rect> {
        None
    }

    pub use legato_screen::mac::clicks::describe_click;

    pub use legato_macos::caps_lock;

    pub fn set_caps_lock(on: bool) {
        if caps_lock() != on
            && let Err(e) = legato_macos::set_caps_lock(on)
        {
            tracing::warn!("{e}");
        }
    }
}

#[cfg(windows)]
mod imp {
    pub use legato_windows::{Capture as RawCapture, Injector as RawInjector};

    pub fn start(
        controller: super::Controller,
        sink: impl FnMut(super::Action) + Send + 'static,
        local: impl FnMut(super::LocalInput, super::Origin) + Send + 'static,
    ) -> anyhow::Result<RawCapture> {
        Ok(RawCapture::start(
            controller,
            legato_windows::CaptureOptions::default(),
            sink,
            local,
        )?)
    }

    pub fn injector() -> Option<RawInjector> {
        Some(RawInjector::new())
    }

    pub fn check_permissions() -> anyhow::Result<()> {
        Ok(())
    }

    pub use legato_windows::{
        clipboard_change_count, foreground_app as frontmost_app, receiver_config,
    };

    pub fn app_name(_pid: i64) -> Option<String> {
        None
    }

    pub fn cursor_state() -> Option<String> {
        Some(legato_windows::cursor_state())
    }

    pub fn describe_click(_pos: legato_proto::Point, _reply: impl FnOnce(String) + Send + 'static) {
    }

    pub use legato_windows::client_area as window_area;

    pub use legato_windows::{caps_lock, set_caps_lock};
}

pub use imp::{check_permissions, clipboard_change_count, receiver_config};

/// How the cursor looks to the OS, for the log (Windows only).
pub use imp::cursor_state;

/// What a click about to be posted lands on, for the log (only on a Mac, while it shows an
/// extra display).
pub use imp::describe_click;

/// Whether this machine's Caps Lock is on.
pub use imp::caps_lock;

/// Turns this machine's Caps Lock on or off, keyboard lights and all.
pub use imp::set_caps_lock;

/// Where a window's contents are on the screen (native coordinates), where the OS says
/// so exactly (Windows only).
pub use imp::window_area;

/// The app (or window) in front, which gets typing, for the log.
pub use imp::frontmost_app;

/// The name of the app with this process ID, for the log (macOS only).
pub use imp::app_name;

/// Captures this machine's keyboard and mouse. Stops when dropped.
pub struct Capture(imp::RawCapture);

impl Capture {
    pub fn start(
        controller: Controller,
        sink: impl FnMut(Action) + Send + 'static,
        local_input: impl FnMut(LocalInput, Origin) + Send + 'static,
    ) -> Result<Self> {
        imp::start(controller, sink, local_input)
            .map(Self)
            .context("capturing the keyboard and mouse")
    }

    pub fn send(&self, command: CaptureCommand) {
        self.0.send(command);
    }
}

/// Injects input from a peer.
pub struct Injector(imp::RawInjector);

impl Injector {
    pub fn new() -> Option<Self> {
        imp::injector().map(Self)
    }

    pub fn apply(&mut self, action: &Inject, pending_caps: Option<bool>) {
        #[cfg(target_os = "macos")]
        self.0.apply_with_caps(action, pending_caps);
        #[cfg(windows)]
        {
            let _ = pending_caps;
            self.0.apply(action);
        }
    }

    pub fn set_invert_wheel(&mut self, invert: bool) {
        self.0.invert_wheel = invert;
    }
}
