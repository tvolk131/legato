use std::assert_matches;
use std::time::{Duration, Instant};

use legato_proto::{Button, Control, Datagram, Point, Scroll};
use proptest::prelude::*;

use super::*;
use crate::keymap::{KeyRemap, usage};
use crate::layout::fixtures::{macbook_16, windows_triple_4k};
use crate::layout::{Align, Layout, MachineId, Side};

const MAC: MachineId = MachineId(1);
const PC: MachineId = MachineId(2);
const A: u16 = 0x04;

/// The user's desk: three 4K monitors at 150%, MacBook centered below the middle one.
fn desk() -> Layout {
    let mut layout = Layout::new(windows_triple_4k());
    assert!(layout.place_next_to_local(MAC, macbook_16(), 1, Side::Below, Align::Center, 0.0));
    layout
}

/// The Mac's view of this desk, crossing straight onto the PC above it.
fn mac_controller() -> Controller {
    let mut layout = Layout::new(macbook_16());
    assert!(layout.place_next_to_local(
        PC,
        windows_triple_4k(),
        0,
        Side::Above,
        Align::Center,
        0.0
    ));
    Controller::new(
        ControllerConfig {
            push_distance: 0.0,
            ..Default::default()
        },
        layout,
    )
}

struct Harness {
    c: Controller,
    now: Instant,
    out: Vec<Action>,
}

impl Harness {
    fn new() -> Self {
        Self::with_config(ControllerConfig::default())
    }

    fn with_config(config: ControllerConfig) -> Self {
        Self {
            c: Controller::new(config, desk()),
            now: Instant::now(),
            out: vec![],
        }
    }

    fn step(&mut self, ms: u64, event: Event) -> Verdict {
        self.now += Duration::from_millis(ms);
        self.c.handle(self.now, event, &mut self.out)
    }

    /// Pushes down against the bottom of the middle monitor at native x.
    fn push_down(&mut self, x: f64, dy: f64) -> Verdict {
        self.step(8, local_at(x, 2159.0, 0.0, dy))
    }

    /// Crosses onto the Mac at native Windows x (1.5 native px per desk unit).
    fn cross_to_mac(&mut self, x: f64) {
        while self.push_down(x, 15.0) == Verdict::Pass {
            assert!(self.out.is_empty());
        }
        assert_eq!(self.c.active_peer(), Some(MAC));
    }

    fn take(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.out)
    }
}

/// The pointer moved by `(dx, dy)` while captured.
fn captured(dx: f64, dy: f64) -> Event {
    Event::CapturedMotion {
        delta: Point::new(dx, dy),
    }
}

/// The local pointer is at `(x, y)`, having tried to move by `(dx, dy)`.
fn local_at(x: f64, y: f64, dx: f64, dy: f64) -> Event {
    Event::LocalMotion {
        pos: Point::new(x, y),
        attempted: Point::new(dx, dy),
    }
}

fn button(button: Button, down: bool) -> Event {
    Event::Button { button, down }
}

fn key(usage: u16, down: bool) -> Event {
    Event::Key { usage, down }
}

fn sent(actions: &[Action]) -> Vec<Control> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Send { msg, .. } => Some(msg.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn pushing_through_the_bottom_edge_enters_the_mac() {
    let mut h = Harness::new();
    // Desk x 1280 is the middle of the middle monitor → Mac x 864.
    // 30 desk units of push = 45 native px; 15 px per event → the third event crosses.
    assert_eq!(h.push_down(1920.0, 15.0), Verdict::Pass);
    assert_eq!(h.push_down(1920.0, 15.0), Verdict::Pass);
    assert_eq!(h.push_down(1920.0, 15.0), Verdict::Swallow);
    let out = h.take();
    assert_eq!(
        out,
        [
            Action::Send {
                to: MAC,
                msg: Control::Enter {
                    visit: 1,
                    seq: 1,
                    pos: Point::new(864.0, 0.5),
                },
            },
            Action::Capture,
        ]
    );
}

#[test]
fn moving_along_the_taskbar_never_crosses() {
    let mut h = Harness::new();
    for i in 0..100 {
        // At the bottom edge but moving sideways, with a tiny downward wobble below the
        // threshold each time, separated by long pauses.
        let v = h.step(300, local_at(1000.0 + i as f64, 2159.0, 20.0, 2.0));
        assert_eq!(v, Verdict::Pass);
    }
    assert_eq!(h.c.active_peer(), None);
}

#[test]
fn slow_separated_pushes_reset() {
    let mut h = Harness::new();
    for _ in 0..10 {
        h.step(400, local_at(1920.0, 2159.0, 0.0, 20.0));
    }
    assert_eq!(h.c.active_peer(), None);
}

#[test]
fn bottom_edges_without_a_neighbour_are_walls() {
    let mut h = Harness::with_config(ControllerConfig {
        push_distance: 0.0,
        ..Default::default()
    });
    // Left monitor, and the parts of the middle monitor beyond the Mac's width.
    for x in [-2000.0, 100.0, 3700.0] {
        let v = h.step(8, local_at(x, 2159.0, 0.0, 50.0));
        assert_eq!(v, Verdict::Pass, "x = {x}");
    }
    assert_eq!(h.c.active_peer(), None);
}

#[test]
fn reconfiguring_displays_preserves_the_remote_pointer_and_clamps_the_return_point() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.step(8, captured(0.0, 150.0));
    h.step(8, button(Button::Left, true));
    let before = h.c.peer_cursor_native(MAC).unwrap();
    h.take();

    // Unplug the side monitors and change the primary monitor's resolution and DPI.
    // The Mac is consequently placed at a different desk offset.
    let mut local = windows_triple_4k();
    local.displays.retain(|d| d.primary);
    local.displays[0].bounds = Rect::new(0.0, 0.0, 1280.0, 720.0);
    local.displays[0].ui_scale = 2.0;
    local.native_per_desk = 2.0;
    let mut layout = Layout::new(local.clone());
    assert!(layout.place_next_to_local(MAC, macbook_16(), 0, Side::Below, Align::Center, 0.0));
    h.c.set_layout(layout, &mut h.out);
    assert_eq!(h.c.peer_cursor_native(MAC), Some(before));
    assert_eq!(
        h.take(),
        [Action::Capture],
        "re-pin locally without ending the drag"
    );

    // Losing the configured anchor must release the peer's held inputs and return to
    // a real local display, even though the original return point no longer exists.
    h.c.set_layout(Layout::new(local.clone()), &mut h.out);
    let out = h.take();
    assert_eq!(sent(&out), [Control::Leave]);
    assert!(out.iter().any(
        |a| matches!(a, Action::Release { warp } if local.displays[0].bounds.contains(*warp))
    ));
    assert_eq!(h.c.active_peer(), None);
    h.step(8, button(Button::Left, false));
    assert!(
        h.take().is_empty(),
        "the release cannot land on another machine"
    );

    // A fresh crossing uses the new edge, not the old 2160-pixel bottom edge.
    let mut layout = Layout::new(local);
    assert!(layout.place_next_to_local(MAC, macbook_16(), 0, Side::Below, Align::Center, 0.0));
    h.c.set_layout(layout, &mut h.out);
    for _ in 0..20 {
        h.step(8, local_at(640.0, 719.0, 0.0, 20.0));
        if h.c.active_peer().is_some() {
            break;
        }
    }
    assert_eq!(h.c.active_peer(), Some(MAC));
}

