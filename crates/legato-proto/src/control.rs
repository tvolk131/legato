//! Control frames following the two handshake frames.
//! u32 byte length | u16 feature | u16 version | u16 kind | Postcard fields.
//! All header integers are little endian. Kinds are local to a feature version.

use serde::{Serialize, de::DeserializeOwned};

use crate::audio::Signal;
use crate::features::{AUDIO, DISPLAY, FILES, Feature, INPUT, LAYOUT, Negotiated};
use crate::{Control, DecodeError, MAX_FRAME_LEN};

// Each row doubles as a match pattern on encode and a constructor on decode.
// Postcard writes tuple fields without a count, including () and (value,).
macro_rules! control_kinds {
    (
        $(($feature:ident, $kind:literal) => $variant:ident $args:tt $(via $read:ident)?,)+
        $audio:ident { $($id:literal => $signal:ident $(via $read_signal:ident)?,)* }
    ) => {
        impl Control {
            pub fn feature(&self) -> Feature {
                match self {
                    $(Self::$variant { .. } => $feature,)*
                    Self::Audio(_) => $audio,
                }
            }

            fn encode_with_header(&self, header: Header) -> Result<Vec<u8>, DecodeError> {
                match self {
                    $(Self::$variant $args => header.frame($kind, control_kinds!(fields $args)),)*
                    $(Self::Audio(Signal::$signal(value)) => header.frame($id, value),)*
                }
            }

            fn decode_body(feature: Feature, kind: u16, body: &[u8]) -> Result<Self, DecodeError> {
                match (feature, kind) {
                    $(($feature, $kind) => {
                        let control_kinds!(fields $args) = control_kinds!(read body $($read)?)?;
                        Ok(Self::$variant $args)
                    },)*
                    $(($audio, $id) => {
                        let value = control_kinds!(read body $($read_signal)?)?;
                        Ok(Self::Audio(Signal::$signal(value)))
                    },)*
                    _ => Err(DecodeError::Control("unknown kind for negotiated feature")),
                }
            }
        }
    };
    (fields { $($field:ident),* }) => { ($($field,)*) };
    (fields ($value:ident)) => { $value };
    (read $body:ident) => { fields($body) };
    (read $body:ident $read:ident) => { $read($body) };
}

// Permanent kind IDs and payload fields in wire order. A custom reader can
// bound variable-length data before allocating it.
control_kinds! {
    (INPUT, 1) => Enter { visit, seq, pos },
    (INPUT, 2) => Leave {},
    (INPUT, 3) => Key { usage, down },
    (INPUT, 4) => Button { visit, seq, button, down, pos },
    (INPUT, 5) => Scroll { visit, seq, pos, scroll },
    (INPUT, 6) => Yield {},
    // Kind 7 was the input v2 last-writer-wins lock.
    (INPUT, 8) => ControlMode(mode),
    (INPUT, 9) => CapsSnapshot { epoch, initial_state, counters } via snapshot_fields,
    (INPUT, 10) => CapsProgress { epoch, presses },

    (LAYOUT, 1) => Screens(screens),
    (LAYOUT, 2) => Placement { offset },
    (FILES, 1) => FileCancel { batch },

    (DISPLAY, 1) => ExtendRequest { request, generation },
    (DISPLAY, 2) => Extended { generation, bounds },
    (DISPLAY, 3) => CursorShape { generation, shape },
    (DISPLAY, 4) => ExtendStop { generation, reason },
    (DISPLAY, 5) => Keyframe { generation, track },
    (DISPLAY, 6) => ExtendResize { generation, request },
    (DISPLAY, 7) => ExtendArrange { generation, origin, picture },

    AUDIO {
        1 => Offer,
        2 => Accept,
        3 => Started,
        4 => Stop,
        5 => Output via output_label,
        6 => Arrangement,
    }
}

impl Control {
    /// Encode a complete frame, including its length, in a single buffer.
    pub fn encode(&self, features: Negotiated) -> Result<Vec<u8>, DecodeError> {
        let feature = self.feature();
        // Negotiation selects from the exact versions in SUPPORTED.
        let version = features
            .version(feature)
            .ok_or(DecodeError::Control("unsupported outbound feature version"))?;
        self.validate()?;
        self.encode_with_header(Header { feature, version })
    }

