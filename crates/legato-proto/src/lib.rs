//! Legato wire protocol.
//!
//! A session between two paired machines is a single iroh connection with:
//! - one bidirectional **control stream** carrying a [`Greeting`], feature ranges
//!   and length-prefixed [`Control`] messages (reliable, ordered),
//! - unreliable **datagrams** carrying [`Datagram`]s (pointer motion, where only the
//!   newest position matters) and optional [audio] packets,
//! - unidirectional streams for clipboard contents and each video track, and
//! - one bidirectional stream per file or directory, acknowledged after saving.
//!
//! Input positions use the receiving machine's native global coordinates (points on
//! macOS, physical pixels on Windows). Pointer reports use the sender's native space;
//! layout and display messages document their coordinate spaces individually.

use serde::{Deserialize, Serialize};

pub mod audio;
mod control;
pub mod features;

/// Bumped on incompatible wire changes.
pub const PROTOCOL_VERSION: u16 = 18;

/// Includes disconnected origins retained for the lifetime of a shared lock.
/// Even at 29 bytes per entry this fits comfortably in one control frame.
pub const MAX_CAPS_ORIGINS: usize = 1024;

/// ALPN for the input-sharing session. Only paired peers may use it.
pub const SESSION_ALPN: &[u8] = b"legato/1";

/// ALPN for pairing. Open to any peer on the network, gated by a user-confirmed code.
pub const PAIR_ALPN: &[u8] = b"legato/pair/1";

/// Largest control frame we accept, to bound memory use on hostile input.
pub const MAX_FRAME_LEN: usize = 64 * 1024;

/// Operating system of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Os {
    MacOs,
    Windows,
}

/// A 2D point in some coordinate space. Which space is documented at each use.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// An axis-aligned rectangle. `x`/`y` is the top-left corner; y grows downwards.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn left(&self) -> f64 {
        self.x
    }

    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn top(&self) -> f64 {
        self.y
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// Half-open containment: the right and bottom edges are outside.
    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.left() && p.x < self.right() && p.y >= self.top() && p.y < self.bottom()
    }
}

/// One physical display as the owning machine sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Display {
    /// Stable-ish identifier from the OS, for matching across reconnects.
    pub id: u32,
    /// Bounds in the machine's native global coordinates.
    pub bounds: Rect,
    /// Pixels per native unit (2.0 on Retina Macs, 1.0 on Windows where native units are pixels).
    pub pixel_scale: f64,
    /// UI scale of this display relative to 96 DPI on Windows (1.5 = 150%); 1.0 on macOS.
    pub ui_scale: f64,
    pub primary: bool,
    pub name: String,
}

/// A machine's display configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Screens {
    pub displays: Vec<Display>,
    /// Native units per desk unit. Desk units are the shared layout space in which all
    /// machines are arranged; they approximate the OS's logical (scaled) units so that
    /// pointer speed feels consistent across machines. On macOS this is 1.0 (native units
    /// are already points); on Windows it is the primary display's UI scale.
    pub native_per_desk: f64,
}

/// Preserve the original Control::Hello variant index and layout so older peers
/// can still report a version mismatch before either side reads any extensions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Greeting {
    Hello(Hello),
}

/// First message each side sends on the control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u16,
    pub app_version: String,
    pub name: String,
    pub os: Os,
    pub screens: Screens,
}

/// Mouse buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Native viewer cursors. Unknown/custom Mac images and unavailable cursor readings
/// become `Arrow`; cursor pixels never travel over the network.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CursorShape {
    #[default]
    Arrow,
    Text,
    Pointer,
    Grab,
    Grabbing,
    Crosshair,
    NotAllowed,
    Copy,
    Alias,
    ContextMenu,
    ResizeHorizontal,
    ResizeVertical,
    ResizeDiagonalUp,
    ResizeDiagonalDown,
    ResizeColumn,
    ResizeRow,
    ZoomIn,
    ZoomOut,
}

/// Scroll amounts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Scroll {
    /// Wheel movement in units where 120 is one notch (Windows convention; high-resolution
    /// wheels send fractions of a notch). Positive `y` scrolls up/away, positive `x` right.
    Wheel { x: f64, y: f64 },
    /// Continuous (trackpad) scrolling in native units of the sender.
    Pixels { x: f64, y: f64 },
}