#[test]
fn the_macs_own_pointer_on_its_shown_display_is_reported_to_the_viewer() {
    let mut c = mac_controller();
    let display = Rect::new(-96.0, -1080.0, 1920.0, 1080.0);
    c.set_shown(Some(Shown {
        peer: PC,
        display,
        id: 7,
        picture: None,
    }));
    let mut now = Instant::now();
    let mut out = vec![];
    let mut motion = |c: &mut Controller, x: f64, y: f64, dy: f64, out: &mut Vec<Action>| {
        now += Duration::from_millis(8);
        c.handle(now, local_at(x, y, 0.0, dy), out)
    };
    // On the shown display: the Mac keeps its pointer, and the PC hears where it is.
    assert_eq!(motion(&mut c, 500.0, -300.0, -3.0, &mut out), Verdict::Pass);
    assert_eq!(motion(&mut c, 520.0, -310.0, -3.0, &mut out), Verdict::Pass);
    assert_eq!(c.active_peer(), None);
    let reported: Vec<(u32, Point)> = out
        .drain(..)
        .map(|a| match a {
            Action::Datagram {
                to: PC,
                msg: Datagram::Pointer { seq, pos },
            } => (seq, pos),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(reported.len(), 2);
    assert!(reported[1].0 > reported[0].0, "newer reports win");
    assert_eq!(reported[1].1, Point::new(520.0, -310.0));
    // Onto the MacBook: the PC hears once more, so it knows the pointer left...
    assert_eq!(motion(&mut c, 500.0, 400.0, 0.0, &mut out), Verdict::Pass);
    assert_matches!(
        std::mem::take(&mut out)[..],
        [Action::Datagram {
            to: PC,
            msg: Datagram::Pointer { pos, .. },
        }] if pos == Point::new(500.0, 400.0),
        "the PC wasn't told the pointer left the display it shows"
    );
    // ...and then, or once it's no longer shown, there's nothing to tell.
    assert_eq!(motion(&mut c, 510.0, 400.0, 0.0, &mut out), Verdict::Pass);
    c.set_shown(None);
    assert_eq!(motion(&mut c, 500.0, -300.0, -3.0, &mut out), Verdict::Pass);
    assert!(out.is_empty(), "{out:?}");
}

/// Backends report positions on their own displays (Windows clamps its hook's). A position
/// on none of them is on a display this machine doesn't share: the Mac's extra display.
#[test]
fn a_mac_cursor_on_its_extra_display_is_not_at_an_edge() {
    // The Mac's view: the PC's monitors above the MacBook. Its extra display (shown on
    // the PC) also sits above the MacBook, but isn't one of the Mac's shared screens.
    let mut c = mac_controller();
    let (mut now, mut out) = (Instant::now(), vec![]);
    // A palm on the trackpad while the cursor is on the extra display, well above the
    // MacBook: the Mac keeps its cursor rather than taking over the PC.
    for (y, dy) in [
        (-400.0, -3.0),
        (-400.0, 2.0),
        (-12.0, -4.0),
        (-1080.0, -6.0),
    ] {
        now += Duration::from_millis(8);
        let v = c.handle(now, local_at(700.0, y, 1.0, dy), &mut out);
        assert_eq!(v, Verdict::Pass, "at y {y}");
    }
    assert_eq!(c.active_peer(), None);
    assert!(out.is_empty(), "{out:?}");
    // Pushing up from the MacBook's own top edge still crosses.
    now += Duration::from_millis(8);
    let v = c.handle(now, local_at(700.0, 0.0, 0.0, -6.0), &mut out);
    assert_eq!(v, Verdict::Swallow);
    assert_eq!(c.active_peer(), Some(PC));
}

#[test]
fn captured_motion_moves_the_mac_cursor_in_its_units() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.take();
    // 30 native Windows px right, 15 down = 20 × 10 desk units = 20 × 10 Mac points.
    h.step(8, captured(30.0, 15.0));
    assert_eq!(
        h.take(),
        [Action::Datagram {
            to: MAC,
            msg: Datagram::Motion {
                visit: 1,
                after: 1,
                seq: 2,
                pos: Point::new(884.0, 10.5),
            },
        }]
    );
}

#[test]
fn cursor_is_clamped_to_the_mac_screen() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.step(8, captured(99999.0, 99999.0));
    let Some(Action::Datagram {
        msg: Datagram::Motion { pos, .. },
        ..
    }) = h.take().pop()
    else {
        panic!("expected motion");
    };
    assert_eq!(pos, Point::new(1727.0, 1116.0));
}

#[test]
fn pushing_up_from_the_mac_returns_to_windows() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.step(8, captured(0.0, 300.0)); // down into the Mac
    h.take();
    // Up to the top edge, then keep pushing until the resistance is overcome.
    let mut actions = vec![];
    for _ in 0..10 {
        h.step(8, captured(0.0, -150.0));
        actions.extend(h.take());
        if h.c.active_peer().is_none() {
            break;
        }
    }
    assert_eq!(h.c.active_peer(), None);
    let warp = released(&actions).expect("released capture");
    assert!(
        (warp.x - 1920.0).abs() < 1e-9,
        "same horizontal position: {warp:?}"
    );
    assert!(
        warp.y > 2150.0 && warp.y < 2160.0,
        "just above the edge: {warp:?}"
    );
    assert!(sent(&actions).contains(&Control::Leave));
}

#[test]
fn touching_the_mac_menu_bar_does_not_cross_back() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    // Reach the top edge and nudge a little: less than the push distance.
    h.step(8, captured(0.0, -10.0));
    h.step(8, captured(0.0, -15.0));
    assert_eq!(h.c.active_peer(), Some(MAC));
}

#[test]
fn keys_follow_the_cursor_and_releases_follow_their_press() {
    let mut h = Harness::new();
    // Shift pressed on Windows, then the cursor moves to the Mac while it's held.
    assert_eq!(h.step(0, key(usage::LEFT_SHIFT, true)), Verdict::Pass);
    h.cross_to_mac(1920.0);
    h.take();
    assert_eq!(h.step(0, key(A, true)), Verdict::Swallow);
    // Windows' auto-repeat is swallowed and not forwarded; the Mac repeats by itself.
    assert_eq!(h.step(30, key(A, true)), Verdict::Swallow);
    assert_eq!(h.step(0, key(A, false)), Verdict::Swallow);
    // Shift was pressed locally, so its release goes to Windows.
    assert_eq!(h.step(0, key(usage::LEFT_SHIFT, false)), Verdict::Pass);
    assert_eq!(
        sent(&h.take()),
        [
            Control::Key {
                usage: A,
                down: true
            },
            Control::Key {
                usage: A,
                down: false
            },
        ]
    );
}

#[test]
fn remap_applies_to_keys_sent_to_the_mac() {
    let mut h = Harness::new();
    h.c.set_remap(MAC, KeyRemap::windows_keyboard_on_mac());
    h.cross_to_mac(1920.0);
    h.take();
    h.step(0, key(usage::LEFT_ALT, true));
    h.step(0, key(usage::LEFT_ALT, false));
    assert_eq!(
        sent(&h.take()),
        [
            Control::Key {
                usage: usage::LEFT_GUI,
                down: true
            },
            Control::Key {
                usage: usage::LEFT_GUI,
                down: false
            },
        ]
    );
}

#[test]
fn a_held_key_releases_as_the_key_it_pressed_when_the_mapping_changes() {
    let mut h = Harness::new();
    let mut to_fn = KeyRemap::identity();
    to_fn.set(usage::RIGHT_CTRL, usage::FN);
    h.c.set_remap(MAC, to_fn);
    h.cross_to_mac(1920.0);
    h.take();
    h.step(0, key(usage::RIGHT_CTRL, true));
    // Settings change while the key is held.
    h.c.set_remap(MAC, KeyRemap::identity());
    h.step(0, key(usage::RIGHT_CTRL, false));
    assert_eq!(
        sent(&h.take()),
        [
            Control::Key {
                usage: usage::FN,
                down: true
            },
            Control::Key {
                usage: usage::FN,
                down: false
            },
        ]
    );
}

