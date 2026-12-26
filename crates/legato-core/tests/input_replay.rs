//! Headless receiver replays. Run the protocol 13 reproducer with
//! `cargo test --locked -p legato-core --test input_replay -- --ignored`.

use std::time::{Duration, Instant};

use legato_core::{Inject, Receiver, ReceiverConfig};
use legato_proto::{Button, Control, Datagram, Point};

#[derive(Debug)]
enum Input {
    Control(Control),
    Datagram(Datagram),
    LocalActivity,
    Disconnect,
}

/// Script in send order. All times and delays are synthetic milliseconds.
#[derive(Default)]
struct Script {
    arrivals: Vec<(u64, Input)>,
    control_tail: u64,
}

impl Script {
    fn arrive(&mut self, mut ms: u64, input: Input) {
        // A stalled frame holds up the rest of the ordered stream.
        if matches!(input, Input::Control(_)) {
            ms = ms.max(self.control_tail);
            self.control_tail = ms;
        }
        self.arrivals.push((ms, input));
    }

    fn reliable(&mut self, sent: u64, delay: u64, msg: Control) {
        self.arrive(sent + delay, Input::Control(msg));
    }

    /// One delay per copy. An empty slice loses the datagram.
    fn motion(&mut self, sent: u64, seq: u32, x: f64, delays: &[u64]) {
        let msg = Datagram::Motion { seq, pos: pos(x) };
        for delay in delays {
            self.arrive(sent + delay, Input::Datagram(msg));
        }
    }

    fn replay(mut self) -> Vec<(u64, Inject)> {
        // Stable sort keeps script order for simultaneous deliveries.
        self.arrivals.sort_by_key(|(ms, _)| *ms);
        let mut receiver = Receiver::new(ReceiverConfig::default());
        let mut trace = Vec::new();
        let mut out = Vec::new();
        let start = Instant::now(); // Only an origin. Never read elapsed wall time.
        for (ms, input) in self.arrivals {
            let now = start + Duration::from_millis(ms);
            // Wake for repeats between arrivals. As in the injection loop, an
            // input arriving exactly at a deadline is handled before tick.
            while let Some(due) = receiver.next_deadline().filter(|due| *due < now) {
                receiver.tick(due, &mut out);
                let due_ms = (due - start).as_millis() as u64;
                trace.extend(out.drain(..).map(|action| (due_ms, action)));
            }
            match input {
                Input::Control(msg) => receiver.control(now, msg, &mut out),
                Input::Datagram(msg) => receiver.datagram(msg, &mut out),
                Input::LocalActivity => receiver.local_activity(&mut out),
                Input::Disconnect => receiver.disconnected(&mut out),
            }
            receiver.tick(now, &mut out);
            trace.extend(out.drain(..).map(|action| (ms, action)));
        }
        trace
    }
}

fn pos(x: f64) -> Point {
    Point::new(x, 10.0)
}

fn enter(seq: u32, x: f64) -> Control {
    Control::Enter { seq, pos: pos(x) }
}

fn moved(x: f64) -> Inject {
    Inject::MoveTo { pos: pos(x) }
}

fn button(down: bool, x: f64) -> Control {
    Control::Button {
        button: Button::Left,
        down,
        pos: pos(x),
    }
}

fn clicked(down: bool, x: f64, clicks: u8) -> Inject {
    Inject::Button {
        button: Button::Left,
        down,
        pos: pos(x),
        clicks,
    }
}

const A: u16 = 0x04;

fn key(down: bool) -> Control {
    Control::Key { usage: A, down }
}

fn typed(down: bool, repeat: bool) -> Inject {
    Inject::Key {
        usage: A,
        down,
        repeat,
    }
}

#[test]
fn motion_survives_loss_reordering_and_duplication_across_wrap() {
    let mut s = Script::default();
    s.reliable(0, 0, enter(u32::MAX - 2, 0.0));
    s.motion(1, u32::MAX - 1, 10.0, &[8]);
    s.motion(2, u32::MAX, 20.0, &[]);
    s.motion(3, 0, 30.0, &[1, 5]);
    s.motion(4, 1, 40.0, &[2]);

    assert_eq!(
        s.replay(),
        [(0, moved(0.0)), (4, moved(30.0)), (6, moved(40.0))]
    );
}

