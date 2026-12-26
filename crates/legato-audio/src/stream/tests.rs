use super::*;
use std::f32::consts::TAU;

fn tones(rate: u32, count: usize) -> Vec<Frame> {
    (0..count)
        .map(|i| {
            let t = TAU * i as f32 / rate as f32;
            [0.4 * (500.0 * t).sin(), 0.25 * (1700.0 * t).sin()]
        })
        .collect()
}

fn encode(samples: &[Frame], rate: u32, chunk: usize) -> Vec<Vec<u8>> {
    let mut encoder = Encoder::new().unwrap();
    let mut packets = vec![];
    for block in samples.chunks(chunk) {
        encoder
            .push(block, rate, |packet| packets.push(packet.to_vec()))
            .unwrap();
    }
    packets
}

fn packets(n: usize) -> Vec<Vec<u8>> {
    encode(&tones(RATE, FRAMES * n), RATE, 113)
}

fn source(packets: &[Vec<u8>]) -> Playout {
    let mut source = Playout::new().unwrap();
    for (seq, packet) in packets.iter().enumerate() {
        source.push(seq as u32, packet).unwrap();
    }
    source
}

// Measure a tone independent of the codec and resampler's group delay.
fn amplitude(data: &[Frame], rate: u32, channel: usize, hz: f32) -> f32 {
    let mut sin = 0.0;
    let mut cos = 0.0;
    for (i, frame) in data.iter().enumerate() {
        let phase = TAU * hz * i as f32 / rate as f32;
        sin += frame[channel] * phase.sin();
        cos += frame[channel] * phase.cos();
    }
    2.0 * sin.hypot(cos) / data.len() as f32
}

#[test]
fn packetizes_complete_ten_ms_intervals_independent_of_capture_chunks() {
    for rate in [8_000, 44_100, RATE, 88_200, 96_000, 192_000, 384_000] {
        let samples = tones(rate, rate as usize / 10);
        let packets = encode(&samples, rate, 127);
        assert_eq!(packets.len(), 10, "rate {rate}");
        assert_eq!(packets, encode(&samples, rate, samples.len()));
        for packet in packets {
            assert!((2..=MAX_PACKET_BYTES).contains(&packet.len()));
            assert_eq!(packet::samples_per_frame(&packet, RATE), Some(FRAMES));
            assert_eq!(packet::frame_sizes(&packet).unwrap().len(), 1);
        }
        assert_eq!(encode(&samples[..samples.len() - 1], rate, 97).len(), 9);
    }
}

#[test]
fn opus_round_trip_preserves_stereo_and_pitch_at_different_device_rates() {
    for (input, output) in [
        (44_100, 96_000),
        (RATE, RATE),
        (96_000, 44_100),
        (47_999, 48_003),
    ] {
        let packets = encode(&tones(input, input as usize * 12 / 100), input, 61);
        let mut source = source(&packets);
        let mut pcm = vec![[0.0; 2]; output as usize / 10];
        for block in pcm.chunks_mut(241) {
            source.mix(block, output, 1.0).unwrap();
        }
        assert_eq!(source.stats().concealed, 0);
        let steady = &pcm[output as usize / 25..];
        assert!(amplitude(steady, output, 0, 500.0) > 0.3);
        assert!(amplitude(steady, output, 1, 1700.0) > 0.18);
        assert!(amplitude(steady, output, 1, 500.0) < 0.04);
        assert!(amplitude(steady, output, 0, 1700.0) < 0.04);
    }
}

#[test]
fn downsampling_removes_ultrasonic_input_before_it_aliases() {
    // Without an anti-aliasing filter this would become an audible 12 kHz tone.
    let input: Vec<_> = (0..9600)
        .map(|i| [(TAU * 36_000.0 * i as f32 / 96_000.0).sin(); 2])
        .collect();
    let mut playout = source(&encode(&input, 96_000, 128));
    let mut pcm = vec![[0.0; 2]; FRAMES * 9];
    playout.mix(&mut pcm, RATE, 1.0).unwrap();
    assert!(amplitude(&pcm[FRAMES * 3..], RATE, 0, 12_000.0) < 0.001);
}

#[test]
fn reorders_across_wrap_including_the_first_pair_and_ignores_duplicates() {
    let packets = packets(8);
    let mut sorted = source(&packets);
    let mut reordered = Playout::new().unwrap();
    for i in [1, 0, 3, 2, 3, 4, 7, 5, 6] {
        reordered
            .push((i as u32).wrapping_sub(3), &packets[i])
            .unwrap();
    }
    let mut expected = vec![[0.0; 2]; 7 * FRAMES];
    let mut actual = expected.clone();
    sorted.mix(&mut expected, RATE, 1.0).unwrap();
    for block in actual.chunks_mut(43) {
        reordered.mix(block, RATE, 1.0).unwrap();
    }
    reordered.push(u32::MAX, &packets[2]).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(reordered.stats().duplicates, 1);
    assert_eq!(reordered.stats().late, 1);
    assert_eq!(reordered.stats().concealed, 0);
}