#[test]
fn two_keys_mapped_to_one_hold_it_until_both_are_released() {
    for left_first in [true, false] {
        let mut h = Harness::new();
        let mut remap = KeyRemap::identity();
        remap.set(usage::RIGHT_CTRL, usage::LEFT_CTRL);
        h.c.set_remap(MAC, remap);
        h.cross_to_mac(1920.0);
        h.take();
        h.step(0, key(usage::LEFT_CTRL, true));
        h.step(0, key(usage::RIGHT_CTRL, true));
        let (first, second) = if left_first {
            (usage::LEFT_CTRL, usage::RIGHT_CTRL)
        } else {
            (usage::RIGHT_CTRL, usage::LEFT_CTRL)
        };
        assert_eq!(h.step(0, key(first, false)), Verdict::Swallow);
        assert_eq!(
            sent(&h.take()),
            [Control::Key {
                usage: usage::LEFT_CTRL,
                down: true
            }],
            "still held by the other key"
        );
        h.step(0, key(second, false));
        assert_eq!(
            sent(&h.take()),
            [Control::Key {
                usage: usage::LEFT_CTRL,
                down: false
            }]
        );
    }
}

#[test]
fn a_remapped_caps_lock_releases_its_key_after_the_mapping_is_undone() {
    let mut h = Harness::new();
    let mut remap = KeyRemap::identity();
    remap.set(usage::CAPS_LOCK, usage::RIGHT_CTRL);
    h.c.set_remap(MAC, remap);
    h.cross_to_mac(1920.0);
    h.take();
    h.step(0, key(usage::CAPS_LOCK, true));
    h.c.set_remap(MAC, KeyRemap::identity());
    assert_eq!(h.step(0, key(usage::CAPS_LOCK, false)), Verdict::Swallow);
    assert_eq!(
        sent(&h.take()),
        [
            Control::Key {
                usage: usage::RIGHT_CTRL,
                down: true
            },
            Control::Key {
                usage: usage::RIGHT_CTRL,
                down: false
            },
        ]
    );
}

#[test]
fn caps_lock_pressed_here_is_released_here_after_it_is_remapped() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.take();
    assert_eq!(h.step(0, key(usage::CAPS_LOCK, true)), Verdict::Pass);
    let mut remap = KeyRemap::identity();
    remap.set(usage::CAPS_LOCK, usage::RIGHT_CTRL);
    h.c.set_remap(MAC, remap);
    assert_eq!(h.step(0, key(usage::CAPS_LOCK, false)), Verdict::Pass);
    assert_eq!(sent(&h.take()), []);
}

#[test]
fn clicks_carry_the_shared_cursor_position() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.take();
    assert_eq!(h.step(0, button(Button::Left, true)), Verdict::Swallow);
    assert_eq!(
        sent(&h.take()),
        [Control::Button {
            visit: 1,
            seq: 2,
            button: Button::Left,
            down: true,
            pos: Point::new(864.0, 0.5),
        }]
    );
}

#[test]
fn motion_follows_each_reliable_position_across_wrap_and_resume() {
    let mut h = Harness::new();
    h.c.seq = u32::MAX - 3;
    h.c.visit = u32::MAX - 1;
    h.cross_to_mac(1920.0);
    h.step(1, captured(15.0, 0.0));
    h.step(1, button(Button::Left, true));
    h.step(1, captured(15.0, 0.0));
    h.step(1, button(Button::Left, false));
    h.step(1, captured(15.0, 0.0));
    h.step(1, Event::Scroll(Scroll::Wheel { x: 0.0, y: 120.0 }));
    h.step(1, captured(15.0, 0.0));
    h.step(1, Event::PeerYield(MAC));
    h.step(1, captured(15.0, 0.0));
    let mut positions = vec![];
    for action in h.take() {
        match action {
            Action::Send {
                msg:
                    Control::Enter { visit, seq, .. }
                    | Control::Button { visit, seq, .. }
                    | Control::Scroll { visit, seq, .. },
                ..
            } => positions.push((visit, seq, None)),
            Action::Datagram {
                msg: Datagram::Motion {
                    visit, seq, after, ..
                },
                ..
            } => positions.push((visit, seq, Some(after))),
            Action::Capture => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    let max = u32::MAX;
    assert_eq!(
        positions,
        [
            (max, max - 2, None),
            (max, max - 1, Some(max - 2)),
            (max, max, None),
            (max, 0, Some(max)),
            (max, 1, None),
            (max, 2, Some(1)),
            (max, 3, None),
            (max, 4, Some(3)),
            (0, 5, None),
            (0, 6, Some(5)),
        ]
    );
}

#[test]
fn no_switching_while_a_button_is_held() {
    let mut h = Harness::with_config(ControllerConfig {
        push_distance: 0.0,
        ..Default::default()
    });
    h.step(0, button(Button::Left, true));
    assert_eq!(h.push_down(1920.0, 50.0), Verdict::Pass);
    assert_eq!(h.c.active_peer(), None);
    h.step(0, button(Button::Left, false));
    assert_eq!(h.push_down(1920.0, 50.0), Verdict::Swallow);
}

#[test]
fn carried_files_cross_with_the_button_held_and_drop_on_release() {
    let mut h = Harness::with_config(ControllerConfig {
        push_distance: 0.0,
        ..Default::default()
    });
    let files = vec![std::path::PathBuf::from("C:/Users/me/report.pdf")];
    assert_eq!(h.c.neighbor_at_edge(Point::new(1920.0, 2159.0)), Some(MAC));
    assert_eq!(h.c.neighbor_at_edge(Point::new(100.0, 2159.0)), None);
    // Left button down on a file, drag starts, the backend spots the files.
    assert_eq!(h.step(0, button(Button::Left, true)), Verdict::Pass);
    h.step(0, Event::Carrying(Some(files.clone())));
    assert_eq!(
        h.push_down(1920.0, 10.0),
        Verdict::Swallow,
        "crosses despite the held button"
    );
    h.step(8, captured(30.0, 300.0));
    h.take();
    // Releasing on the Mac drops the files there; Windows still sees its own release.
    assert_eq!(h.step(0, button(Button::Left, false)), Verdict::Pass);
    assert_eq!(h.take(), [Action::Drop { to: MAC, files }]);
    assert!(!h.c.is_carrying());
}

#[test]
fn releasing_carried_files_back_home_drops_nothing() {
    let mut h = Harness::new();
    h.step(0, button(Button::Left, true));
    h.step(0, Event::Carrying(Some(vec!["a".into()])));
    h.step(0, button(Button::Left, false));
    assert!(h.take().is_empty());
    assert!(!h.c.is_carrying());
}

/// The Mac's own pointer is at `(x, y)` (its native coordinates), as it reports.
fn mac_pointer(seq: u32, x: f64, y: f64) -> Event {
    Event::PeerPointer {
        peer: MAC,
        seq,
        pos: Point::new(x, y),
    }
}

/// Where the last release in `actions` puts the local cursor.
fn released(actions: &[Action]) -> Option<Point> {
    actions.iter().rev().find_map(|a| match a {
        Action::Release { warp } => Some(*warp),
        _ => None,
    })
}

fn entered_at(actions: &[Action]) -> Option<Point> {
    sent(actions).into_iter().find_map(|m| match m {
        Control::Enter { pos, .. } => Some(pos),
        _ => None,
    })
}

#[test]
fn a_yield_parks_the_pointer_on_the_mac() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.step(0, key(A, true));
    h.step(8, captured(300.0, 300.0));
    h.take();
    h.step(0, Event::PeerYield(MAC));
    // The Mac's own trackpad has it: nothing goes back to Windows, and nothing is sent
    // (the Mac already let go of everything).
    assert_eq!(h.c.active_peer(), Some(MAC), "still over there, parked");
    assert!(h.take().is_empty());
    // The held key's release is swallowed and goes nowhere, and doesn't take over.
    assert_eq!(h.step(0, key(A, false)), Verdict::Swallow);
    assert!(h.take().is_empty());
}

#[test]
fn parked_it_carries_on_from_where_the_macs_own_trackpad_left_the_pointer() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.take();
    h.step(0, Event::PeerYield(MAC));
    // The Mac's trackpad moves its pointer around its own screen.
    h.step(8, mac_pointer(1, 400.0, 300.0));
    h.step(8, mac_pointer(2, 500.0, 600.0));
    // An old report arriving late changes nothing.
    h.step(8, mac_pointer(1, 50.0, 50.0));
    assert!(h.take().is_empty());
    // Windows' mouse moves: it takes the pointer back from there, no jump.
    h.step(8, captured(15.0, 0.0));
    let out = h.take();
    assert_eq!(entered_at(&out), Some(Point::new(500.0, 600.0)), "{out:?}");
    assert!(
        out.iter().any(|a| matches!(
            a,
            Action::Datagram {
                msg: Datagram::Motion { pos, .. },
                ..
            } if (pos.x - 510.0).abs() < 0.01 && pos.y == 600.0
        )),
        "and moves on from there: {out:?}"
    );
}