#[test]
fn repeat_starts_at_delivery_and_stops_on_a_release_at_the_deadline() {
    let mut s = Script::default();
    s.reliable(0, 10, enter(10, 0.0));
    s.reliable(1, 0, key(true)); // waits behind Enter
    s.reliable(100, 0, key(true)); // duplicate down must not restart repeat
    s.reliable(576, 0, key(false));
    s.reliable(580, 0, key(false));

    assert_eq!(
        s.replay(),
        [
            (10, moved(0.0)),
            (10, typed(true, false)),
            (510, typed(true, true)),
            (543, typed(true, true)),
            (576, typed(false, false)),
        ]
    );
}

#[test]
fn lost_motion_and_repeated_button_edges_still_give_one_double_click() {
    let mut s = Script::default();
    s.reliable(0, 0, enter(10, 0.0));
    s.motion(1, 11, 80.0, &[]);
    s.reliable(2, 0, button(true, 80.0));
    s.reliable(3, 0, button(true, 80.0));
    s.reliable(4, 0, button(false, 80.0));
    s.reliable(5, 0, button(false, 80.0));
    s.reliable(100, 0, button(true, 80.0));
    s.reliable(101, 0, button(false, 80.0));

    assert_eq!(
        s.replay(),
        [
            (0, moved(0.0)),
            (2, clicked(true, 80.0, 1)),
            (4, clicked(false, 80.0, 1)),
            (100, clicked(true, 80.0, 2)),
            (101, clicked(false, 80.0, 2)),
        ]
    );
}

#[test]
fn ending_a_visit_releases_held_input_once_and_cancels_repeat() {
    for (end, extra) in [
        (Input::Control(Control::Leave), None),
        (Input::Disconnect, None),
        (Input::LocalActivity, Some(Inject::SendYield)),
    ] {
        let ending = format!("{end:?}");
        let mut s = Script::default();
        s.reliable(0, 0, enter(10, 0.0));
        s.reliable(1, 0, key(true));
        s.reliable(2, 0, button(true, 0.0));
        s.motion(3, 11, 40.0, &[0]);
        s.motion(4, 12, 80.0, &[600]); // old visit, after the first repeat was due
        s.arrive(5, end);
        s.reliable(6, 0, key(false));
        s.reliable(7, 0, button(false, 80.0));

        let mut expected = vec![
            (0, moved(0.0)),
            (1, typed(true, false)),
            (2, clicked(true, 0.0, 1)),
            (3, moved(40.0)),
            (5, typed(false, false)),
            (5, clicked(false, 40.0, 1)),
        ];
        expected.extend(extra.map(|action| (5, action)));
        assert_eq!(s.replay(), expected, "ending the visit with {ending}");
    }
}

#[test]
fn handover_releases_the_old_drag_and_only_moves_for_the_new_visit() {
    let mut s = Script::default();
    s.reliable(0, 0, enter(10, 0.0));
    s.reliable(1, 0, button(true, 0.0));
    s.motion(2, 11, 40.0, &[0, 4]);
    s.motion(3, 12, 80.0, &[4]); // arrives during the new drag
    s.reliable(4, 0, enter(13, 20.0));
    s.reliable(5, 0, button(true, 20.0));
    s.motion(6, 14, 30.0, &[2]);
    s.reliable(9, 0, button(false, 30.0));

    assert_eq!(
        s.replay(),
        [
            (0, moved(0.0)),
            (1, clicked(true, 0.0, 1)),
            (2, moved(40.0)),
            (4, clicked(false, 40.0, 1)),
            (4, moved(20.0)),
            (5, clicked(true, 20.0, 1)),
            (8, moved(30.0)),
            (9, clicked(false, 30.0, 1)),
        ]
    );
}

#[test]
#[ignore = "protocol 13 buttons lack a motion sequence, so delayed pre-click motion injects a drag"]
fn delayed_motion_before_a_click_must_not_turn_it_into_a_drag() {
    let mut s = Script::default();
    s.reliable(0, 0, enter(10, 0.0));
    s.motion(1, 11, 40.0, &[3]);
    s.motion(2, 12, 80.0, &[3]);
    s.reliable(3, 0, button(true, 80.0));
    s.reliable(6, 0, button(false, 80.0));

    assert_eq!(
        s.replay(),
        [
            (0, moved(0.0)),
            (3, clicked(true, 80.0, 1)),
            (6, clicked(false, 80.0, 1)),
        ]
    );
}
