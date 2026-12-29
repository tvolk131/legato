//! Audio v3 carries one 10 ms, 48 kHz stereo Opus frame per QUIC datagram.
//! Stream IDs are scoped to one authenticated connection. Output device IDs
//! and gain settings stay on the receiving machine.

use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

pub const MAX_LABEL_BYTES: usize = 192;
pub const TAG: u8 = 0xa1;
pub const MAX_PACKET_BYTES: usize = 1000;
pub const HEADER_LEN: usize = 1 + 8 + 4;

/// The saved direction for this pair, from the message sender's perspective.
/// A peer can only configure its own link. Device IDs and gains stay local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Off,
    Send,
    Receive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arrangement {
    pub revision: NonZeroU64,
    pub direction: Direction,
}

/// Reliable signaling. A source cannot open capture until the output owner
/// accepts its offer. Either party can stop the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    Arrangement(Arrangement),
    /// Only to selected sources. None withdraws the output. A fresh Some
    /// allows a new offer, including after a change of output.
    Output(Option<String>),
    Offer(NonZeroU64),
    Accept(NonZeroU64),
    Started(NonZeroU64),
    Stop(NonZeroU64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub stream: NonZeroU64,
    pub seq: u32,
}

impl Header {
    pub fn encode(self, opus: &[u8]) -> Option<Vec<u8>> {
        if !(1..=MAX_PACKET_BYTES).contains(&opus.len()) {
            return None;
        }
        let mut bytes = Vec::with_capacity(HEADER_LEN + opus.len());
        bytes.push(TAG);
        bytes.extend_from_slice(&self.stream.get().to_le_bytes());
        bytes.extend_from_slice(&self.seq.to_le_bytes());
        bytes.extend_from_slice(opus);
        Some(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if !(HEADER_LEN + 1..=HEADER_LEN + MAX_PACKET_BYTES).contains(&bytes.len())
            || bytes[0] != TAG
        {
            return None;
        }
        Some(Self {
            stream: NonZeroU64::new(u64::from_le_bytes(bytes[1..9].try_into().ok()?))?,
            seq: u32::from_le_bytes(bytes[9..13].try_into().ok()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Control,
        features::{self, Negotiated},
    };

    #[test]
    fn small_audio_datagrams_are_distinct_from_input() {
        let header = Header {
            stream: NonZeroU64::new(42).unwrap(),
            seq: u32::MAX,
        };
        let mut packet = header.encode(&[2, 3]).unwrap();
        assert_eq!(
            &packet,
            &[0xa1, 42, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 2, 3]
        );
        assert_eq!(Header::decode(&packet), Some(header));
        assert!(crate::decode_datagram(&packet).is_err());
        for n in 0..=HEADER_LEN {
            assert!(Header::decode(&packet[..n]).is_none());
        }
        packet[1] = 0;
        assert!(Header::decode(&packet).is_none());
        packet[1] = 42;
        packet[0] = 0;
        assert!(Header::decode(&packet).is_none());
        assert!(header.encode(&[]).is_none());
        assert!(header.encode(&[0; MAX_PACKET_BYTES + 1]).is_none());
        let mut largest = header.encode(&[0; MAX_PACKET_BYTES]).unwrap();
        assert_eq!(Header::decode(&largest), Some(header));
        largest.push(0);
        assert!(Header::decode(&largest).is_none());
    }

    #[test]
    fn output_is_bounded_and_arrangements_require_audio_v3() {
        let agreed =
            Negotiated::negotiate(&postcard::to_stdvec(&features::offer(true)).unwrap()).unwrap();
        let mut old = features::offer(true);
        let v = old
            .iter_mut()
            .find(|v| v.feature == features::AUDIO)
            .unwrap();
        v.min = 2;
        v.max = 2;
        let legacy = Negotiated::negotiate(&postcard::to_stdvec(&old).unwrap()).unwrap();
        for direction in [Direction::Off, Direction::Send, Direction::Receive] {
            let msg = Control::Audio(Signal::Arrangement(Arrangement {
                revision: NonZeroU64::new(7).unwrap(),
                direction,
            }));
            let frame = msg.encode(agreed).unwrap();
            assert_eq!(
                Control::decode(&frame[4..], agreed).unwrap(),
                Some(msg.clone())
            );
            assert_eq!(Control::decode(&frame[4..], legacy).unwrap(), None);
            assert!(msg.encode(legacy).is_err());
        }
        for value in [
            None,
            Some("Studio".into()),
            Some("é".repeat(MAX_LABEL_BYTES / 2)),
        ] {
            let msg = Control::Audio(Signal::Output(value));
            let frame = msg.encode(agreed).unwrap();
            assert_eq!(
                Control::decode(&frame[4..], agreed).unwrap(),
                Some(msg.clone())
            );
            assert_eq!(Control::decode(&frame[4..], legacy).unwrap(), None);
            assert!(msg.encode(legacy).is_err());
        }
        for value in [
            " ".into(),
            "Bad\nname".into(),
            "x".repeat(MAX_LABEL_BYTES + 1),
        ] {
            let mut frame = vec![6, 0, 3, 0, 5, 0];
            frame.extend(postcard::to_stdvec(&Some(&value)).unwrap());
            assert!(Control::decode(&frame, agreed).is_err());
            assert!(
                Control::Audio(Signal::Output(Some(value)))
                    .encode(agreed)
                    .is_err()
            );
        }
    }

    #[test]
    fn signaling_requires_a_mutual_offer_and_a_nonzero_stream() {
        let enabled = postcard::to_stdvec(&features::offer(true)).unwrap();
        let disabled = postcard::to_stdvec(&features::offer(false)).unwrap();
        let both = Negotiated::negotiate(&enabled).unwrap();
        let local_only = Negotiated::negotiate(&disabled).unwrap();
        let remote_only = Negotiated::negotiate_for(&enabled, false).unwrap();
        assert_eq!(local_only, remote_only);
        let id = NonZeroU64::new(17).unwrap();
        for (kind, signal) in [
            Signal::Offer(id),
            Signal::Accept(id),
            Signal::Started(id),
            Signal::Stop(id),
        ]
        .into_iter()
        .enumerate()
        {
            let msg = Control::Audio(signal);
            assert!(msg.encode(local_only).is_err());
            let mut frame = msg.encode(both).unwrap();
            assert_eq!(&frame[4..], &[6, 0, 3, 0, kind as u8 + 1, 0, 17]);
            assert_eq!(Control::decode(&frame[4..], remote_only).unwrap(), None);
            assert_eq!(Control::decode(&frame[4..], both).unwrap(), Some(msg));
            frame[10] = 0;
            assert!(Control::decode(&frame[4..], both).is_err());
        }
    }
}