#[test]
fn parked_a_key_or_click_takes_the_pointer_back_first() {
    for event in [
        key(A, true),
        button(Button::Left, true),
        Event::Scroll(Scroll::Wheel { x: 0.0, y: -120.0 }),
    ] {
        let mut h = Harness::new();
        h.cross_to_mac(1920.0);
        h.step(0, Event::PeerYield(MAC));
        h.step(8, mac_pointer(1, 700.0, 200.0));
        h.take();
        assert_eq!(h.step(8, event.clone()), Verdict::Swallow);
        let out = sent(&h.take());
        assert_matches!(
            out.first(),
            Some(Control::Enter { pos, .. }) if *pos == Point::new(700.0, 200.0),
            "{event:?}: {out:?}"
        );
        assert_eq!(out.len(), 2, "then the input itself: {out:?}");
    }
}

#[test]
fn parked_the_macs_pointer_coming_across_brings_it_back_here() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.step(0, Event::PeerYield(MAC));
    h.take();
    // The Mac's trackpad pushes up onto Windows: it sends Enter.
    h.step(8, Event::PeerEntered { peer: MAC, seq: 1 });
    assert_eq!(h.c.active_peer(), None);
    assert_eq!(
        h.take(),
        [Action::Unpark],
        "shown where the Mac put it, not warped"
    );
}

#[test]
fn losing_the_mac_while_parked_brings_the_cursor_home() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.step(0, Event::PeerYield(MAC));
    h.take();
    h.step(8, Event::PeerLost(MAC));
    assert_eq!(h.c.active_peer(), None);
    assert!(h.take().contains(&Action::Release {
        warp: Point::new(1920.0, 2159.0)
    }));
}

#[test]
fn after_taking_over_this_machine_reports_its_own_pointer_to_the_one_it_took_over_from() {
    let mut h = Harness::new();
    // The Mac drove Windows, and Windows' own mouse took over.
    h.step(0, Event::YieldedTo(MAC));
    h.step(8, local_at(1000.0, 700.0, 5.0, 0.0));
    let out = h.take();
    assert_matches!(
        out.as_slice(),
        [Action::Datagram {
            to: MAC,
            msg: Datagram::Pointer { pos, .. }
        }] if *pos == Point::new(1000.0, 700.0)
    );
    // Once the Mac drives Windows again it knows where the pointer is.
    h.step(0, Event::PeerEntered { peer: MAC, seq: 1 });
    h.step(8, local_at(1010.0, 700.0, 5.0, 0.0));
    assert!(h.take().is_empty());
}

#[test]
fn a_report_of_the_macs_pointer_on_its_own_screen_parks_this_machine() {
    let mut h = Harness::new();
    h.step(8, local_at(1000.0, 700.0, 1.0, 0.0));
    // The Mac's own trackpad has the pointer, on the MacBook.
    h.step(8, mac_pointer(1, 300.0, 400.0));
    assert_eq!(h.c.active_peer(), Some(MAC));
    assert_eq!(
        h.take(),
        [Action::Capture],
        "hidden: there's one pointer, over there"
    );
    h.step(8, captured(0.0, 3.0));
    assert_eq!(entered_at(&h.take()), Some(Point::new(300.0, 400.0)));
    // Reports from nowhere on the Mac's screens (out of date) are ignored.
    let mut h = Harness::new();
    h.step(8, mac_pointer(1, -5000.0, 400.0));
    assert!(h.take().is_empty());
    assert_eq!(h.c.active_peer(), None);
}

#[test]
fn the_macs_pointer_on_its_extra_display_shows_on_the_portal() {
    let mut h = with_portal();
    // Not parked: the cursor here just shows where the Mac's pointer is on the picture.
    h.step(
        8,
        mac_pointer(1, EXTRA.x + EXTRA.width / 2.0, EXTRA.y + EXTRA.height / 4.0),
    );
    assert_eq!(
        h.take(),
        [Action::ShowOnPortal {
            at: Point::new(0.5, 0.25)
        }]
    );
    assert_eq!(h.c.active_peer(), None);
    // Then off it, onto the MacBook: the pointer left this machine's screen, so its
    // cursor hides, and this machine's mouse carries on from there.
    h.step(8, mac_pointer(2, 300.0, 400.0));
    assert_eq!(h.take(), [Action::Capture]);
    h.step(8, captured(0.0, 3.0));
    assert_eq!(entered_at(&h.take()), Some(Point::new(300.0, 400.0)));
    // Parked on the Mac, its pointer moving onto the extra display brings it here.
    let mut h = with_portal();
    h.cross_to_mac(1920.0);
    h.step(0, Event::PeerYield(MAC));
    h.step(8, mac_pointer(1, 300.0, 400.0));
    h.take();
    h.step(8, mac_pointer(2, EXTRA.x, EXTRA.y + EXTRA.height / 2.0));
    assert_eq!(h.c.active_peer(), None);
    assert_eq!(
        h.take(),
        [
            Action::Unpark,
            Action::ShowOnPortal {
                at: Point::new(0.0, 0.5)
            }
        ]
    );
}

#[test]
fn losing_the_peer_releases_capture_without_messages() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.take();
    h.step(0, Event::PeerLost(MAC));
    assert_eq!(
        h.take(),
        [Action::Release {
            warp: Point::new(1920.0, 2159.0)
        }]
    );
}

#[test]
fn scroll_is_forwarded_only_while_remote() {
    let mut h = Harness::new();
    let wheel = Scroll::Wheel { x: 0.0, y: -120.0 };
    assert_eq!(h.step(0, Event::Scroll(wheel)), Verdict::Pass);
    h.cross_to_mac(1920.0);
    h.take();
    assert_eq!(h.step(0, Event::Scroll(wheel)), Verdict::Swallow);
    assert_eq!(
        sent(&h.take()),
        [Control::Scroll {
            visit: 1,
            seq: 2,
            scroll: wheel,
            pos: Point::new(864.0, 0.5)
        }]
    );
}

