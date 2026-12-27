use super::sample::{Audio, Connection};
use super::*;
use crate::{ViewerStats, audio};
use legato_net::{PathKind, session::Traffic};
use serde_json::{Value, json};

fn connection() -> Connection {
    Connection::measure(
        1,
        Some((PathKind::Relay, Duration::from_micros(13_700))),
        Traffic {
            sent_bytes: 2_000_000,
            received_bytes: 500,
            lost_packets: 3,
        },
        Some((
            Duration::from_secs(2),
            Traffic {
                sent_bytes: 1_000_000,
                received_bytes: 400,
                lost_packets: 2,
            },
        )),
        Some([14, 410]),
    )
}

fn video() -> ViewerStats {
    ViewerStats {
        width: 3840,
        height: 2160,
        fps: 58.,
        received: 30,
        decoded: 30,
        published: 29,
        uploaded: 29,
        stale: 1,
        megabits_per_second: 32.,
        mac: Duration::from_millis(3),
        network: Duration::from_millis(5),
        queue: Duration::from_millis(1),
        decode: Duration::from_millis(4),
        upload: Duration::from_micros(530),
        relayed: true,
        mac_max: Duration::from_millis(6),
        decode_max: Duration::from_millis(10),
        queue_max: Duration::from_millis(2),
        upload_max: Duration::from_millis(1),
        longest_gap: Duration::from_millis(27),
        skipped: 2,
        moving: false,
    }
}

fn sample() -> Sample {
    Sample {
        connections: vec![connection()],
        ..Default::default()
    }
}

