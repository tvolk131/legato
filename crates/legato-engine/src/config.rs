//! `legato.toml`: where other machines sit, and behaviour tweaks.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use legato_core::{Align, KeyRemap, Side, keymap};
use legato_net::{EndpointId, Net};
use legato_proto::Os;
use serde::{Deserialize, Serialize};

mod legacy;

pub const FILE: &str = "legato.toml";
const VERSION: i64 = 2;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// One position per endpoint, including machines that are currently offline.
    #[serde(rename = "neighbor", skip_serializing_if = "BTreeMap::is_empty")]
    pub neighbors: BTreeMap<EndpointId, Position>,
    pub switching: Switching,
    pub keys: Keys,
    pub scrolling: Scrolling,
    pub control: Control,
    pub clipboard: Clipboard,
    pub extend: Extend,
}

/// Where a Mac's extra display is shown on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Placement {
    /// Full screen on one of this machine's displays (see [`Extend::display`]).
    FullScreen,
    /// In a window that can be moved and resized.
    Window,
}

/// How big the extra display is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Resolution {
    /// The size of the screen or window it's shown in, following resizes.
    #[default]
    Match,
    /// Always [`Extend::width`]×[`Extend::height`].
    Fixed,
}

/// The size the extra display is sent at, relative to its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Quality {
    /// Full resolution while the screen is still or changing a little (reading,
    /// typing), [`Extend::while_moving`] while much of it moves (dragging, scrolling):
    /// sharp to read and quick to move.
    #[default]
    Adaptive,
    /// Full resolution.
    Sharpest,
    /// At most 2560×1440: about half the work of 4K, a little softer.
    Balanced,
    /// At most 1920×1080.
    Fastest,
}

impl Quality {
    /// The largest stream size, if limited.
    pub fn cap(self) -> Option<(u32, u32)> {
        match self {
            Quality::Adaptive | Quality::Sharpest => None,
            Quality::Balanced => Some((2560, 1440)),
            Quality::Fastest => Some((1920, 1080)),
        }
    }

    /// The size the display is sent at.
    pub fn stream_size(self, display: (u32, u32)) -> (u32, u32) {
        self.cap()
            .map_or(display, |cap| legato_core::extend::fit_within(display, cap))
    }
}

/// Adaptive quality's size while much of the screen moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MovingSize {
    /// At most 1920×1080: the quickest.
    #[default]
    #[serde(rename = "1080p")]
    Hd,
    /// At most 2560×1440: sharper while moving, a little slower.
    #[serde(rename = "1440p")]
    Qhd,
}

impl MovingSize {
    pub fn cap(self) -> (u32, u32) {
        match self {
            MovingSize::Hd => (1920, 1080),
            MovingSize::Qhd => (2560, 1440),
        }
    }
}

/// Virtual monitor mode: the extra display a Mac shows on this machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Extend {
    /// Where it's shown. Unset until chosen: the app asks the first time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
    /// For full screen: which display, 1-based, left to right as `legato doctor` lists them.
    pub display: usize,
    pub resolution: Resolution,
    /// How sharp the picture is sent, against how fast.
    pub quality: Quality,
    /// With adaptive quality, the size sent while much of the screen moves.
    pub while_moving: MovingSize,
    /// The fixed size in pixels.
    pub width: u32,
    pub height: u32,
    /// Run in Retina mode when it's at least 2560×1440, so it looks like half its pixel
    /// size (3840×2160 looks like 1920×1080, sharp on a 4K monitor).
    pub hidpi: bool,
    /// The display's refresh rate. The stream sends up to that many frames a second, as
    /// many as the Mac can encode at the size it sends (see
    /// [`legato_core::extend::frames_sent`]).
    pub fps: u32,
    /// Video quality, in megabits per second.
    pub bitrate_mbps: u32,
    /// Show frame rate, bitrate and delays over the picture.
    pub stats: bool,
}

impl Default for Extend {
    fn default() -> Self {
        Self {
            placement: None,
            display: 1,
            resolution: Resolution::Match,
            quality: Quality::Adaptive,
            while_moving: MovingSize::Hd,
            width: 3840,
            height: 2160,
            hidpi: true,
            fps: 60,
            bitrate_mbps: 40,
            stats: true,
        }
    }
}