#[test]
fn motion_seq_increases_across_visits() {
    let mut h = Harness::new();
    let mut seqs = vec![];
    for _ in 0..2 {
        h.cross_to_mac(1920.0);
        h.step(8, captured(3.0, 3.0));
        h.step(0, Event::PeerYield(MAC));
        for a in h.take() {
            match a {
                Action::Send {
                    msg: Control::Enter { seq, .. },
                    ..
                } => seqs.push(seq),
                Action::Datagram {
                    msg: Datagram::Motion { seq, .. },
                    ..
                } => seqs.push(seq),
                _ => {}
            }
        }
    }
    assert!(seqs.array_windows().all(|[a, b]| b > a), "{seqs:?}");
}

#[derive(Debug, Clone)]
enum Op {
    PushDown(f64),
    Move(f64, f64),
    Key(u16, bool),
    Button(bool),
    Yield,
    Lost,
    Wait(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0.0..60.0).prop_map(Op::PushDown),
        (-400.0..400.0, -400.0..400.0).prop_map(|(x, y)| Op::Move(x, y)),
        (
            prop::sample::select(vec![A, 0x05, usage::LEFT_SHIFT, usage::LEFT_ALT]),
            any::<bool>()
        )
            .prop_map(|(k, d)| Op::Key(k, d)),
        any::<bool>().prop_map(Op::Button),
        Just(Op::Yield),
        Just(Op::Lost),
        (0u64..500).prop_map(Op::Wait),
    ]
}

proptest! {
    /// Whatever happens, every key or button the Mac was told to press is released by the
    /// time control is back on Windows, and Windows never sees a release it didn't see the
    /// press for.
    #[test]
    fn no_stuck_keys_or_buttons(ops in proptest::collection::vec(op(), 0..200)) {
        let mut h = Harness::new();
        let mut local_down: std::collections::HashSet<u16> = Default::default();
        let mut remote_down: std::collections::HashSet<u16> = Default::default();
        let mut remote_button = false;
        // What the user is physically holding; impossible sequences are skipped.
        let mut physical_keys: std::collections::HashSet<u16> = Default::default();
        let mut physical_button = false;
        for op in ops {
            match op {
                Op::Key(k, false) if !physical_keys.contains(&k) => continue,
                Op::Key(k, true) => { physical_keys.insert(k); }
                Op::Key(k, false) => { physical_keys.remove(&k); }
                Op::Button(down) if down == physical_button => continue,
                Op::Button(down) => physical_button = down,
                _ => {}
            }
            let verdict = match op {
                Op::PushDown(dy) => h.push_down(1920.0, dy),
                Op::Move(x, y) if h.c.active_peer().is_some() => {
                    h.step(8, captured(x, y))
                }
                Op::Move(..) => Verdict::Pass,
                Op::Key(k, down) => {
                    let v = h.step(1, key(k, down));
                    if v == Verdict::Pass {
                        if down {
                            local_down.insert(k);
                        } else {
                            prop_assert!(local_down.remove(&k), "local release without press: {k:#x}");
                        }
                    }
                    v
                }
                Op::Button(down) => h.step(1, button(Button::Left, down)),
                Op::Yield => h.step(1, Event::PeerYield(MAC)),
                Op::Lost => h.step(1, Event::PeerLost(MAC)),
                Op::Wait(ms) => {
                    h.now += Duration::from_millis(ms);
                    Verdict::Pass
                }
            };
            let _ = verdict;
            for a in h.take() {
                if let Action::Send { msg, .. } = a {
                    match msg {
                        Control::Key { usage, down: true } => { remote_down.insert(usage); }
                        Control::Key { usage, down: false } => { remote_down.remove(&usage); }
                        Control::Button { down, .. } => remote_button = down,
                        // The Mac releases everything on Leave (and on disconnect).
                        Control::Leave => { remote_down.clear(); remote_button = false; }
                        _ => {}
                    }
                }
            }
            if matches!(op, Op::Lost) {
                remote_down.clear();
                remote_button = false;
            }
            if h.c.active_peer().is_none() {
                prop_assert!(remote_down.is_empty(), "stuck on Mac: {remote_down:?}");
                prop_assert!(!remote_button, "button stuck on Mac");
            }
        }
    }

    /// The shared cursor never leaves the Mac's screen while it's there.
    #[test]
    fn remote_cursor_stays_on_the_mac(moves in proptest::collection::vec((-3000.0..3000.0f64, -3000.0..3000.0f64), 1..100)) {
        let mut h = Harness::new();
        h.cross_to_mac(1920.0);
        for (x, y) in moves {
            h.step(8, captured(x, y));
            for a in h.take() {
                if let Action::Datagram { msg: Datagram::Motion { pos, .. }, .. } = a {
                    prop_assert!((0.0..1728.0).contains(&pos.x) && (0.0..1117.0).contains(&pos.y), "{pos:?}");
                }
            }
            if h.c.active_peer().is_none() {
                break;
            }
        }
    }
}

/// The Mac's extra display, 1920×1080 points to the left of its built-in one.
const EXTRA: Rect = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);

/// The pointer over the portal's picture at `at`, the window being on the left monitor.
fn portal_at(at: Point) -> Event {
    Event::PortalMotion {
        at,
        pos: Point::new(-1920.0, 1080.0),
        attempted: Point::new(0.0, 0.0),
    }
}

fn with_portal_at(remote: Rect) -> Harness {
    let mut h = Harness::new();
    let mut out = vec![];
    h.c.set_portal(
        Some(Portal {
            peer: MAC,
            remote,
            window: 42,
        }),
        &mut out,
    );
    assert!(out.is_empty());
    h
}

fn with_portal() -> Harness {
    with_portal_at(EXTRA)
}

#[test]
fn the_portal_places_the_mac_cursor_absolutely_and_leaves_the_local_one_alone() {
    let mut h = with_portal();
    let v = h.step(8, portal_at(Point::new(0.5, 0.25)));
    assert_eq!(v, Verdict::Pass, "the local cursor keeps moving");
    let out = h.take();
    assert_matches!(
        &out[..],
        [Action::Send { to: MAC, msg: Control::Enter { pos, .. } }]
            if *pos == Point::new(-960.0, 270.0)
    );
    assert!(!out.contains(&Action::Capture));
    assert_eq!(h.c.active_peer(), Some(MAC));

    h.step(8, portal_at(Point::new(1.0, 1.0)));
    let out = h.take();
    assert_matches!(
        &out[..],
        [Action::Datagram { to: MAC, msg: Datagram::Motion { pos, .. } }]
            if *pos == Point::new(-1.0, 1079.0),
        "clamped inside the display: {out:?}"
    );
}

#[test]
fn input_over_the_portal_goes_to_the_mac_and_leaving_ends_it() {
    let mut h = with_portal();
    h.step(8, portal_at(Point::new(0.1, 0.1)));
    h.take();
    let v = h.step(0, button(Button::Left, true));
    assert_eq!(v, Verdict::Swallow);
    assert_matches!(
        &sent(&h.take())[..],
        [Control::Button { button: Button::Left, down: true, pos, .. }] if *pos == Point::new(-1728.0, 108.0)
    );
    h.step(0, button(Button::Left, false));
    let v = h.step(0, key(A, true));
    assert_eq!(v, Verdict::Swallow);
    h.take();

    // Off the picture (not dragging): the Mac is told, and this machine gets its input
    // back.
    let v = h.step(8, local_at(100.0, 100.0, -5.0, 0.0));
    assert_eq!(v, Verdict::Pass);
    assert_eq!(sent(&h.take()), [Control::Leave]);
    assert_eq!(h.c.active_peer(), None);
    // What was pressed over the portal was released by the Mac; the releases go nowhere.
    let v = h.step(0, key(A, false));
    assert_eq!(v, Verdict::Swallow);
    assert!(h.take().is_empty());
    let v = h.step(0, key(A, true));
    assert_eq!(v, Verdict::Pass, "new keys are local");
}

