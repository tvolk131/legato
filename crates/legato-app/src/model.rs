//! Everything the views show, as plain data (so views can be tested without an engine).

use legato_engine::Config;
use legato_engine::config::{Key, KeyMapping, MovingSize, Placement, Quality, Resolution, Target};
pub use legato_engine::desktop::{Device, Paired, Pairing, Stage as PairingStage};
use legato_engine::diagnostics::Dashboard;
use legato_net::EndpointId;
use legato_proto::{Os, Screens};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Devices,
    Arrangement,
    Audio,
    Settings,
    Diagnostics,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Report {
    #[default]
    Idle,
    Saving,
    Saved(std::path::PathBuf),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub page: Page,
    /// The navigation rail shows its destinations' labels beside their icons.
    pub rail_expanded: bool,
    pub this: Device,
    pub version: String,
    pub state_dir: String,
    pub desktop: legato_engine::desktop::State,
    pub audio: crate::audio::Panel,
    pub diagnostics: Dashboard,
    pub report: Report,
    /// The dialog stays mounted while closing, so its content is kept here.
    pub pairing: Option<Pairing>,
    pub pairing_open: bool,
    /// The "Add a device" dialog, listing unpaired devices nearby, is open.
    pub add_device_open: bool,
    /// Keep the selected identity while the confirmation dialog animates closed.
    pub unpair: Option<Device>,
    pub unpair_open: bool,
    pub config: Config,
    /// A slider drag that has not been committed yet.
    pub push_distance: Option<f64>,
    pub local: Screens,
    /// Transfer failures stay visible on every page until individually dismissed.
    pub transfer_failures: Vec<String>,
    pub notice: Option<(u64, String)>,
    pub autostart: Option<bool>,
    /// The Mac whose extra display is shown here (virtual monitor mode).
    pub viewing: Option<EndpointId>,
    /// The "Show as display" choices being made. Kept while the dialog closes.
    pub display_options: Option<DisplayOptions>,
    pub display_options_open: bool,
    /// The key mapping being added. Kept while the dialog closes.
    pub key_mapping: Option<KeyMappingDraft>,
    pub key_mapping_open: bool,
}

/// A key mapping being added: this keyboard's key, and what it acts as on a kind of
/// machine.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyMappingDraft {
    pub target: Target,
    pub from: Option<u16>,
    pub to: Option<u16>,
    /// Waiting for a key press, to make it `from`.
    pub listening: bool,
}

impl KeyMappingDraft {
    /// A new mapping for the other kind of machine than this one.
    pub fn new(this: Option<Os>) -> Self {
        Self {
            target: match this {
                Some(Os::MacOs) => Target::Windows,
                _ => Target::Mac,
            },
            from: None,
            to: None,
            listening: true,
        }
    }

    /// The mapping, once both keys are chosen and it isn't waiting for a new key.
    pub fn mapping(&self) -> Option<KeyMapping> {
        if self.listening {
            return None;
        }
        Some(KeyMapping {
            target: self.target,
            from: Key(self.from?),
            to: Key(self.to?),
        })
    }
}

/// Where and how to show a Mac's extra display.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayOptions {
    pub peer: EndpointId,
    pub placement: Placement,
    /// For full screen: which of this machine's displays, 1-based, left to right.
    pub display: usize,
    pub resolution: Resolution,
    pub quality: Quality,
    /// With adaptive quality, the size while the screen moves.
    pub while_moving: MovingSize,
    pub fixed: (u32, u32),
    pub fps: u32,
}

impl DisplayOptions {
    pub fn from_config(peer: EndpointId, extend: &legato_engine::config::Extend) -> Self {
        Self {
            peer,
            placement: extend.placement.unwrap_or(Placement::FullScreen),
            display: extend.display.max(1),
            resolution: extend.resolution,
            quality: extend.quality,
            while_moving: extend.while_moving,
            fixed: (extend.width, extend.height),
            fps: extend.fps,
        }
    }

    pub fn save_to(&self, extend: &mut legato_engine::config::Extend) {
        extend.placement = Some(self.placement);
        extend.display = self.display;
        extend.resolution = self.resolution;
        extend.quality = self.quality;
        extend.while_moving = self.while_moving;
        (extend.width, extend.height) = self.fixed;
        extend.fps = self.fps;
    }
}

impl Model {
    pub fn connected(&self) -> impl Iterator<Item = &Paired> {
        self.desktop.paired.iter().filter(|p| p.connected())
    }

    /// Whether this machine can show `peer`'s extra display: only Windows shows a Mac's.
    pub fn can_view(&self, peer: &Paired) -> bool {
        self.this.os == Some(Os::Windows) && peer.device.os == Some(Os::MacOs) && peer.connected()
    }

    /// This machine's displays, left to right as `legato doctor` numbers them.
    pub fn displays(&self) -> Vec<legato_proto::Display> {
        let mut displays = self.local.displays.clone();
        displays.sort_by(|a, b| a.bounds.x.total_cmp(&b.bounds.x));
        displays
    }
}

pub fn os_name(os: Option<Os>) -> &'static str {
    match os {
        Some(Os::MacOs) => "macOS",
        Some(Os::Windows) => "Windows",
        None => "unknown system",
    }
}