impl Extend {
    /// What to ask the Mac for to show about `width`×`height` pixels, preserving the
    /// chosen display refresh rate. The host separately limits the stream's frame rate
    /// to what it can encode at the requested stream size.
    pub fn request_for(&self, width: u32, height: u32) -> legato_proto::ExtendRequest {
        use legato_core::extend::{fit_within, prefers_hidpi, usable_size};
        let (width, height) = usable_size(width, height);
        let stream = self.quality.stream_size((width, height));
        let moving = match self.quality {
            Quality::Adaptive => {
                Some(fit_within(stream, self.while_moving.cap())).filter(|&moving| moving != stream)
            }
            _ => None,
        };
        let (moving_width, moving_height) = moving.unwrap_or((0, 0));
        legato_proto::ExtendRequest {
            width,
            height,
            hidpi: self.hidpi && prefers_hidpi(width, height),
            stream_width: stream.0,
            stream_height: stream.1,
            moving_width,
            moving_height,
            // The display runs at the chosen rate; the Mac sends what it can encode.
            fps: self
                .fps
                .clamp(1, *legato_core::extend::FRAME_RATES.last().unwrap_or(&60)),
            bitrate: self.bitrate_mbps.clamp(2, 200) * 1_000_000,
        }
    }

    /// The size to show at, given the size of the screen or window it's shown in.
    pub fn size_for(&self, shown: (u32, u32)) -> (u32, u32) {
        match self.resolution {
            Resolution::Match => shown,
            Resolution::Fixed => (self.width, self.height),
        }
    }
}

/// Which machines may drive the others. Shared between paired machines: the most recent
/// change wins everywhere.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Control {
    /// Unset: whichever machine's keyboard and mouse you use takes over. Set: only the
    /// machine with this full id controls the others.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller: Option<EndpointId>,
    /// When this was last changed, in seconds since the Unix epoch.
    pub updated_at: u64,
}