#[test]
fn closing_the_portal_or_losing_the_mac_ends_it() {
    let mut h = with_portal();
    h.step(8, portal_at(Point::new(0.5, 0.5)));
    h.take();
    let mut out = vec![];
    h.c.set_portal(None, &mut out);
    assert_eq!(sent(&out), [Control::Leave]);
    assert_eq!(h.c.active_peer(), None);
    assert_eq!(h.step(8, portal_at(Point::new(0.5, 0.5))), Verdict::Pass);
    assert!(h.take().is_empty(), "no portal, nothing sent");

    let mut h = with_portal();
    h.step(8, portal_at(Point::new(0.5, 0.5)));
    h.take();
    h.step(0, Event::PeerLost(MAC));
    assert!(h.take().is_empty(), "no Release: nothing was captured");
    assert_eq!(h.c.active_peer(), None);
}

#[test]
fn touching_the_mac_hands_it_back_until_the_pointer_moves_over_the_portal_again() {
    let mut h = with_portal();
    h.step(8, portal_at(Point::new(0.5, 0.5)));
    h.take();
    h.step(0, Event::PeerYield(MAC));
    assert_eq!(sent(&h.take()), [Control::Leave]);
    assert_eq!(h.c.active_peer(), None);
    h.step(8, portal_at(Point::new(0.5, 0.6)));
    assert_matches!(&sent(&h.take())[..], [Control::Enter { .. }]);
}

#[test]
fn the_portal_is_ignored_when_this_machine_may_not_drive_the_mac() {
    let mut h = with_portal();
    let mut out = vec![];
    h.c.set_layout(Layout::new(windows_triple_4k()), &mut out);
    assert_eq!(h.step(8, portal_at(Point::new(0.5, 0.5))), Verdict::Pass);
    assert!(h.take().is_empty());
    assert_eq!(h.c.active_peer(), None);
}

#[test]
fn pictures_are_letterboxed_and_centred() {
    // A 16:9 picture in a square window: bars above and below.
    assert_eq!(
        fit_picture((1920.0, 1080.0), Rect::new(100.0, 0.0, 1600.0, 1600.0)),
        Rect::new(100.0, 350.0, 1600.0, 900.0)
    );
    // In a wide window: bars at the sides.
    assert_eq!(
        fit_picture((1600.0, 900.0), Rect::new(0.0, 0.0, 3200.0, 900.0)),
        Rect::new(800.0, 0.0, 1600.0, 900.0)
    );
}

#[test]
fn dragging_off_the_portal_carries_on_on_the_mac() {
    let mut h = with_portal();
    // Near the right edge of the extra display, which is left of the MacBook's screen.
    h.step(8, portal_at(Point::new(0.99, 0.5)));
    h.step(0, button(Button::Left, true));
    h.take();
    // The pointer leaves the portal window while the button is held.
    let v = h.step(8, local_at(-1000.0, 1080.0, 20.0, 0.0));
    assert_eq!(v, Verdict::Swallow);
    let out = h.take();
    assert!(out.contains(&Action::Capture), "{out:?}");
    assert!(
        !sent(&out).contains(&Control::Leave),
        "the Mac keeps the drag"
    );
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Datagram { to: MAC, msg: Datagram::Motion { pos, .. } } if (0.0..1.0).contains(&pos.x))),
        "the Mac cursor continues at the MacBook's left edge: {out:?}"
    );
    assert_eq!(h.c.active_peer(), Some(MAC));
    // Letting go drops it on the MacBook's screen.
    let v = h.step(0, button(Button::Left, false));
    assert_eq!(v, Verdict::Swallow);
    assert_matches!(
        &sent(&h.take())[..],
        [Control::Button {
            button: Button::Left,
            down: false,
            ..
        }]
    );
}

#[test]
fn dragging_off_an_edge_without_a_mac_display_does_not_jump_to_the_macbook() {
    let above = Rect::new(-96.0, -1080.0, 1920.0, 1080.0);
    for at in [
        Point::new(0.5, 0.0),
        Point::new(0.0, 0.5),
        Point::new(1.0, 0.5),
        // The extra display is wider than the MacBook: no screen below this corner.
        Point::new(0.01, 1.0),
    ] {
        let mut h = with_portal_at(above);
        h.step(8, portal_at(at));
        h.step(0, button(Button::Left, true));
        h.take();
        for _ in 0..20 {
            assert_eq!(
                h.step(8, local_at(1920.0, 0.0, 0.0, -15.0)),
                Verdict::Swallow
            );
            assert!(
                h.take().is_empty(),
                "must neither capture nor send a jump at {at:?}"
            );
        }
        assert_matches!(h.c.state, State::Portal { peer: MAC, .. });
        // Returning to the picture continues the same drag, without a new Enter.
        h.step(8, portal_at(Point::new(0.5, 0.5)));
        assert!(sent(&h.take()).is_empty());
        assert_eq!(h.step(0, button(Button::Left, false)), Verdict::Swallow);
        assert_matches!(
            sent(&h.take()).as_slice(),
            [Control::Button {
                button: Button::Left,
                down: false,
                ..
            }]
        );
    }
}

#[test]
fn dragging_down_from_the_extra_display_crosses_to_the_macbook_and_back() {
    let mut h = with_portal_at(Rect::new(-96.0, -1080.0, 1920.0, 1080.0));
    h.step(8, portal_at(Point::new(0.5, 0.99)));
    h.step(0, button(Button::Left, true));
    h.take();
    assert_eq!(
        h.step(8, local_at(1920.0, 2160.0, 0.0, 20.0)),
        Verdict::Swallow
    );
    let out = h.take();
    assert!(out.contains(&Action::Capture));
    assert!(!sent(&out).contains(&Control::Leave));
    assert!(out.iter().any(|a| matches!(
        a,
        Action::Datagram {
            msg: Datagram::Motion { visit: 1, after: 2, seq: 3, pos },
            ..
        } if pos.x == 864.0 && (0.0..1.0).contains(&pos.y)
    )));
    h.step(8, captured(0.0, -15.0));
    let out = h.take();
    assert!(out.iter().any(|a| matches!(
        a,
        Action::Datagram {
            msg: Datagram::Motion {
                visit: 1,
                after: 2,
                seq: 4,
                ..
            },
            ..
        }
    )));
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::EnterPortal { at } if at.y > 0.98))
    );
    assert_eq!(h.step(0, button(Button::Left, false)), Verdict::Swallow);
    assert_matches!(
        sent(&h.take()).as_slice(),
        [Control::Button {
            visit: 1,
            seq: 5,
            button: Button::Left,
            down: false,
            ..
        }]
    );
}

#[test]
fn moving_onto_the_extra_display_from_the_macbook_enters_the_portal() {
    let mut h = with_portal();
    h.cross_to_mac(1920.0);
    h.step(0, button(Button::Left, true));
    h.take();
    // Far enough left to leave the MacBook's screen for the extra display beside it.
    h.step(8, captured(-1500.0, 0.0));
    let out = h.take();
    let at = out.iter().find_map(|a| match a {
        Action::EnterPortal { at } => Some(*at),
        _ => None,
    });
    let at = at.unwrap_or_else(|| panic!("no EnterPortal in {out:?}"));
    assert!((0.9..1.0).contains(&at.x), "near its right edge: {at:?}");
    assert!(!sent(&out).contains(&Control::Leave));
    assert_eq!(h.c.active_peer(), Some(MAC));
    // The drag is still the Mac's.
    assert_eq!(h.step(0, button(Button::Left, false)), Verdict::Swallow);
}