    /// Decode a single bounded frame without its length prefix. Unnegotiated
    /// optional features are skipped before inspecting their payload. A bad
    /// version or kind in an agreed schema is a protocol error.
    pub fn decode(frame: &[u8], features: Negotiated) -> Result<Option<Self>, DecodeError> {
        if frame.len() > MAX_FRAME_LEN {
            return Err(DecodeError::TooLarge(frame.len()));
        }
        let Some((&[a, b, c, d, e, f], body)) = frame.split_first_chunk::<6>() else {
            return Err(DecodeError::Control("truncated header"));
        };
        let feature = Feature(u16::from_le_bytes([a, b]));
        let version = u16::from_le_bytes([c, d]);
        let kind = u16::from_le_bytes([e, f]);
        let Some(agreed) = features.version(feature) else {
            return Ok(None);
        };
        if version != agreed {
            return Err(DecodeError::Control("unexpected feature version"));
        }
        let msg = Self::decode_body(feature, kind, body)?;
        msg.validate()?;
        Ok(Some(msg))
    }

    fn validate(&self) -> Result<(), DecodeError> {
        match self {
            Self::CapsSnapshot {
                epoch, counters, ..
            } => check_counters(*epoch, counters),
            Self::Audio(Signal::Output(label)) => check_label(label),
            _ => Ok(()),
        }
    }
}

type SnapshotFields = (u128, bool, Vec<(u128, u64)>);

fn snapshot_fields(body: &[u8]) -> Result<SnapshotFields, DecodeError> {
    // Bound the Postcard sequence before allocating from its length.
    let ((epoch, initial_state, len), mut rest) =
        postcard::take_from_bytes::<(u128, bool, usize)>(body)?;
    if len > crate::MAX_CAPS_ORIGINS {
        return Err(DecodeError::Control("too many Caps Lock origins"));
    }
    let mut counters = Vec::with_capacity(len);
    for _ in 0..len {
        let (entry, tail) = postcard::take_from_bytes(rest)?;
        counters.push(entry);
        rest = tail;
    }
    fields::<()>(rest)?;
    Ok((epoch, initial_state, counters))
}

fn output_label(body: &[u8]) -> Result<Option<String>, DecodeError> {
    if body.len() > crate::audio::MAX_LABEL_BYTES + 3 {
        return Err(DecodeError::Control("oversized audio output"));
    }
    fields(body)
}

struct Header {
    feature: Feature,
    version: u16,
}

impl Header {
    fn frame(self, kind: u16, body: impl Serialize) -> Result<Vec<u8>, DecodeError> {
        let mut frame = Vec::with_capacity(40);
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(&self.feature.0.to_le_bytes());
        frame.extend_from_slice(&self.version.to_le_bytes());
        frame.extend_from_slice(&kind.to_le_bytes());
        let mut frame = postcard::to_extend(&body, frame)?;
        let len = frame.len() - 4;
        if len > MAX_FRAME_LEN {
            return Err(DecodeError::TooLarge(len));
        }
        frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
        Ok(frame)
    }
}

fn check_counters(epoch: u128, counters: &[(u128, u64)]) -> Result<(), DecodeError> {
    let mut origins = std::collections::HashSet::new();
    if counters.len() > crate::MAX_CAPS_ORIGINS
        || counters.iter().any(|&(id, _)| !origins.insert(id))
        || !origins.contains(&epoch)
    {
        return Err(DecodeError::Control("invalid Caps Lock origins"));
    }
    Ok(())
}

fn check_label(label: &Option<String>) -> Result<(), DecodeError> {
    if let Some(s) = label
        && (s.trim().is_empty()
            || s.len() > crate::audio::MAX_LABEL_BYTES
            || s.contains(char::is_control))
    {
        return Err(DecodeError::Control("invalid audio output name"));
    }
    Ok(())
}

fn fields<T: DeserializeOwned>(body: &[u8]) -> Result<T, DecodeError> {
    let (value, trailing) = postcard::take_from_bytes(body)?;
    if !trailing.is_empty() {
        return Err(DecodeError::Control("trailing payload data"));
    }
    Ok(value)
}