/// Reliable, ordered messages after negotiation. Variant order has no wire
/// meaning. The codec in `control` assigns IDs within each feature.
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    /// Session-local audio signaling, consumed before input dispatch.
    Audio(audio::Signal),
    /// The sender abandoned this file batch; preserve completed files, discard partials.
    FileCancel { batch: u64 },
    /// The sender's displays changed.
    Screens(Screens),
    /// Controller → controlled: the shared cursor enters your screen at `pos`.
    Enter {
        /// Fresh on every entry, including resuming after a yield.
        visit: u32,
        /// Also supersedes earlier reports of the sender's own pointer.
        seq: u32,
        pos: Point,
    },
    /// Controller → controlled: the cursor left. Release every key and button you pressed.
    Leave,
    /// A key, identified by its USB HID usage on the keyboard page (0x07).
    Key { usage: u16, down: bool },
    /// Both button edges establish a reliable motion boundary. The position
    /// includes any preceding motion, even if the datagram was lost.
    Button {
        visit: u32,
        seq: u32,
        button: Button,
        down: bool,
        pos: Point,
    },
    /// Scroll at the intended target even if the last movement was lost.
    Scroll {
        visit: u32,
        seq: u32,
        pos: Point,
        scroll: Scroll,
    },
    /// Controlled → controller: physical input happened on this machine; give it its
    /// cursor back.
    Yield,
    /// Where the sender has placed the receiver on the shared desk: the receiver's desk
    /// origin in the sender's desk units, or `None` if not placed. The receiver mirrors it
    /// (placing the sender at the negated offset) unless it has its own arrangement.
    Placement { offset: Option<Point> },
    /// The sender's control-mode setting, shared so every machine agrees. The newer one
    /// (by `updated_at`, seconds since the Unix epoch) wins. Equal timestamps
    /// use the same total order on all peers: Some beats None, then larger ID wins.
    ControlMode(ControlMode),
    /// Virtual monitor mode, viewer → Mac: add a display of this many pixels and stream it
    /// to me.
    ExtendRequest {
        request: ExtendRequest,
        /// Nonzero and strictly increasing per connection, chosen by the viewer.
        generation: u64,
    },
    /// Mac → viewer: the display exists at `bounds` (the Mac's native coordinates);
    /// frames follow on a video stream.
    Extended { generation: u64, bounds: Rect },
    /// Mac → viewer: the cursor on this display changed, independently of video or
    /// pointer motion. Reliable delivery also handles a stationary pointer.
    CursorShape { generation: u64, shape: CursorShape },
    /// Either side: stop showing the extra display. `reason` is shown if it isn't empty.
    ExtendStop { generation: u64, reason: String },
    /// Viewer → Mac: send a keyframe on this video track (the viewer started, or lost
    /// its place).
    Keyframe { generation: u64, track: u8 },
    /// Viewer → Mac: change the extra display's size or frame rate (the viewer's window
    /// was resized, or went full screen).
    ExtendResize {
        generation: u64,
        request: ExtendRequest,
    },
    /// Viewer → Mac: move the extra display in the Mac's arrangement, to this top-left
    /// corner in the Mac's native coordinates, so it matches where it's shown. `picture`
    /// is where it's shown: its rect in the viewer's native coordinates, so the pointer
    /// can cross the display's edges onto the viewer's screens beside it.
    ExtendArrange {
        generation: u64,
        origin: Point,
        picture: Rect,
    },
    /// Shared Caps Lock baseline and cumulative presses per sharing run. The first
    /// counter identifies the sender on this connection. Other counters can be relayed.
    CapsSnapshot {
        epoch: u128,
        initial_state: bool,
        counters: Vec<(u128, u64)>,
    },
    /// Advance only the sender's counter, on the same ordered stream as typing.
    CapsProgress { epoch: u128, presses: u64 },
}

