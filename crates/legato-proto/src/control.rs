//! Control frames following the two handshake frames.
//! u32 byte length | u16 feature | u16 version | u16 kind | Postcard fields.
//! All header integers are little endian. Kinds are local to a feature version.

use serde::{Serialize, de::DeserializeOwned};

use crate::audio::Signal;
use crate::features::{AUDIO, DISPLAY, FILES, Feature, INPUT, LAYOUT, Negotiated};
use crate::{Control, DecodeError, MAX_FRAME_LEN};

impl Control {
    pub fn feature(&self) -> Feature {
        match self {
            Self::Enter { .. }
            | Self::Leave
            | Self::Key { .. }
            | Self::Button { .. }
            | Self::Scroll { .. }
            | Self::Yield
            | Self::CapsSnapshot { .. }
            | Self::CapsProgress { .. }
            | Self::ControlMode(_) => INPUT,
            Self::Screens(_) | Self::Placement { .. } => LAYOUT,
            Self::Audio(_) => AUDIO,
            Self::FileCancel { .. } => FILES,
            Self::ExtendRequest { .. }
            | Self::Extended { .. }
            | Self::CursorShape { .. }
            | Self::ExtendStop { .. }
            | Self::Keyframe { .. }
            | Self::ExtendResize { .. }
            | Self::ExtendArrange { .. } => DISPLAY,
        }
    }

    /// Encode a complete frame, including its length, in a single buffer.
    pub fn encode(&self, features: Negotiated) -> Result<Vec<u8>, DecodeError> {
        let feature = self.feature();
        // Negotiation selects from the exact versions in SUPPORTED.
        let version = features
            .version(feature)
            .ok_or(DecodeError::Control("unsupported outbound feature version"))?;
        let header = Header { feature, version };
        match self {
            Self::Enter { visit, seq, pos } => header.frame(1, (visit, seq, pos)),
            Self::Leave => header.frame(2, ()),
            Self::Key { usage, down } => header.frame(3, (usage, down)),
            Self::Button {
                visit,
                seq,
                button,
                down,
                pos,
            } => header.frame(4, (visit, seq, button, down, pos)),
            Self::Scroll {
                visit,
                seq,
                pos,
                scroll,
            } => header.frame(5, (visit, seq, pos, scroll)),
            Self::Yield => header.frame(6, ()),
            Self::ControlMode(mode) => header.frame(8, mode),
            Self::CapsSnapshot {
                epoch,
                initial_state,
                counters,
            } => {
                check_counters(*epoch, counters)?;
                header.frame(9, (epoch, initial_state, counters))
            }
            Self::CapsProgress { epoch, presses } => header.frame(10, (epoch, presses)),
            Self::Screens(screens) => header.frame(1, screens),
            Self::Placement { offset } => header.frame(2, offset),
            Self::Audio(Signal::Output(label)) => {
                check_label(label)?;
                header.frame(5, label)
            }
            Self::Audio(Signal::Offer(id)) => header.frame(1, id),
            Self::Audio(Signal::Accept(id)) => header.frame(2, id),
            Self::Audio(Signal::Started(id)) => header.frame(3, id),
            Self::Audio(Signal::Stop(id)) => header.frame(4, id),
            Self::FileCancel { batch } => header.frame(1, batch),
            Self::ExtendRequest {
                request,
                generation,
            } => header.frame(1, (request, generation)),
            Self::Extended { generation, bounds } => header.frame(2, (generation, bounds)),
            Self::CursorShape { generation, shape } => header.frame(3, (generation, shape)),
            Self::ExtendStop { generation, reason } => header.frame(4, (generation, reason)),
            Self::Keyframe { generation, track } => header.frame(5, (generation, track)),
            Self::ExtendResize {
                generation,
                request,
            } => header.frame(6, (generation, request)),
            Self::ExtendArrange {
                generation,
                origin,
                picture,
            } => header.frame(7, (generation, origin, picture)),
        }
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
        let msg = match (feature, kind) {
            (INPUT, 1) => {
                let (visit, seq, pos) = fields(body)?;
                Self::Enter { visit, seq, pos }
            }
            (INPUT, 2) => {
                fields::<()>(body)?;
                Self::Leave
            }
            (INPUT, 3) => {
                let (usage, down) = fields(body)?;
                Self::Key { usage, down }
            }
            (INPUT, 4) => {
                let (visit, seq, button, down, pos) = fields(body)?;
                Self::Button {
                    visit,
                    seq,
                    button,
                    down,
                    pos,
                }
            }
            (INPUT, 5) => {
                let (visit, seq, pos, scroll) = fields(body)?;
                Self::Scroll {
                    visit,
                    seq,
                    pos,
                    scroll,
                }
            }
            (INPUT, 6) => {
                fields::<()>(body)?;
                Self::Yield
            }
            // Kind 7 was the input v2 last-writer-wins lock.
            (INPUT, 8) => Self::ControlMode(fields(body)?),
            (INPUT, 9) => {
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
                check_counters(epoch, &counters)?;
                Self::CapsSnapshot {
                    epoch,
                    initial_state,
                    counters,
                }
            }
            (INPUT, 10) => {
                let (epoch, presses) = fields(body)?;
                Self::CapsProgress { epoch, presses }
            }
            (LAYOUT, 1) => Self::Screens(fields(body)?),
            (LAYOUT, 2) => Self::Placement {
                offset: fields(body)?,
            },
            (AUDIO, 5) => {
                if body.len() > crate::audio::MAX_LABEL_BYTES + 3 {
                    return Err(DecodeError::Control("oversized audio output"));
                }
                let label = fields(body)?;
                check_label(&label)?;
                Self::Audio(Signal::Output(label))
            }
            (AUDIO, 1) => Self::Audio(Signal::Offer(fields(body)?)),
            (AUDIO, 2) => Self::Audio(Signal::Accept(fields(body)?)),
            (AUDIO, 3) => Self::Audio(Signal::Started(fields(body)?)),
            (AUDIO, 4) => Self::Audio(Signal::Stop(fields(body)?)),
            (FILES, 1) => Self::FileCancel {
                batch: fields(body)?,
            },
            (DISPLAY, 1) => {
                let (request, generation) = fields(body)?;
                Self::ExtendRequest {
                    request,
                    generation,
                }
            }
            (DISPLAY, 2) => {
                let (generation, bounds) = fields(body)?;
                Self::Extended { generation, bounds }
            }
            (DISPLAY, 3) => {
                let (generation, shape) = fields(body)?;
                Self::CursorShape { generation, shape }
            }
            (DISPLAY, 4) => {
                let (generation, reason) = fields(body)?;
                Self::ExtendStop { generation, reason }
            }
            (DISPLAY, 5) => {
                let (generation, track) = fields(body)?;
                Self::Keyframe { generation, track }
            }
            (DISPLAY, 6) => {
                let (generation, request) = fields(body)?;
                Self::ExtendResize {
                    generation,
                    request,
                }
            }
            (DISPLAY, 7) => {
                let (generation, origin, picture) = fields(body)?;
                Self::ExtendArrange {
                    generation,
                    origin,
                    picture,
                }
            }
            _ => return Err(DecodeError::Control("unknown kind for negotiated feature")),
        };
        Ok(Some(msg))
    }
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