#[test]
fn opus_conceals_one_missing_frame_and_recovers_in_sequence() {
    let mut source = Playout::new().unwrap();
    for (i, packet) in packets(10).iter().enumerate() {
        if i != 4 {
            source.push(i as u32, packet).unwrap();
        }
    }
    let mut output = vec![[0.0; 2]; 9 * FRAMES];
    source.mix(&mut output, RATE, 1.0).unwrap();
    assert_eq!(source.stats().concealed, 1);
    assert_eq!(source.stats().target_packets, 3);
    let concealed = &output[4 * FRAMES..5 * FRAMES];
    assert!(amplitude(concealed, RATE, 0, 500.0) > 0.08);
    assert!(amplitude(&output[7 * FRAMES..], RATE, 0, 500.0) > 0.25);
}

#[test]
fn startup_and_concealment_are_bounded_even_for_a_single_packet_then_idle() {
    let packets = packets(4);
    let mut playout = source(&packets[..1]);
    let mut output = vec![[0.0; 2]; RATE as usize];
    playout.mix(&mut output, RATE, 1.0).unwrap();
    assert!(output[..2 * FRAMES].iter().all(|s| *s == [0.0; 2]));
    assert!(
        output[2 * FRAMES..3 * FRAMES]
            .iter()
            .any(|s| s[0].abs() > 0.01)
    );
    assert!(output[7 * FRAMES..].iter().all(|s| *s == [0.0; 2]));
    assert_eq!(playout.stats().decoded, 1);
    assert_eq!(playout.stats().concealed, 3);
    playout.push(0, &packets[0]).unwrap();
    playout.mix(&mut output, RATE, 1.0).unwrap();
    assert_eq!(playout.stats().late, 1);
    assert_eq!(playout.stats().concealed, 3);
    // Process loopback can stop sending without advancing its sequence.
    for i in 1..4 {
        playout.push(i, &packets[i as usize]).unwrap();
    }
    playout.mix(&mut output, RATE, 1.0).unwrap();
    assert_eq!(playout.stats().decoded, 4);
    assert!(amplitude(&output[FRAMES..3 * FRAMES], RATE, 0, 500.0) > 0.1);
}

#[test]
fn mix_adds_each_gain_without_clipping_and_mute_advances_time() {
    let packets = packets(7);
    let mut a = source(&packets);
    let mut b = source(&packets);
    let mut reference = source(&packets);
    let mut combined = vec![[0.9; 2]; 5 * FRAMES];
    let mut solo = vec![[0.0; 2]; combined.len()];
    a.mix(&mut combined, RATE, 0.25).unwrap();
    b.mix(&mut combined[..FRAMES], RATE, 0.0).unwrap();
    b.mix(&mut combined[FRAMES..], RATE, 0.5).unwrap();
    reference.mix(&mut solo, RATE, 1.0).unwrap();
    for (i, (mixed, sample)) in combined.iter().zip(solo).enumerate() {
        let gain = if i < FRAMES { 0.25 } else { 0.75 };
        for ch in 0..2 {
            assert!((mixed[ch] - (0.9 + gain * sample[ch])).abs() < 1e-6);
        }
    }
    assert!(combined.iter().any(|f| f[0] > 1.0));
}

#[test]
fn malformed_payloads_and_parameters_do_not_poison_the_next_valid_block() {
    let mut encoder = Encoder::new().unwrap();
    let mut playout = Playout::new().unwrap();
    for packet in [
        &[][..],
        &[0],
        &[0xff, 0xff],
        &[0xf8, 0],
        &[0xf1, 0, 0],
        &[0; MAX_PACKET_BYTES + 1],
    ] {
        assert!(playout.push(42, packet).is_err());
    }
    assert_eq!(playout.stats().invalid, 6);
    assert_eq!(playout.stats().buffered_packets, 0);
    for rate in [0, u32::MAX] {
        assert!(encoder.push(&[], rate, |_| unreachable!()).is_err());
        assert!(playout.mix(&mut [], rate, 1.0).is_err());
    }
    let mut output = vec![[0.0; 2]; 5 * FRAMES];
    for gain in [f32::NAN, f32::INFINITY, -1.0, f32::MAX] {
        assert!(playout.mix(&mut output, RATE, gain).is_err());
    }
    let bad = [[f32::INFINITY, f32::NAN]; FRAMES];
    encoder
        .push(&bad, RATE, |p| playout.push(42, p).unwrap())
        .unwrap();
    assert!(encoder.push(&bad, 96_000, |_| {}).is_err());
    playout.mix(&mut output, RATE, 1.0).unwrap();
    assert_eq!(playout.stats().decoded, 1);
    assert!(output.as_flattened().iter().all(|x| x.is_finite()));
    assert!(playout.mix(&mut output, 44_100, 1.0).is_err());
}