/// The extra display a viewer asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtendRequest {
    pub width: u32,
    pub height: u32,
    /// Retina: the display looks like half its pixel size.
    pub hidpi: bool,
    /// The size to capture and send it at, if smaller than the display: faster to encode,
    /// decode and draw, a little softer. `0` for the display's own size.
    pub stream_width: u32,
    pub stream_height: u32,
    /// Adaptive quality: a smaller size to send while much of the screen is moving
    /// (dragging, scrolling), on its own video track. `0` for none.
    pub moving_width: u32,
    pub moving_height: u32,
    /// The display's refresh rate. The Mac sends up to that many frames a second, as
    /// many as it can encode at the size it sends.
    pub fps: u32,
    /// Bits per second.
    pub bitrate: u32,
}

/// Which machines may drive the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlMode {
    /// `None`: whichever machine's keyboard and mouse is being used. `Some(id)`: only the
    /// machine with this endpoint id (as text).
    pub controller: Option<String>,
    pub updated_at: u64,
}

/// Tags for bulk transfers on their own unidirectional streams.
/// Tag 2 is retired; files now use acknowledged bidirectional streams.
pub mod blob {
    /// Little-endian u64 copy generation, little-endian u64 byte count,
    /// then a [`super::ClipboardContent`]. Clipboard files share this counter
    /// through [`super::FileHeader::batch`].
    pub const CLIPBOARD: u8 = 1;
    /// A [`super::video_track`] byte, little-endian u64 viewer generation,
    /// then each H.264 frame as a
    /// [`super::VideoFrameHeader`] and its bytes.
    pub const VIDEO: u8 = 3;
}

/// The video tracks of an extra display. Each is its own stream and H.264 sequence; the
/// viewer shows whichever picture is newest.
pub mod video_track {
    /// The display at its stream size.
    pub const SHARP: u8 = 0;
    /// Adaptive quality: a smaller picture while much of the screen is moving.
    pub const MOVING: u8 = 1;
}

/// Precedes each frame on a video stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameHeader {
    pub len: u32,
    pub keyframe: bool,
    /// How long the sender spent on the frame, in microseconds: from the picture appearing
    /// on its display to the frame being sent (capture, encoding, queueing).
    pub sender_us: u32,
    /// Pictures superseded while waiting for the encoder, skipped under network
    /// backpressure, or dropped by the encoder since the previous frame.
    pub skipped: u16,
    /// When the picture appeared, in microseconds from the start of the stream: the same
    /// clock on every track, so the newest picture can be told.
    pub pts_us: u64,
}

impl VideoFrameHeader {
    pub const SIZE: usize = 19;
    /// Larger frames are refused.
    pub const MAX_LEN: u32 = 32 * 1024 * 1024;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[..4].copy_from_slice(&self.len.to_le_bytes());
        out[4] = u8::from(self.keyframe);
        out[5..9].copy_from_slice(&self.sender_us.to_le_bytes());
        out[9..11].copy_from_slice(&self.skipped.to_le_bytes());
        out[11..].copy_from_slice(&self.pts_us.to_le_bytes());
        out
    }

    pub fn decode(bytes: [u8; Self::SIZE]) -> Option<Self> {
        let len = u32::from_le_bytes(bytes[..4].try_into().ok()?);
        (len <= Self::MAX_LEN && bytes[4] <= 1).then_some(Self {
            len,
            keyframe: bytes[4] == 1,
            sender_us: u32::from_le_bytes(bytes[5..9].try_into().ok()?),
            skipped: u16::from_le_bytes(bytes[9..11].try_into().ok()?),
            pts_us: u64::from_le_bytes(bytes[11..].try_into().ok()?),
        })
    }
}

/// Largest blob accepted in memory (clipboard contents).
pub const MAX_BLOB_LEN: u64 = 64 * 1024 * 1024;

/// Clipboard contents shared between machines.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardContent {
    Text(String),
    /// A PNG image.
    Image {
        png: Vec<u8>,
    },
}

/// Describes a file or directory sent on its own bidirectional stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHeader {
    /// Groups files sent together (one drop or paste). For clipboard files,
    /// this is the nonzero, strictly increasing copy number shared with blobs.
    pub batch: u64,
    /// Path relative to the batch root, with `/` separators (folders keep their shape).
    pub name: String,
    /// File length, including zero for an empty file. `None` creates a directory;
    /// directory streams carry no payload and are acknowledged after creation.
    pub size: Option<u64>,
    /// Entries in the batch, and this one's position, for progress.
    pub count: u32,
    pub index: u32,
    /// What to do once the batch has arrived.
    pub purpose: FilePurpose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilePurpose {
    /// Save to Downloads and tell the user.
    Send,
    /// Put the files on the clipboard (someone copied them).
    Clipboard,
    /// Dropped here after dragging across the edge: save to Downloads and reveal.
    Drop,
}