#[test]
fn pushing_past_a_full_screen_portal_crosses_only_to_an_adjacent_mac_display() {
    for (remote, should_cross) in [
        (Rect::new(-96.0, -1080.0, 1920.0, 1080.0), true),
        // The PC's layout still puts the Mac below it, but the extra display is
        // beside the MacBook: leaving its bottom must not teleport to the right.
        (EXTRA, false),
    ] {
        let mut h = with_portal_at(remote);
        let at_bottom = |dy| Event::PortalMotion {
            at: Point::new(0.5, 1.0),
            pos: Point::new(1920.0, 2159.0),
            attempted: Point::new(0.0, dy),
        };
        h.step(8, at_bottom(0.0));
        h.take();
        let mut crossed = false;
        for _ in 0..20 {
            if h.step(8, at_bottom(15.0)) == Verdict::Swallow {
                crossed = true;
                break;
            }
        }
        assert_eq!(crossed, should_cross, "{remote:?}");
        let out = h.take();
        assert_eq!(out.contains(&Action::Capture), should_cross);
        assert!(!sent(&out).contains(&Control::Leave), "still the same Mac");
        assert_eq!(h.c.active_peer(), Some(MAC));
    }
}

#[test]
fn caps_lock_stays_on_the_machine_its_pressed_on() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.take();
    // Driving the Mac: Caps Lock toggles this machine, and the shared state carries it
    // over, so it isn't sent as a key (which would toggle the Mac twice).
    assert_eq!(h.step(0, key(usage::CAPS_LOCK, true)), Verdict::Pass);
    assert_eq!(h.step(15, key(usage::CAPS_LOCK, true)), Verdict::Pass);
    assert_eq!(h.step(30, key(usage::CAPS_LOCK, false)), Verdict::Pass);
    assert_eq!(h.take(), [Action::CapsPress { native: true }]);
    assert_eq!(
        h.c.active_peer(),
        Some(MAC),
        "and it doesn't take the pointer back"
    );
    // Remapped to another key on the Mac, it's that key.
    let mut remap = KeyRemap::identity();
    remap.set(usage::CAPS_LOCK, usage::LEFT_CTRL);
    h.c.set_remap(MAC, remap);
    assert_eq!(h.step(0, key(usage::CAPS_LOCK, true)), Verdict::Swallow);
    assert_eq!(
        sent(&h.take()),
        [Control::Key {
            usage: usage::LEFT_CTRL,
            down: true
        }]
    );
}

#[test]
fn caps_lock_is_published_once_before_typing_and_remaps_do_not_double_toggle() {
    let mut h = Harness::new();
    h.step(0, key(usage::CAPS_LOCK, true));
    h.step(0, key(usage::CAPS_LOCK, false));
    assert_eq!(h.take(), [Action::CapsPress { native: true }]);
    h.cross_to_mac(1920.0);
    h.take();
    let mut remap = KeyRemap::identity();
    remap.set(usage::CAPS_LOCK, usage::LEFT_CTRL);
    remap.set(usage::RIGHT_CTRL, usage::CAPS_LOCK);
    h.c.set_remap(MAC, remap);
    h.step(0, key(usage::CAPS_LOCK, true));
    h.step(0, key(usage::CAPS_LOCK, false));
    assert!(matches!(
        h.take().as_slice(),
        [
            Action::CheckCapsLock,
            Action::Send {
                msg: Control::Key {
                    usage: usage::LEFT_CTRL,
                    down: true
                },
                ..
            },
            Action::Send {
                msg: Control::Key {
                    usage: usage::LEFT_CTRL,
                    down: false
                },
                ..
            }
        ]
    ));
    for down in [true, true, false] {
        assert_eq!(h.step(0, key(usage::RIGHT_CTRL, down)), Verdict::Swallow);
    }
    h.step(0, key(4, true));
    assert_eq!(
        h.take(),
        [
            Action::CapsPress { native: false },
            Action::Send {
                to: MAC,
                msg: Control::Key {
                    usage: 4,
                    down: true
                }
            }
        ]
    );
}

/// Where `actions` report this machine's pointer to `to`.
fn reported_to(actions: &[Action], to: MachineId) -> Vec<Point> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Datagram {
                to: t,
                msg: Datagram::Pointer { pos, .. },
            } if *t == to => Some(*pos),
            _ => None,
        })
        .collect()
}

#[test]
fn coming_home_from_the_mac_tells_it_where_the_pointer_went() {
    let mut h = Harness::new();
    h.cross_to_mac(1920.0);
    h.step(8, captured(0.0, 300.0));
    h.take();
    let mut actions = vec![];
    while h.c.active_peer().is_some() {
        h.step(8, captured(0.0, -150.0));
        actions.extend(h.take());
    }
    let warp = released(&actions).unwrap();
    // Right away, so the Mac parks, and then as this machine's own mouse moves it: the
    // Mac's trackpad carries on from here, not from where this machine left its pointer.
    assert_eq!(reported_to(&actions, MAC), [warp]);
    h.step(8, local_at(-2000.0, 700.0, -3.0, 0.0));
    assert_eq!(reported_to(&h.take(), MAC), [Point::new(-2000.0, 700.0)]);
    // Until the Mac comes across again: then it knows.
    h.step(0, Event::PeerEntered { peer: MAC, seq: 50 });
    h.take();
    h.step(8, local_at(-2100.0, 700.0, -3.0, 0.0));
    assert!(reported_to(&h.take(), MAC).is_empty());
}

#[test]
fn a_quick_return_does_not_report_the_pre_crossing_position_after_the_warp() {
    let mut h = Harness::with_config(ControllerConfig {
        push_distance: 0.0,
        ..Default::default()
    });
    h.step(0, Event::YieldedTo(MAC));
    h.step(1, local_at(1920.0, 2158.0, 0.0, 1.0));
    h.take();
    // The crossing movement falls within the report throttle interval.
    h.step(1, local_at(1920.0, 2159.0, 0.0, 10.0));
    h.step(1, captured(30.0, -30.0));
    let actions = h.take();
    let warp = released(&actions).unwrap();
    assert_ne!(warp, Point::new(1920.0, 2159.0));
    assert_eq!(reported_to(&actions, MAC), [warp]);
    h.c.tick(h.now + REPORT_EVERY, &mut h.out);
    assert!(h.take().is_empty());
}

#[test]
fn reports_to_the_machine_taken_over_from_keep_pace_and_end_with_the_latest() {
    let mut h = Harness::new();
    h.step(0, Event::YieldedTo(MAC));
    // A 1000 Hz mouse: a move every millisecond, for 40 ms.
    let mut reports = vec![];
    for i in 0..40 {
        h.step(1, local_at(-2000.0 + f64::from(i), 700.0, 1.0, 0.0));
        reports.extend(reported_to(&h.take(), MAC));
    }
    assert!(
        (2..=3).contains(&reports.len()),
        "about one every 16 ms: {reports:?}"
    );
    assert!(h.c.report_waiting());
    // Not due yet: nothing.
    h.c.tick(h.now, &mut h.out);
    assert!(h.take().is_empty());
    // Once due, the latest position: where the pointer stopped.
    h.now += Duration::from_millis(16);
    h.c.tick(h.now, &mut h.out);
    assert_eq!(reported_to(&h.take(), MAC), [Point::new(-1961.0, 700.0)]);
    assert!(!h.c.report_waiting());
    // If the Mac came across meanwhile, discard the pending report even
    // if Windows took over from it again before the tick.
    h.step(1, local_at(-1900.0, 700.0, 1.0, 0.0));
    h.step(1, local_at(-1899.0, 700.0, 1.0, 0.0));
    h.step(0, Event::PeerEntered { peer: MAC, seq: 99 });
    h.step(1, Event::YieldedTo(MAC));
    h.take();
    h.now += Duration::from_millis(20);
    h.c.tick(h.now, &mut h.out);
    assert!(reported_to(&h.take(), MAC).is_empty());
}

