//! Stereo IEEE float packets. Both directions reuse a single scratch buffer.

use anyhow::{Context, Result, ensure};

use crate::Frame;

pub(super) const RATE: u32 = 48_000;

fn normalize(frames: &mut [Frame]) {
    for value in frames.as_flattened_mut() {
        *value = if value.is_finite() {
            value.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }
}

/// # Safety
/// For non-silent packets, a non-null source must point to at least
/// `count` initialized stereo float frames disjoint from `scratch`.
pub(super) unsafe fn copy_capture(
    scratch: &mut [Frame],
    count: u32,
    data: *const u8,
    silent: bool,
) -> Result<&[Frame]> {
    let packet = scratch
        .get_mut(..count as usize)
        .context("oversized loopback packet")?;
    if silent {
        packet.fill([0.0; 2]);
    } else {
        ensure!(!data.is_null(), "missing loopback samples");
        // SAFETY: copy bytes to allow unaligned WASAPI data, including on ARM64.
        unsafe {
            std::ptr::copy_nonoverlapping(data, packet.as_mut_ptr().cast(), size_of_val(packet))
        };
        normalize(packet);
    }
    Ok(packet)
}

pub(super) fn render<'a>(
    scratch: &'a mut [Frame],
    queued: u32,
    callback: &mut impl FnMut(&mut [Frame], u32),
) -> Result<&'a [Frame]> {
    let available = scratch
        .len()
        .checked_sub(queued as usize)
        .context("invalid WASAPI padding")?;
    let block = &mut scratch[..available];
    if !block.is_empty() {
        block.fill([0.0; 2]);
        callback(block, RATE);
        normalize(block);
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn silent_loopback_ignores_data_and_preserves_packet_length() {
        let mut frames = [[1.0; 2]; 3];
        // SAFETY: silent packets have no readable sample data.
        let packet = unsafe { copy_capture(&mut frames, 2, ptr::null(), true) }.unwrap();
        assert_eq!(packet, &[[0.0; 2]; 2]);
        assert_eq!(frames[2], [1.0; 2]);
    }

    #[test]
    fn capture_checks_size_and_copies_unaligned_interleaved_samples() {
        let mut data = vec![0_u8];
        for sample in [0.25_f32, -0.75, f32::NAN, 1.25] {
            data.extend_from_slice(&sample.to_ne_bytes());
        }
        let mut frames = [[0.0; 2]; 2];
        // SAFETY: the first packet has two complete frames. Null sources
        // are rejected without reading memory.
        unsafe {
            let packet = copy_capture(&mut frames, 2, data[1..].as_ptr(), false).unwrap();
            assert_eq!(packet, &[[0.25, -0.75], [0.0, 1.0]]);
            assert!(copy_capture(&mut frames, 1, ptr::null(), false).is_err());
            assert!(copy_capture(&mut frames, 3, ptr::null(), true).is_err());
        }
    }

    #[test]
    fn playback_starts_silent_every_time_and_respects_padding() {
        let mut frames = [[1.0; 2]; 3];
        let block = render(&mut frames, 1, &mut |block, rate| {
            assert_eq!(rate, 48_000);
            assert_eq!(block, &[[0.0; 2]; 2]);
            block[0] = [-2.0, f32::INFINITY];
        })
        .unwrap();
        assert_eq!(block, &[[-1.0, 0.0], [0.0; 2]]);
        let underrun = render(&mut frames, 0, &mut |_, _| {}).unwrap();
        assert_eq!(underrun, &[[0.0; 2]; 3]);
        assert!(
            render(&mut frames, 3, &mut |_, _| unreachable!())
                .unwrap()
                .is_empty()
        );
        assert!(render(&mut frames, 4, &mut |_, _| unreachable!()).is_err());
    }
}