/// Input v2 datagrams. Keep the Postcard tags 0 and 1 stable. 0xA1 is reserved.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Datagram {
    /// Absolute cursor position in this visit, following the reliable Enter,
    /// Button or Scroll with sequence `after`. Newer `seq` wins within it.
    Motion {
        visit: u32,
        after: u32,
        seq: u32,
        pos: Point,
    },
    /// The sender's own pointer, in its native coordinates, for shared-pointer
    /// parking/resume and handover. Also used by a Mac to place the Windows viewer's
    /// native cursor on its extra display without waiting for video. Newer `seq` wins.
    Pointer { seq: u32, pos: Point },
}

/// Messages on the pairing stream (ALPN [`PAIR_ALPN`]).
///
/// Both sides send `Hello`, then show the user a short code derived from the TLS session
/// (see [`pairing_code`]) and send the user's `Decision`. The peers are paired only if
/// both accept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Pair {
    Hello {
        protocol: u16,
        app_version: String,
        name: String,
        os: Os,
    },
    Decision {
        accept: bool,
    },
}

/// Label for deriving the pairing code with TLS keying-material export (RFC 5705).
pub const PAIRING_CODE_LABEL: &[u8] = b"legato pairing code v1";

/// Turns 4 bytes of exported keying material into a 6-digit code.
pub fn pairing_code(keying_material: [u8; 4]) -> u32 {
    u32::from_le_bytes(keying_material) % 1_000_000
}