impl Control {
    /// Whether the machine with this id may drive others.
    pub fn allows(&self, id: EndpointId) -> bool {
        self.controller.is_none_or(|controller| controller == id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Clipboard {
    /// Share copied text and images with paired machines.
    pub enabled: bool,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// A CLI anchor follows its display. The arrangement editor saves an exact position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Position {
    Anchored {
        /// Local display number, counted from 1 as listed by `legato doctor`.
        display: usize,
        side: Side,
        #[serde(default)]
        align: Align,
        /// Shift along the shared edge in desk units.
        #[serde(default)]
        nudge: f64,
    },
    Absolute {
        /// Top-left of the peer's bounding box, in this machine's desk units.
        top_left: [f64; 2],
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Switching {
    /// How far to keep pushing past an edge before the cursor crosses, in desk units.
    pub push_distance: f64,
}

impl Default for Switching {
    fn default() -> Self {
        Self {
            push_distance: 30.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Remap {
    /// Swap Alt and the Windows key when a Windows keyboard drives a Mac (so the key next
    /// to the space bar acts as Command), and Command and Control when a Mac keyboard
    /// drives Windows (so Cmd+C copies).
    #[default]
    Auto,
    None,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Keys {
    pub remap: Remap,
    /// This keyboard's own key mappings, applied on top of [`Keys::remap`].
    #[serde(rename = "mapping", skip_serializing_if = "Vec::is_empty")]
    pub mappings: Vec<KeyMapping>,
}

impl Keys {
    /// How this machine's keyboard is remapped while it drives a `peer` machine: the
    /// [`Keys::remap`] preset, then this keyboard's own mappings for that kind of machine.
    pub fn remap_for(&self, this: Os, peer: Os) -> KeyRemap {
        let mut remap = match (self.remap, this, peer) {
            (Remap::Auto, Os::Windows, Os::MacOs) => KeyRemap::windows_keyboard_on_mac(),
            (Remap::Auto, Os::MacOs, Os::Windows) => KeyRemap::mac_keyboard_on_windows(),
            _ => KeyRemap::identity(),
        };
        for mapping in &self.mappings {
            if mapping.target.os() == peer {
                remap.set(mapping.from.0, mapping.to.0);
            }
        }
        remap
    }
}

/// One key of this keyboard acting as another while it drives a kind of machine, like
///
/// ```toml
/// [[keys.mapping]]
/// target = "mac"
/// from = "ControlRight"
/// to = "Fn"
/// ```
///
/// Mapping a key to itself undoes what [`Keys::remap`] does to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyMapping {
    pub target: Target,
    pub from: Key,
    pub to: Key,
}

/// The kind of machine a key mapping applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Target {
    Mac,
    Windows,
}

impl Target {
    pub fn os(self) -> Os {
        match self {
            Target::Mac => Os::MacOs,
            Target::Windows => Os::Windows,
        }
    }
}

/// A key, written as its web `KeyboardEvent.code` name (`ControlRight`, `KeyA`, `Fn`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key(pub u16);

impl Serialize for Key {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match keymap::name(self.0) {
            Some(name) => s.serialize_str(&name),
            None => Err(serde::ser::Error::custom(format!(
                "no name for key {:#06x}",
                self.0
            ))),
        }
    }
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        keymap::from_name(&name).map(Key).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown key `{name}`; use a web KeyboardEvent.code name like `ControlRight` or `Fn`"
            ))
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scrolling {
    /// Reverse the direction of mouse wheels driving this machine.
    pub invert_wheel: bool,
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// Read under the engine's state-directory lock, before any pairing changes.
pub fn load(net: &Net) -> Result<Config> {
    load_from(net.store().dir(), net.id(), &net.store().peer_ids())
}

pub(crate) fn load_from(
    dir: &Path,
    local: EndpointId,
    paired: &HashSet<EndpointId>,
) -> Result<Config> {
    let path = path(dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let reading = || format!("reading {}", path.display());
    let mut document: toml::Table = toml::from_str(&text).with_context(reading)?;
    match document.remove("version") {
        Some(toml::Value::Integer(VERSION)) => document.try_into().with_context(reading),
        Some(version) => bail!(
            "unsupported settings version {version} in {}",
            path.display()
        ),
        None => {
            let config = legacy::migrate(document, local, paired).with_context(reading)?;
            // Preserve the original (including comments) for a downgrade. Both
            // writes are atomic under the same state-directory lock.
            let backup = dir.join("legato.toml.v1.bak");
            if !backup.try_exists()? {
                save_atomic(&backup, text.as_bytes())?;
            }
            save(dir, &config)?;
            Ok(config)
        }
    }
}

pub(crate) fn save(dir: &Path, config: &Config) -> Result<()> {
    let path = path(dir);
    let text = format!(
        "# Legato settings. See `legato layout --help`.\nversion = {VERSION}\n\n{}",
        toml::to_string_pretty(config)?
    );
    save_atomic(&path, text.as_bytes())
}

pub(crate) fn save_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing settings directory")?;
    // Write beside the destination so renaming is an atomic replacement.
    // Windows needs a normal file: fs::rename doesn't clear FILE_ATTRIBUTE_TEMPORARY.
    #[cfg(windows)]
    let mut temporary = tempfile::Builder::new().make_in(dir, |p| std::fs::File::create_new(p))?;
    #[cfg(not(windows))]
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    let temporary = temporary.into_temp_path();
    // Unlike tempfile::persist's MoveFileExW, std's Windows rename can replace an
    // open destination with FileRenameInfoEx. TempPath cleans up if renaming fails.
    std::fs::rename(&temporary, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_id as id;

    #[test]
    fn round_trips_both_positions_and_defaults_when_empty() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config, Config::default());
        let mut config = Config::default();
        config.neighbors.insert(
            id(1),
            Position::Absolute {
                top_left: [416.0, 1440.0],
            },
        );
        config.neighbors.insert(
            id(2),
            Position::Anchored {
                side: Side::Right,
                display: 1,
                align: Align::Start,
                nudge: -12.5,
            },
        );
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn control_mode_allows_everyone_or_just_the_controller() {
        let mut control = Control::default();
        assert!(control.allows(id(1)) && control.allows(id(2)));
        control.controller = Some(id(1));
        assert!(control.allows(id(1)));
        assert!(!control.allows(id(2)));
    }

    #[test]
    fn key_mappings_name_keys_like_the_web() {
        let config: Config = toml::from_str(
            r#"
            [[keys.mapping]]
            target = "mac"
            from = "ControlRight"
            to = "Fn"
            "#,
        )
        .unwrap();
        let mapping = KeyMapping {
            target: Target::Mac,
            from: Key(keymap::usage::RIGHT_CTRL),
            to: Key(keymap::usage::FN),
        };
        assert_eq!(config.keys.mappings, [mapping]);
        assert_eq!(config.keys.remap, Remap::Auto);
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(text.contains("[[keys.mapping]]"), "{text}");
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn mappings_apply_on_top_of_the_preset_for_their_target() {
        use keymap::usage;
        let mapping = |target, from, to| KeyMapping {
            target,
            from: Key(from),
            to: Key(to),
        };
        let keys = Keys {
            remap: Remap::Auto,
            mappings: vec![
                mapping(Target::Mac, usage::RIGHT_CTRL, usage::FN),
                // Undoes the preset's Right Alt → Right Command.
                mapping(Target::Mac, usage::RIGHT_ALT, usage::RIGHT_ALT),
                mapping(Target::Windows, usage::CAPS_LOCK, usage::LEFT_CTRL),
            ],
        };
        let on_mac = keys.remap_for(Os::Windows, Os::MacOs);
        assert_eq!(on_mac.apply(usage::RIGHT_CTRL), usage::FN);
        assert_eq!(on_mac.apply(usage::RIGHT_ALT), usage::RIGHT_ALT);
        assert_eq!(on_mac.apply(usage::LEFT_ALT), usage::LEFT_GUI);
        assert_eq!(on_mac.apply(usage::CAPS_LOCK), usage::CAPS_LOCK);
        let on_windows = keys.remap_for(Os::Windows, Os::Windows);
        assert_eq!(on_windows.apply(usage::RIGHT_CTRL), usage::RIGHT_CTRL);
        assert_eq!(on_windows.apply(usage::CAPS_LOCK), usage::LEFT_CTRL);
    }

    #[test]
    fn unknown_key_names_are_errors() {
        let error = toml::from_str::<Config>(
            "[[keys.mapping]]\ntarget = \"mac\"\nfrom = \"RightCtrl\"\nto = \"Fn\"",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("unknown key `RightCtrl`"),
            "{error}"
        );
    }

    #[test]
    fn typos_are_errors() {
        assert!(toml::from_str::<Config>("[switching]\npush_distanse = 3").is_err());
    }

    #[test]
    fn the_display_runs_at_the_chosen_rate_and_the_stream_at_what_the_mac_can_encode() {
        use legato_core::extend::frames_sent;
        let extend = Extend {
            fps: 144,
            quality: Quality::Sharpest,
            ..Extend::default()
        };
        for (case, requested, size, hidpi, sent) in [
            ("4K", (3840, 2160), (3840, 2160), true, 60),
            ("odd size", (1921, 1081), (1920, 1080), false, 144),
        ] {
            let r = extend.request_for(requested.0, requested.1);
            assert_eq!(
                (r.width, r.height, r.fps, r.hidpi),
                (size.0, size.1, 144, hidpi),
                "{case}"
            );
            assert_eq!(frames_sent(&r), sent, "{case}");
            assert_eq!(r.bitrate, 40_000_000, "{case}");
            assert_eq!((r.stream_width, r.stream_height), size, "{case}");
        }
    }

    #[test]
    fn a_4k_display_can_be_sent_smaller_and_faster() {
        let extend = Extend {
            fps: 144,
            quality: Quality::Balanced,
            ..Extend::default()
        };
        let r = extend.request_for(3840, 2160);
        assert_eq!(
            (r.width, r.height, r.hidpi),
            (3840, 2160, true),
            "still a 4K display"
        );
        assert_eq!((r.stream_width, r.stream_height), (2560, 1440));
        assert_eq!(legato_core::extend::frames_sent(&r), 120);
        assert_eq!((r.moving_width, r.moving_height), (0, 0), "one size only");
    }

    #[test]
    fn adaptive_quality_sends_full_size_when_still_and_smaller_while_moving() {
        use MovingSize::{Hd, Qhd};
        let mut extend = Extend {
            fps: 144,
            ..Extend::default()
        };
        assert_eq!(extend.quality, Quality::Adaptive, "the default");
        // No second track when it is already small enough; otherwise keep its shape.
        for (case, moving, size, expected, sent) in [
            ("4K/HD", Hd, (3840, 2160), (1920, 1080), 144),
            ("QHD", Qhd, (2560, 1440), (0, 0), 120),
            ("ultrawide", Qhd, (3440, 1440), (2560, 1072), 144),
            ("5K/QHD", Qhd, (5120, 2880), (2560, 1440), 120),
        ] {
            extend.while_moving = moving;
            let r = extend.request_for(size.0, size.1);
            assert_eq!((r.stream_width, r.stream_height), size, "{case}");
            assert_eq!((r.moving_width, r.moving_height), expected, "{case}");
            assert_eq!(legato_core::extend::frames_sent(&r), sent, "{case}");
        }
    }

    #[test]
    fn the_size_follows_the_window_or_stays_fixed() {
        let mut extend = Extend::default();
        assert_eq!(extend.size_for((3440, 1440)), (3440, 1440));
        extend.resolution = Resolution::Fixed;
        (extend.width, extend.height) = (2560, 1440);
        assert_eq!(extend.size_for((3440, 1440)), (2560, 1440));
    }

    #[test]
    fn extra_display_settings_old_and_new_parse() {
        // As written by 0.3.0-alpha.1 to .4.
        let old: Config = toml::from_str(
            "[extend]\nwidth = 3840\nheight = 2160\nhidpi = true\nfps = 60\nbitrate_mbps = 40\n",
        )
        .unwrap();
        assert_eq!(old.extend.placement, None);
        assert_eq!(old.extend.resolution, Resolution::Match);
        let new: Config = toml::from_str(
            "[extend]\nplacement = \"full-screen\"\ndisplay = 2\nresolution = \"fixed\"\nfps = 120\n\
             quality = \"adaptive\"\nwhile_moving = \"1440p\"\n",
        )
        .unwrap();
        assert_eq!(new.extend.while_moving, MovingSize::Qhd);
        assert_eq!(new.extend.placement, Some(Placement::FullScreen));
        assert_eq!(
            (new.extend.display, new.extend.resolution),
            (2, Resolution::Fixed)
        );
        let text = toml::to_string(&new).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), new);
    }
}