fn read_report(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn stale_or_disconnected_viewer_windows_do_not_reappear_as_fresh_measurements() {
    let (_tx, audio) = watch::channel(audio::State::default());
    let (tx, mut viewer) = watch::channel(None);
    let mut read = |connections| Sample::latest(connections, &audio, &mut viewer);
    tx.send_replace(Some(video()));
    assert!(read(vec![connection()]).video.is_some());
    assert!(read(vec![connection()]).video.is_none());
    tx.send_replace(Some(video()));
    assert!(read(vec![]).video.is_none());
    assert!(read(vec![connection()]).video.is_none());
    tx.send_replace(Some(ViewerStats {
        uploaded: 0,
        ..video()
    }));
    let next = serde_json::to_value(read(vec![connection()])).unwrap();
    assert_eq!(next["video"]["received"], 30);
    assert_eq!(next["video"]["decode_max_us"], 10000);
    assert_eq!(next["video"]["upload_us"], Value::Null);
    assert_eq!(next["video"]["upload_max_us"], Value::Null);
}

#[test]
fn first_sample_or_counter_reset_never_fabricates_bandwidth_or_input_delay() {
    for last in [
        None,
        Some((Duration::ZERO, Traffic::default())),
        Some((
            INTERVAL,
            Traffic {
                received_bytes: 1,
                sent_bytes: 1,
                lost_packets: 0,
            },
        )),
    ] {
        let measured = Connection::measure(2, None, Traffic::default(), last, None);
        let value = serde_json::to_value(measured).unwrap();
        for key in [
            "route",
            "rtt_us",
            "sent_bps",
            "received_bps",
            "input_write_p50_us",
            "input_write_p99_us",
        ] {
            assert_eq!(value[key], Value::Null);
        }
    }
}

#[test]
fn report_uses_explicit_measurements_and_a_fresh_file_for_each_save() {
    let secret = "sensitive endpoint 10.0.0.4 /Users/name/report.txt";
    let mut state = audio::State {
        status: secret.into(),
        selected: Some(secret.into()),
        outputs: vec![audio::Speaker {
            id: secret.into(),
            name: secret.into(),
            ..Default::default()
        }],
        sources: vec![
            audio::Source {
                name: secret.into(),
                id: secret.into(),
                active: true,
                stats: Some(audio::Stats {
                    buffered_ms: 40,
                    target_ms: 30,
                    correction_ppm: -135,
                    decoded: 1000,
                    concealed: 2,
                    late: 1,
                    dropped: 3,
                }),
                ..Default::default()
            },
            audio::Source {
                stats: Some(audio::Stats::default()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut row = sample();
    row.audio = Audio::active(&state);
    row.video = Some(video().into());
    let d = Diagnostics::default();
    let mut updates = d.live.subscribe();
    let start = Instant::now();
    d.publish(start, row);
    let live = updates.borrow_and_update().clone();
    assert!(!serde_json::to_string(&live).unwrap().contains(secret));
    for value in [
        "Relay",
        "13.70 ms",
        "4.00 Mbps / 400 bps",
        "14 µs p50 · 410 µs p99",
        "-135 ppm",
        "40 / 30 ms",
        "3840×2160 · 58.0 fps",
        "0.53 ms",
    ] {
        assert!(
            live.metrics.iter().any(|m| m.value == value),
            "missing {value}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let a = d.save(dir.path(), start).unwrap();
    state.outputs[0].remote = true;
    let mut row = sample();
    row.audio = Audio::active(&state);
    d.publish(start + INTERVAL, row);
    let b = d.save(dir.path(), start + INTERVAL).unwrap();
    assert_ne!(a, b);
    assert_eq!(a.parent(), Some(dir.path()));
    assert_eq!(b.extension().unwrap(), "json");
    assert_eq!(read_report(&a)["samples"].as_array().unwrap().len(), 1);
    let report = read_report(&b);
    assert!(!report.to_string().contains(secret));
    let first = &report["samples"][0];
    assert_eq!(first["age_ms"], 1000);
    assert_eq!(
        first["connections"],
        json!([{
            "number": 1, "route": "Relay", "rtt_us": 13700, "lost_packets": 3,
            "sent_bps": 4000000, "received_bps": 400,
            "input_write_p50_us": 14, "input_write_p99_us": 410
        }])
    );
    assert_eq!(
        first["audio"],
        json!([{
            "role": "playout", "buffered_ms": 40, "target_ms": 30, "correction_ppm": -135,
            "decoded": 1000, "concealed": 2, "late": 1, "dropped": 3
        }])
    );
    assert_eq!(first["video"]["upload_us"], 530);
    assert_eq!(first["video"]["decode_us"], 4000);
    assert_eq!(
        report["samples"][1]["audio"],
        json!([{"role": "sender", "dropped": 3}])
    );
}

#[test]
fn history_is_bounded_expires_while_idle_and_quiet_updates_do_not_wake_the_ui() {
    let start = Instant::now();
    let d = Diagnostics::default();
    let mut updates = d.live.subscribe();
    assert_eq!(d.publish(start, Sample::default()), None);
    assert!(!updates.has_changed().unwrap());
    d.publish(start, sample());
    assert!(updates.has_changed().unwrap());
    updates.borrow_and_update();
    for i in 1..=100 {
        d.publish(start + Duration::from_millis(100 * i), sample());
    }
    assert_eq!(d.history.lock().unwrap().len(), 30);
    assert!(!updates.has_changed().unwrap());
    let last = start + Duration::from_secs(10);
    assert_eq!(
        d.publish(last + INTERVAL, Sample::default()),
        Some(last + HISTORY)
    );
    assert!(updates.has_changed().unwrap());
    assert!(updates.borrow_and_update().metrics.is_empty());

    // A save after sleep can run before the cleanup timer fires.
    let dir = tempfile::tempdir().unwrap();
    let before = d
        .save(dir.path(), last + HISTORY - Duration::from_millis(1))
        .unwrap();
    assert_eq!(read_report(&before)["samples"].as_array().unwrap().len(), 1);
    let after = d.save(dir.path(), last + HISTORY).unwrap();
    assert_eq!(read_report(&after)["samples"], json!([]));
    assert_eq!(d.publish(last + HISTORY, Sample::default()), None);
    assert!(d.history.lock().unwrap().is_empty());
    assert!(!updates.has_changed().unwrap());
}