#[test]
fn large_discontinuity_and_stalled_consumers_keep_only_recent_packets() {
    let packets = packets(4);
    let mut source = source(&packets);
    for i in 4..2000 {
        source.push(i, &packets[0]).unwrap();
        assert!(source.stats().buffered_packets <= 16);
    }
    assert!(source.stats().resyncs > 0);
    let jump = 1_000_000;
    for (i, packet) in packets.iter().enumerate() {
        source.push(jump + i as u32, packet).unwrap();
    }
    source.push(1500, &packets[0]).unwrap();
    let mut output = vec![[0.0; 2]; 4 * FRAMES - FRAMES / 2];
    source.mix(&mut output, RATE, 1.0).unwrap();
    assert_eq!(source.stats().decoded, 4);
    assert_eq!(source.stats().concealed, 0);
    assert_eq!(source.stats().late, 1);
    assert!(amplitude(&output[2 * FRAMES..], RATE, 0, 500.0) > 0.25);
}

#[test]
fn starvation_increases_delay_then_stable_playback_relaxes_it() {
    let mut jitter = Jitter::new();
    let mut seq = 0;
    for target in 3..=8 {
        assert_eq!(jitter.stats().target_packets, target);
        for _ in 0..target {
            jitter.push(seq, &[1]);
            seq += 1;
        }
        assert_eq!(jitter.prime(RATE, 240), 0);
        for _ in 0..target {
            assert!(jitter.pop().is_some());
        }
        assert!(jitter.pop().is_none());
        // A short pause, so the first new packet overlaps one concealment.
        jitter.push(seq, &[2]);
        assert_eq!(jitter.stats().target_packets, (target + 1).min(8));
        assert!(!jitter.running());
        // Do not send a duplicate at the start of the next iteration.
        seq += 1;
        assert_eq!(
            jitter.prime(RATE, RATE as usize),
            (jitter.stats().target_packets - 1) * FRAMES
        );
        assert_eq!(jitter.pop().as_deref(), Some([2].as_slice()));
        for _ in 0..3 {
            assert!(jitter.pop().is_none());
        }
    }
    for _ in 0..8 {
        jitter.push(seq, &[1]);
        seq += 1;
    }
    assert_eq!(jitter.prime(RATE, 240), 0);
    for _ in 0..5000 {
        assert!(jitter.pop().is_some());
        jitter.push(seq, &[1]);
        seq += 1;
    }
    assert_eq!(jitter.stats().target_packets, 3);
}

#[test]
fn feedback_tracks_both_clock_directions_over_ten_minutes() {
    // Advance the sender by the corrected duration of each receiver packet.
    // This isolates the clock controller from codec cost and real timers.
    for skew in [-1500, -200, 200, 1500] {
        let mut jitter = Jitter::new();
        let mut seq = u32::MAX - 1;
        for _ in 0..3 {
            jitter.push(seq, &[1]);
            seq = seq.wrapping_add(1);
        }
        jitter.prime(RATE, 240);
        let mut fraction = 0.5;
        let mut correction_sum = 0_i64;
        for i in 0..60_000 {
            assert!(jitter.pop().is_some());
            let correction = jitter.stats().correction_ppm;
            assert!(correction.abs() <= 5000);
            if i >= 10_000 {
                correction_sum += i64::from(correction);
            }
            fraction += f64::from(1_000_000 + skew) / f64::from(1_000_000 + correction);
            while fraction >= 1.0 {
                jitter.push(seq, &[1]);
                seq = seq.wrapping_add(1);
                fraction -= 1.0;
            }
            assert!((2..=4).contains(&jitter.stats().buffered_packets));
        }
        assert!((correction_sum / 50_000 - i64::from(skew)).abs() < 30);
        assert_eq!(jitter.stats().resyncs, 0);
    }
}

#[test]
fn clock_control_changes_the_actual_number_of_rendered_frames() {
    // Start both runs with three packets to avoid counting startup silence.
    // Then hold different depths and measure the length of 100 decoded packets.
    let packet = packets(1).pop().unwrap();
    let run = |depth: usize| {
        let mut playout = Playout::new().unwrap();
        let mut seq = 0;
        let mut rendered = 0;
        while playout.stats().decoded < 100 {
            let target = if seq == 0 { 3 } else { depth };
            while playout.stats().buffered_packets < target {
                playout.push(seq, &packet).unwrap();
                seq += 1;
            }
            let mut output = [[0.0; 2]; FRAMES / 2];
            playout.mix(&mut output, RATE, 1.0).unwrap();
            rendered += output.len();
            assert!(rendered <= 101 * FRAMES);
        }
        assert_eq!(playout.stats().concealed, 0);
        rendered + playout.render.unwrap().pending.len()
    };
    assert!(run(7) < 100 * FRAMES - 50);
    assert!(run(1) > 100 * FRAMES + 50);
}