#[test]
fn off_the_portal_or_after_showing_the_macs_pointer_this_machines_mouse_is_reported() {
    // Leaving the picture: the pointer's back on this machine.
    let mut h = with_portal();
    h.step(8, portal_at(Point::new(0.5, 0.5)));
    h.take();
    h.step(8, local_at(100.0, 700.0, 3.0, 0.0));
    let actions = h.take();
    assert!(sent(&actions).contains(&Control::Leave), "{actions:?}");
    assert_eq!(reported_to(&actions, MAC), [Point::new(100.0, 700.0)]);
    // This machine's cursor showing the Mac's pointer on the picture, then moved off it
    // by this machine's own mouse.
    let mut h = with_portal();
    h.step(8, mac_pointer(1, EXTRA.x + 100.0, EXTRA.y + 100.0));
    assert_matches!(h.take()[..], [Action::ShowOnPortal { .. }]);
    h.step(8, local_at(100.0, 700.0, 3.0, 0.0));
    assert_eq!(reported_to(&h.take(), MAC), [Point::new(100.0, 700.0)]);
}

#[test]
fn a_report_sent_before_the_mac_came_across_is_stale() {
    for seq in [0, 10, u32::MAX] {
        let mut h = Harness::new();
        h.step(0, Event::PeerEntered { peer: MAC, seq });
        // Overtaken by its `Enter` on the way: the Mac's pointer isn't there any more.
        h.step(8, mac_pointer(seq.wrapping_sub(1), 300.0, 400.0));
        assert!(h.take().is_empty());
        assert_eq!(h.c.active_peer(), None);
        // Sent after it came home. Even a duplicate with a different
        // position must not change where the next takeover starts.
        let next = seq.wrapping_add(1);
        h.step(8, mac_pointer(next, 300.0, 400.0));
        assert_eq!(h.take(), [Action::Capture]);
        h.step(8, mac_pointer(next, 500.0, 600.0));
        h.step(8, captured(15.0, 0.0));
        assert_eq!(entered_at(&h.take()), Some(Point::new(300.0, 400.0)));
    }
}

/// The Mac's view: the PC's three monitors above the MacBook, and the Mac's extra display
/// above it too, shown on the PC.
mod the_macs_extra_display {
    use super::*;

    /// In the Mac's coordinates.
    const DISPLAY: Rect = Rect::new(-96.0, -1080.0, 1920.0, 1080.0);
    /// Full screen on the PC's middle monitor, in the PC's coordinates.
    const FULL_SCREEN: Rect = Rect::new(0.0, 0.0, 3840.0, 2160.0);

    fn mac(picture: Option<Rect>) -> Harness {
        let mut h = Harness {
            c: mac_controller(),
            now: Instant::now(),
            out: vec![],
        };
        h.c.set_shown(Some(Shown {
            peer: PC,
            display: DISPLAY,
            id: 7,
            picture: None,
        }));
        h.c.set_shown_picture(picture);
        h
    }

    fn push(h: &mut Harness, x: f64, y: f64, dx: f64, dy: f64) -> Verdict {
        h.step(8, local_at(x, y, dx, dy))
    }

    fn near(p: Point, x: f64, y: f64) -> bool {
        (p.x - x).abs() < 1.0 && (p.y - y).abs() < 1.0
    }

    #[test]
    fn its_edges_lead_onto_the_pcs_monitors_beside_the_picture() {
        // Not knowing where the PC shows it, its edges lead nowhere.
        let mut h = mac(None);
        assert_eq!(push(&mut h, DISPLAY.x, -540.0, -5.0, 0.0), Verdict::Pass);
        assert_eq!(h.c.active_peer(), None);
        // Full screen on the middle monitor: nothing's above it...
        let mut h = mac(Some(FULL_SCREEN));
        assert_eq!(push(&mut h, 500.0, DISPLAY.y, 0.0, -5.0), Verdict::Pass);
        // ...the MacBook is below it (macOS moves the pointer there itself)...
        assert_eq!(push(&mut h, 500.0, -1.0, 0.0, 5.0), Verdict::Pass);
        assert_eq!(h.c.active_peer(), None);
        h.take();
        // ...and the left monitor is to its left, level with the same spot.
        assert_eq!(push(&mut h, DISPLAY.x, -540.0, -5.0, 0.0), Verdict::Swallow);
        assert_eq!(h.c.active_peer(), Some(PC));
        let actions = h.take();
        let at = entered_at(&actions).unwrap();
        assert!(
            at.x < 0.0 && at.x > -2.0 && (at.y - 1080.0).abs() < 1.0,
            "{at:?}"
        );
        assert!(actions.contains(&Action::Capture));
    }

    #[test]
    fn in_a_window_its_edges_lead_onto_the_monitor_around_it() {
        let window = Rect::new(1000.0, 500.0, 1600.0, 900.0);
        let mut h = mac(Some(window));
        assert_eq!(
            push(&mut h, DISPLAY.right() - 1.0, -540.0, 5.0, 0.0),
            Verdict::Swallow
        );
        let at = entered_at(&h.take()).unwrap();
        assert!(near(at, window.right() + 0.75, 950.0), "{at:?}");
        // Above it, too, since the window doesn't reach the top of the monitor.
        let mut h = mac(Some(window));
        assert_eq!(push(&mut h, 864.0, DISPLAY.y, 0.0, -5.0), Verdict::Swallow);
        let at = entered_at(&h.take()).unwrap();
        assert!(near(at, 1800.0, window.y - 0.75), "{at:?}");
    }

    #[test]
    fn back_onto_the_picture_brings_the_pointer_home_to_it() {
        let mut h = mac(Some(FULL_SCREEN));
        push(&mut h, DISPLAY.x, -540.0, -5.0, 0.0);
        h.take();
        // A little further onto the left monitor, then back.
        h.step(8, captured(-20.0, 0.0));
        assert_eq!(h.c.active_peer(), Some(PC));
        h.take();
        h.step(8, captured(25.0, 0.0));
        assert_eq!(h.c.active_peer(), None);
        let actions = h.take();
        assert!(sent(&actions).contains(&Control::Leave), "{actions:?}");
        let warp = released(&actions).unwrap();
        // It entered just off the picture's edge, so it's 4⅓ desk units onto the picture:
        // 6.5 of the PC's pixels, 3.25 of the display's points.
        assert!(near(warp, DISPLAY.x + 3.25, -540.0), "{warp:?}");
        // The PC hears where, so its cursor shows it on the picture.
        assert_eq!(reported_to(&actions, PC), [warp]);
    }

    #[test]
    fn dragging_on_the_pc_carries_on_across_the_picture() {
        let mut h = mac(Some(FULL_SCREEN));
        push(&mut h, DISPLAY.x, -540.0, -5.0, 0.0);
        h.step(8, button(Button::Left, true));
        h.step(8, captured(40.0, 0.0));
        assert_eq!(h.c.active_peer(), Some(PC), "the drag was dropped");
        h.step(8, button(Button::Left, false));
        h.step(8, captured(1.0, 0.0));
        assert_eq!(
            h.c.active_peer(),
            None,
            "let go over the picture, it comes home"
        );
    }
}