/// Formats a pairing code for display, e.g. `042 917`.
pub fn format_pairing_code(code: u32) -> String {
    format!("{:03} {:03}", code / 1000, code % 1000)
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("frame of {0} bytes exceeds the {MAX_FRAME_LEN}-byte limit")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Malformed(#[from] postcard::Error),
    #[error("invalid feature negotiation: {0}")]
    Negotiation(&'static str),
    #[error("no compatible {0} version")]
    RequiredFeature(&'static str),
    #[error("invalid control frame: {0}")]
    Control(&'static str),
}

/// Encodes a stream frame: a little-endian `u32` length followed by the postcard payload.
pub fn encode_frame<T: Serialize>(msg: &T) -> Vec<u8> {
    let payload = postcard::to_stdvec(msg).expect("serializing to a Vec cannot fail");
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// Validates a frame length read from a stream.
pub fn check_frame_len(len: u32) -> Result<usize, DecodeError> {
    let len = len as usize;
    if len > MAX_FRAME_LEN {
        Err(DecodeError::TooLarge(len))
    } else {
        Ok(len)
    }
}

/// Decodes a frame payload (without its length prefix).
pub fn decode_frame<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, DecodeError> {
    Ok(postcard::from_bytes(payload)?)
}

/// Encodes a datagram into a stack buffer, returning the written slice.
pub fn encode_datagram_into<'a>(msg: &Datagram, buf: &'a mut [u8; 32]) -> &'a [u8] {
    postcard::to_slice(msg, buf).expect("a 32-byte buffer always fits a Datagram")
}

pub fn encode_datagram(msg: &Datagram) -> Vec<u8> {
    let mut buf = [0u8; 32];
    encode_datagram_into(msg, &mut buf).to_vec()
}

pub fn decode_datagram(bytes: &[u8]) -> Result<Datagram, DecodeError> {
    Ok(postcard::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn agreed() -> features::Negotiated {
        features::Negotiated::negotiate(&postcard::to_stdvec(features::SUPPORTED).unwrap()).unwrap()
    }

    fn hello() -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            app_version: "0.1.0".into(),
            name: "Studio PC".into(),
            os: Os::Windows,
            screens: Screens {
                displays: vec![Display {
                    id: 1,
                    bounds: Rect::new(0.0, 0.0, 3840.0, 2160.0),
                    pixel_scale: 1.0,
                    ui_scale: 1.5,
                    primary: true,
                    name: "DELL U2723QE".into(),
                }],
                native_per_desk: 1.5,
            },
        }
    }

    #[test]
    fn directory_headers_are_distinct_from_empty_and_nonempty_files() {
        let mut encodings = Vec::new();
        for size in [None, Some(0), Some(123)] {
            let header = FileHeader {
                batch: 9,
                name: "folder/entry".into(),
                size,
                count: 3,
                index: 0,
                purpose: FilePurpose::Clipboard,
            };
            let encoded = encode_frame(&header);
            assert_eq!(decode_frame::<FileHeader>(&encoded[4..]).unwrap(), header);
            assert!(!encodings.contains(&encoded));
            encodings.push(encoded);
        }
    }

    #[test]
    fn cursor_shapes_and_viewer_generations_round_trip() {
        use CursorShape::*;
        for shape in [
            Arrow,
            Text,
            Pointer,
            Grab,
            Grabbing,
            Crosshair,
            NotAllowed,
            Copy,
            Alias,
            ContextMenu,
            ResizeHorizontal,
            ResizeVertical,
            ResizeDiagonalUp,
            ResizeDiagonalDown,
            ResizeColumn,
            ResizeRow,
            ZoomIn,
            ZoomOut,
        ] {
            for generation in [0, 1, u64::MAX] {
                let msg = Control::CursorShape { generation, shape };
                let bytes = msg.encode(agreed()).unwrap();
                assert_eq!(Control::decode(&bytes[4..], agreed()).unwrap(), Some(msg));
                assert!(bytes.len() <= 21, "cursor updates contain no image payload");
            }
        }
    }

    #[test]
    fn protocol_18_control_frames() {
        // Pin the header and Postcard field order independently of the codec.
        fn check([feature, version, kind]: [u8; 3], msg: Control, body: impl Serialize) {
            let mut frame = msg.encode(agreed()).unwrap();
            let len = u32::from_le_bytes(frame[..4].try_into().unwrap());
            assert_eq!(check_frame_len(len).unwrap(), frame.len() - 4);
            assert_eq!(&frame[4..10], &[feature, 0, version, 0, kind, 0], "{msg:?}");
            assert_eq!(&frame[10..], postcard::to_stdvec(&body).unwrap(), "{msg:?}");
            assert_eq!(Control::decode(&frame[4..], agreed()).unwrap(), Some(msg));
            frame.push(0);
            assert!(Control::decode(&frame[4..], agreed()).is_err());
        }

        let visit = u32::MAX;
        let seq = 7;
        let pos = Point::new(10.5, 20.0);
        let msg = Control::Enter { visit, seq, pos };
        check([1, 3, 1], msg, (visit, seq, pos));
        check([1, 3, 2], Control::Leave, ());
        let usage = 4;
        let down = true;
        let msg = Control::Key { usage, down };
        check([1, 3, 3], msg, (usage, down));
        let button = Button::Right;
        let down = false;
        let msg = Control::Button {
            visit,
            seq,
            button,
            down,
            pos,
        };
        check([1, 3, 4], msg, (visit, seq, button, down, pos));
        let scroll = Scroll::Wheel { x: 0.0, y: -120.0 };
        let msg = Control::Scroll {
            visit,
            seq,
            pos,
            scroll,
        };
        check([1, 3, 5], msg, (visit, seq, pos, scroll));
        check([1, 3, 6], Control::Yield, ());
        let mode = ControlMode {
            controller: Some("pc".into()),
            updated_at: 7,
        };
        check([1, 3, 8], Control::ControlMode(mode.clone()), mode);
        let epoch = u128::MAX;
        let presses = u64::MAX;
        let counters = vec![(1, 0), (epoch, presses)];
        let msg = Control::CapsSnapshot {
            epoch,
            initial_state: true,
            counters: counters.clone(),
        };
        check([1, 3, 9], msg, (epoch, true, counters));
        let msg = Control::CapsProgress { epoch, presses };
        check([1, 3, 10], msg, (epoch, presses));

        let screens = hello().screens;
        check([2, 1, 1], Control::Screens(screens.clone()), screens);
        for offset in [None, Some(pos)] {
            check([2, 1, 2], Control::Placement { offset }, offset);
        }
        check([4, 1, 1], Control::FileCancel { batch: 42 }, 42u64);

        let generation = 41;
        let request = ExtendRequest {
            width: 3840,
            height: 2160,
            hidpi: true,
            stream_width: 2560,
            stream_height: 1440,
            moving_width: 1920,
            moving_height: 1080,
            fps: 60,
            bitrate: 40_000_000,
        };
        let msg = Control::ExtendRequest {
            request,
            generation,
        };
        check([5, 2, 1], msg, (request, generation));
        let bounds = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let msg = Control::Extended { generation, bounds };
        check([5, 2, 2], msg, (generation, bounds));
        let shape = CursorShape::Text;
        let msg = Control::CursorShape { generation, shape };
        check([5, 2, 3], msg, (generation, shape));
        let msg = Control::ExtendStop {
            generation,
            reason: "closed".into(),
        };
        check([5, 2, 4], msg, (generation, "closed"));
        let track = 1;
        let msg = Control::Keyframe { generation, track };
        check([5, 2, 5], msg, (generation, track));
        let msg = Control::ExtendResize {
            generation,
            request,
        };
        check([5, 2, 6], msg, (generation, request));
        let origin = Point::new(-96.0, -1080.0);
        let picture = Rect::new(0.0, 0.0, 3840.0, 2160.0);
        let msg = Control::ExtendArrange {
            generation,
            origin,
            picture,
        };
        check([5, 2, 7], msg, (generation, origin, picture));

        // Audio kinds 1 through 4 have frozen frames in audio.rs.
        let output = Control::Audio(audio::Signal::Output(Some("Mic".into())));
        check([6, 3, 5], output, Some("Mic"));
        let choice = audio::Arrangement {
            revision: std::num::NonZeroU64::new(4).unwrap(),
            direction: audio::Direction::Receive,
        };
        check(
            [6, 3, 6],
            Control::Audio(audio::Signal::Arrangement(choice)),
            (4u64, 2u8),
        );
    }

    #[test]
    fn caps_frames_are_bounded_unambiguous_and_require_input_v3() {
        let frame = Control::CapsProgress {
            epoch: 5,
            presses: 7,
        }
        .encode(agreed())
        .unwrap();
        assert_eq!(frame, [8, 0, 0, 0, 1, 0, 3, 0, 10, 0, 5, 7]);
        let snapshot = |counters| Control::CapsSnapshot {
            epoch: 5,
            initial_state: false,
            counters,
        };
        let full = snapshot(
            (0..MAX_CAPS_ORIGINS as u128)
                .map(|id| (id, u64::MAX))
                .collect(),
        );
        let bytes = full.encode(agreed()).unwrap();
        assert_eq!(Control::decode(&bytes[4..], agreed()).unwrap(), Some(full));
        for counters in [vec![], vec![(5, 1), (5, 2)], vec![(6, 1)]] {
            assert!(snapshot(counters.clone()).encode(agreed()).is_err());
            let mut frame = vec![1, 0, 3, 0, 9, 0];
            frame.extend(postcard::to_stdvec(&(5u128, false, counters)).unwrap());
            assert!(Control::decode(&frame, agreed()).is_err());
        }
        let mut huge = vec![1, 0, 3, 0, 9, 0, 5, 0];
        huge.extend(postcard::to_stdvec(&usize::MAX).unwrap());
        assert!(matches!(
            Control::decode(&huge, agreed()),
            Err(DecodeError::Control(_))
        ));
        assert!(Control::decode(&[1, 0, 2, 0, 7, 0, 1, 1], agreed()).is_err());
        assert!(matches!(
            Control::decode(&[1, 0, 3, 0, 7, 0, 1, 1], agreed()),
            Err(DecodeError::Control("unknown kind for negotiated feature"))
        ));
    }

    #[test]
    fn frozen_v13_greeting_and_v18_control_headers() {
        // Protocol 13 Control::Hello with empty names and no displays, scale 1.
        let bytes = [0, 13, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 240, 63];
        let Greeting::Hello(mut old) = decode_frame(&bytes).unwrap();
        assert_eq!((old.protocol, old.os), (13, Os::Windows));
        old.protocol = PROTOCOL_VERSION;
        let frame = encode_frame(&Greeting::Hello(old));
        assert_eq!(&frame[4..6], &[0, 18]);
        assert_eq!(&frame[6..], &bytes[2..]);
        assert_eq!(
            Control::Leave.encode(agreed()).unwrap(),
            [6, 0, 0, 0, 1, 0, 3, 0, 2, 0]
        );
        assert_eq!(
            Control::Keyframe {
                generation: 41,
                track: 1
            }
            .encode(agreed())
            .unwrap(),
            [8, 0, 0, 0, 5, 0, 2, 0, 5, 0, 41, 1]
        );
    }

    #[test]
    fn skip_unsupported_extensions_and_reject_bad_frames_in_agreed_features() {
        let n = features::Negotiated::negotiate(
            &postcard::to_stdvec(&features::SUPPORTED[..2]).unwrap(),
        )
        .unwrap();
        assert!(
            Control::Keyframe {
                generation: 41,
                track: 0
            }
            .encode(n)
            .is_err()
        );
        for feature in [5, 99] {
            assert_eq!(
                Control::decode(&[feature, 0, 1, 0, 5, 0, 255, 255], n).unwrap(),
                None
            );
        }
        for frame in [
            &[1, 0, 3, 0, 1][..],   // truncated
            &[1, 0, 2, 0, 2, 0],    // wrong input version
            &[1, 0, 3, 0, 99, 0],   // unknown input kind
            &[1, 0, 3, 0, 2, 0, 1], // trailing data on Leave
            &[1, 0, 3, 0, 3, 0, 4], // missing key state
        ] {
            assert!(Control::decode(frame, n).is_err());
        }
        assert!(
            Control::ExtendStop {
                generation: 41,
                reason: "x".repeat(MAX_FRAME_LEN)
            }
            .encode(agreed())
            .is_err()
        );
        assert!(Control::decode(&vec![0; MAX_FRAME_LEN + 1], n).is_err());
    }

    #[test]
    fn video_frame_headers_round_trip_and_refuse_nonsense() {
        let header = VideoFrameHeader {
            len: 123_456,
            keyframe: true,
            sender_us: 21_500,
            skipped: 3,
            pts_us: 5_000_000_123,
        };
        assert_eq!(VideoFrameHeader::decode(header.encode()), Some(header));
        let mut huge = header.encode();
        huge[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(VideoFrameHeader::decode(huge), None);
        let mut bad_flag = header.encode();
        bad_flag[4] = 7;
        assert_eq!(VideoFrameHeader::decode(bad_flag), None);
    }

    #[test]
    fn pointer_datagrams_round_trip() {
        let d = Datagram::Pointer {
            seq: 7,
            pos: Point::new(-96.5, -1080.0),
        };
        assert_eq!(decode_datagram(&encode_datagram(&d)).unwrap(), d);
    }

    #[test]
    fn motion_datagram_is_small() {
        for (tag, d) in [
            (
                0,
                Datagram::Motion {
                    visit: u32::MAX,
                    after: u32::MAX - 1,
                    seq: u32::MAX,
                    pos: Point::new(-3840.25, 2159.75),
                },
            ),
            (
                1,
                Datagram::Pointer {
                    seq: u32::MAX,
                    pos: Point::new(-3840.25, 2159.75),
                },
            ),
        ] {
            let mut buf = [0u8; 32];
            let encoded = encode_datagram_into(&d, &mut buf);
            assert_eq!(encoded[0], tag);
            assert_eq!(encoded.len(), if tag == 0 { 32 } else { 22 });
            assert_eq!(decode_datagram(encoded).unwrap(), d);
            assert_eq!(encode_datagram(&d), encoded);
        }
    }

    #[test]
    fn pairing_codes_are_six_digits() {
        assert_eq!(pairing_code([0xff; 4]), 967_295);
        assert_eq!(format_pairing_code(42_917), "042 917");
        assert_eq!(format_pairing_code(7), "000 007");
    }

    #[test]
    fn oversized_frames_are_rejected() {
        assert!(check_frame_len(MAX_FRAME_LEN as u32 + 1).is_err());
    }

    proptest! {
        // Anything off the network must be rejected cleanly, never panic.
        #[test]
        fn decoders_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = Control::decode(&bytes, agreed());
            let _ = features::Negotiated::negotiate(&bytes);
            let _ = decode_frame::<Greeting>(&bytes);
            let _ = decode_frame::<Pair>(&bytes);
            let _ = decode_datagram(&bytes);
        }
    }
}
