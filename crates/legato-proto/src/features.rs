//! Feature negotiation. IDs are permanent integers so an older
//! peer can read a newer offer without decoding an unknown Postcard variant.

use serde::{Deserialize, Serialize};

use crate::{DecodeError, FilePurpose};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feature(pub u16);

pub const INPUT: Feature = Feature(1);
pub const LAYOUT: Feature = Feature(2);
pub const CLIPBOARD: Feature = Feature(3);
pub const FILES: Feature = Feature(4);
pub const DISPLAY: Feature = Feature(5);
/// Negotiates signaling support only. Audio still needs consent in both directions.
pub const AUDIO: Feature = Feature(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRange {
    pub feature: Feature,
    pub min: u16,
    pub max: u16,
}

impl VersionRange {
    const fn exact(feature: Feature, version: u16) -> Self {
        Self {
            feature,
            min: version,
            max: version,
        }
    }

    const fn v1(feature: Feature) -> Self {
        Self::exact(feature, 1)
    }

    fn common(self, other: Self) -> Option<u16> {
        let highest = self.max.min(other.max);
        (highest >= self.min.max(other.min)).then_some(highest)
    }
}

/// Sent as a Postcard sequence after both greetings have passed the core check.
pub const SUPPORTED: &[VersionRange] = &[
    VersionRange::exact(INPUT, 3),
    VersionRange::v1(LAYOUT),
    VersionRange::exact(CLIPBOARD, 2),
    VersionRange::v1(FILES),
    VersionRange::exact(DISPLAY, 2),
    VersionRange::exact(AUDIO, 2),
];

/// Restrict the local offer before sending it and when intersecting ranges.
pub fn offer(audio: bool) -> Vec<VersionRange> {
    SUPPORTED
        .iter()
        .copied()
        .filter(|v| audio || v.feature != AUDIO)
        .collect()
}

const MAX_FEATURES: usize = 32;

/// One selected version per locally supported feature. Zero means disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated([u16; SUPPORTED.len()]);

impl Negotiated {
    /// Parse the peer's offer directly from the bounded frame. Check its
    /// count before allocating or decoding any entries.
    pub fn negotiate(payload: &[u8]) -> Result<Self, DecodeError> {
        Self::negotiate_for(payload, true)
    }

    /// Compute the intersection with the same local offer sent on this connection.
    pub fn negotiate_for(payload: &[u8], audio: bool) -> Result<Self, DecodeError> {
        use DecodeError::Negotiation;
        let (count, mut rest) = postcard::take_from_bytes::<usize>(payload)?;
        if count > MAX_FEATURES {
            return Err(Negotiation("too many feature ranges"));
        }
        let mut versions = [0; SUPPORTED.len()];
        let mut seen = Vec::with_capacity(count);
        for _ in 0..count {
            let (offer, tail) = postcard::take_from_bytes::<VersionRange>(rest)?;
            rest = tail;
            if offer.feature.0 == 0 || offer.min == 0 || offer.max < offer.min {
                return Err(Negotiation("invalid feature range"));
            }
            if seen.contains(&offer.feature) {
                return Err(Negotiation("duplicate feature range"));
            }
            seen.push(offer.feature);
            if let Some(i) = index(offer.feature).filter(|_| audio || offer.feature != AUDIO) {
                versions[i] = SUPPORTED[i].common(offer).unwrap_or(0);
            }
        }
        if !rest.is_empty() {
            return Err(Negotiation("trailing data in feature offer"));
        }
        let negotiated = Self(versions);
        for (feature, name) in [(INPUT, "input"), (LAYOUT, "layout")] {
            if !negotiated.supports(feature) {
                return Err(DecodeError::RequiredFeature(name));
            }
        }
        Ok(negotiated)
    }

    pub fn version(self, feature: Feature) -> Option<u16> {
        index(feature).map(|i| self.0[i]).filter(|v| *v != 0)
    }

    pub fn supports(self, feature: Feature) -> bool {
        self.version(feature).is_some()
    }

    pub fn allows_file(self, purpose: FilePurpose) -> bool {
        self.supports(FILES) && (purpose != FilePurpose::Clipboard || self.supports(CLIPBOARD))
    }
}

fn index(feature: Feature) -> Option<usize> {
    SUPPORTED.iter().position(|range| range.feature == feature)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn negotiate(offers: &[VersionRange]) -> Result<Negotiated, DecodeError> {
        Negotiated::negotiate(&postcard::to_stdvec(offers).unwrap())
    }

    #[test]
    fn ranges_select_the_highest_common_version_in_either_order() {
        let a = VersionRange {
            feature: INPUT,
            min: 2,
            max: 5,
        };
        let b = VersionRange {
            feature: INPUT,
            min: 1,
            max: 3,
        };
        assert_eq!(a.common(b), Some(3));
        assert_eq!(b.common(a), Some(3));
        assert_eq!(a.common(VersionRange::v1(INPUT)), None);
    }

    #[test]
    fn unknown_missing_and_incompatible_optional_features_do_not_disable_input() {
        let offers = [
            VersionRange::v1(Feature(500)),
            VersionRange {
                feature: DISPLAY,
                min: 3,
                max: 3,
            },
            VersionRange::v1(FILES),
            VersionRange::v1(LAYOUT),
            VersionRange {
                feature: INPUT,
                min: 1,
                max: 3,
            },
        ];
        let n = negotiate(&offers).unwrap();
        assert_eq!(n.version(INPUT), Some(3));
        assert_eq!(n.version(LAYOUT), Some(1));
        for feature in [Feature(500), DISPLAY, CLIPBOARD, AUDIO] {
            assert!(!n.supports(feature));
        }
        assert!(n.allows_file(FilePurpose::Drop));
        assert!(!n.allows_file(FilePurpose::Clipboard));
    }

    #[test]
    fn generationless_clipboard_and_display_are_independently_disabled() {
        for legacy in [CLIPBOARD, DISPLAY] {
            let mut offers = SUPPORTED.to_vec();
            *offers.iter_mut().find(|r| r.feature == legacy).unwrap() = VersionRange::v1(legacy);
            let n = negotiate(&offers).unwrap();
            assert!(!n.supports(legacy));
            for feature in [DISPLAY, CLIPBOARD] {
                if feature != legacy {
                    assert_eq!(n.version(feature), Some(2));
                }
            }
            assert!(n.allows_file(FilePurpose::Send));
            assert_eq!(n.allows_file(FilePurpose::Clipboard), legacy != CLIPBOARD);
        }
    }

    #[test]
    fn reject_invalid_duplicate_excess_and_incomplete_offers() {
        for invalid in [
            VersionRange::v1(Feature(0)),
            VersionRange::v1(INPUT),
            VersionRange {
                feature: AUDIO,
                min: 0,
                max: 1,
            },
            VersionRange {
                feature: AUDIO,
                min: 2,
                max: 1,
            },
        ] {
            let mut offers = SUPPORTED.to_vec();
            offers.push(invalid);
            assert!(negotiate(&offers).is_err());
        }
        assert!(matches!(
            negotiate(&SUPPORTED[1..]),
            Err(DecodeError::RequiredFeature("input"))
        ));
        let mut incompatible = SUPPORTED.to_vec();
        incompatible[0] = VersionRange::exact(INPUT, 2);
        assert!(matches!(
            negotiate(&incompatible),
            Err(DecodeError::RequiredFeature("input"))
        ));
        let mut incompatible = SUPPORTED.to_vec();
        incompatible[1].min = 2;
        incompatible[1].max = 3;
        assert!(matches!(
            negotiate(&incompatible),
            Err(DecodeError::RequiredFeature("layout"))
        ));
        assert!(Negotiated::negotiate(&[33]).is_err());
        let mut valid = postcard::to_stdvec(SUPPORTED).unwrap();
        assert!(Negotiated::negotiate(&valid[..valid.len() - 1]).is_err());
        valid.push(0);
        assert!(Negotiated::negotiate(&valid).is_err());
    }
}
