//! Scripted virtual milliseconds. Bytes occupy a shared 800 kbit/s link before
//! jitter and loss. Control delivery stays ordered through simulated stalls.
//! Only the link and device clocks are simulated. No desktop or network use.

use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use legato_audio::stream::{Encoder, Playout};
use legato_core::{Inject, Receiver};
use legato_proto::{Button, Control, Datagram, Point, audio, features};

enum Payload {
    Stream(Vec<u8>),
    Datagram(Vec<u8>),
}

#[derive(Default)]
struct Link {
    free_ms: u64,
    stream_ms: u64,
    arrivals: Vec<(u64, Payload)>,
}

impl Link {
    fn occupy(&mut self, now: u64, bytes: usize) {
        self.free_ms = now.max(self.free_ms) + (bytes as u64).div_ceil(100);
    }

    fn datagram(&mut self, now: u64, delay: Option<u64>, bytes: Vec<u8>) {
        self.occupy(now, bytes.len());
        if let Some(delay) = delay {
            self.arrivals
                .push((self.free_ms + delay, Payload::Datagram(bytes)));
        }
    }

    fn control(&mut self, now: u64, delay: u64, msg: Control) {
        let frame = msg.encode(negotiated()).unwrap();
        self.occupy(now, frame.len());
        self.stream_ms = self.stream_ms.max(self.free_ms + delay);
        self.arrivals.push((self.stream_ms, Payload::Stream(frame)));
    }

    fn deliveries(mut self) -> impl Iterator<Item = (u64, Payload)> {
        self.arrivals.sort_by_key(|(at, _)| *at);
        self.arrivals.into_iter()
    }
}

fn negotiated() -> features::Negotiated {
    let offer = postcard::to_stdvec(&features::offer(true)).unwrap();
    features::Negotiated::negotiate(&offer).unwrap()
}

#[test]
fn reordered_motion_never_turns_a_stalled_release_into_an_extra_drag() {
    let mut link = Link::default();
    let pos = |x| Point::new(f64::from(x), 0.);
    let seq = |i| (u32::MAX - 3).wrapping_add(i);
    let motion = |after, i| {
        legato_proto::encode_datagram(&Datagram::Motion {
            visit: 1,
            after: seq(after),
            seq: seq(i),
            pos: pos(i),
        })
    };
    let button = |i, down| Control::Button {
        visit: 1,
        seq: seq(i),
        button: Button::Left,
        down,
        pos: pos(i),
    };
    link.control(
        0,
        1,
        Control::Enter {
            visit: 1,
            seq: seq(0),
            pos: pos(0),
        },
    );
    link.control(
        1,
        1,
        Control::Key {
            usage: 4,
            down: true,
        },
    );
    link.datagram(2, Some(50), motion(0, 1)); // arrives mid-drag
    link.control(4, 20, button(2, true));
    link.datagram(6, Some(15), motion(2, 3));
    link.datagram(8, Some(1), motion(2, 4)); // overtakes press and earlier motion
    link.datagram(9, Some(1), motion(2, 4)); // duplicate
    link.datagram(10, None, motion(2, 5)); // final drag movement lost
    link.occupy(25, 1000); // bulk bytes already ahead of the release
    link.control(26, 25, button(6, false));
    link.datagram(27, Some(1), motion(6, 7)); // overtakes release
    link.control(28, 1, Control::Leave);

    let mut receiver = Receiver::new(Default::default());
    let mut out = Vec::new();
    let start = Instant::now();
    for (ms, payload) in link.deliveries() {
        match payload {
            Payload::Stream(bytes) => {
                let msg = Control::decode(&bytes[4..], negotiated()).unwrap().unwrap();
                receiver.control(start + Duration::from_millis(ms), msg, &mut out);
            }
            Payload::Datagram(bytes) => {
                receiver.datagram(legato_proto::decode_datagram(&bytes).unwrap(), &mut out);
            }
        }
    }
    let movement = |i| Inject::MoveTo { pos: pos(i) };
    let edge = |i, down| Inject::Button {
        button: Button::Left,
        pos: pos(i),
        down,
        clicks: 1,
    };
    let key = |down| Inject::Key {
        usage: 4,
        down,
        repeat: false,
    };
    assert_eq!(
        out,
        [
            movement(0),
            key(true),
            edge(2, true),
            movement(4),
            movement(6),
            edge(6, false),
            movement(7),
            key(false),
        ]
    );
    assert!(!receiver.is_controlled());
    assert!(receiver.next_deadline().is_none());
}

#[test]
fn opus_recovers_from_burst_contention_jitter_and_loss_without_building_latency() {
    let mut link = Link::default();
    let mut encoder = Encoder::new().unwrap();
    let pcm: [[f32; 2]; 480] =
        std::array::from_fn(|i| [(i as f32 * std::f32::consts::TAU / 48.).sin() * 0.3; 2]);
    let stream = NonZeroU64::MIN;
    for i in 0..150u32 {
        let ms = u64::from(i) * 10;
        if i == 40 {
            link.occupy(ms, 20_000); // 200 ms of competing traffic
        }
        let delay = match i {
            20 | 21 | 92 => None,
            35 | 85 => Some(100),
            _ if i % 7 == 4 => Some(16),
            _ => Some(1),
        };
        let header = audio::Header {
            stream,
            seq: (u32::MAX - 50).wrapping_add(i),
        };
        encoder
            .push(&pcm, 48_000, |opus| {
                link.datagram(ms, delay, header.encode(opus).unwrap());
            })
            .unwrap();
    }
    let mut packets = link.deliveries().peekable();
    let mut player = Playout::new().unwrap();
    let mut audible_after_recovery = 0;
    for tick in 0..150 {
        while let Some((_, payload)) = packets.next_if(|(at, _)| *at <= tick * 10) {
            let Payload::Datagram(bytes) = payload else {
                panic!("unexpected control")
            };
            let header = audio::Header::decode(&bytes).unwrap();
            assert_eq!(header.stream, stream);
            player
                .push(header.seq, &bytes[audio::HEADER_LEN..])
                .unwrap();
            assert!(player.stats().buffered_packets <= 16);
        }
        let mut output = [[0.; 2]; 480];
        player.mix(&mut output, 48_000, 1.).unwrap();
        assert!(output.as_flattened().iter().all(|v| v.is_finite()));
        if (55..60).contains(&tick) {
            // The queue must run dry. Don't replay old samples or synthesize
            // unbounded concealment until fresh audio gets through.
            assert_eq!(player.stats().buffered_packets, 0);
            assert!(output.as_flattened().iter().all(|&v| v == 0.));
        }
        if tick >= 110 && output.as_flattened().iter().any(|v| v.abs() > 0.05) {
            audible_after_recovery += 1;
        }
    }
    let stats = player.stats();
    assert!(stats.late > 0 && stats.concealed >= 3, "{stats:?}");
    assert_eq!(stats.invalid, 0);
    assert!(
        stats.decoded > 100 && audible_after_recovery >= 38,
        "{stats:?}"
    );
    assert!(stats.buffered_packets <= 8, "{stats:?}");
}
