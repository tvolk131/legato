use super::*;
use serde_json::json;

#[tokio::test]
async fn cancel_pairing_aborts_network_work_and_invalidates_stale_completion() {
    for stage in [Stage::Connecting, Stage::Confirm, Stage::Waiting] {
        let task = tokio::spawn(std::future::pending::<()>());
        let mut state = State {
            pairing: Some(Pairing {
                id: "peer".into(),
                name: "Peer".into(),
                code: String::new(),
                incoming: false,
                stage,
            }),
            pairing_generation: 4,
            pairing_task: Some(task.abort_handle()),
            ..State::default()
        };
        assert!(state.cancel_pairing().is_none());
        assert!(state.pairing.is_none());
        assert!(state.pairing_task.is_none());
        assert_eq!(state.pairing_generation, 5);
        assert!(task.await.unwrap_err().is_cancelled());
    }
}

#[test]
fn settings_edit_only_the_requested_field_and_reject_invalid_values() {
    let mut c = Config::default();
    c.control.controller = Some("peer".into());
    setting(&mut c, "clipboard", json!(false)).unwrap();
    assert!(!c.clipboard.enabled);
    assert_eq!(c.control.controller.as_deref(), Some("peer"));
    assert!(setting(&mut c, "push_distance", json!(-1)).is_err());
    assert!(setting(&mut c, "remap", json!("auto")).is_err());
    setting(&mut c, "remap", json!(false)).unwrap();
    assert_eq!(c.keys.remap, Remap::None);
    setting(&mut c, "controller", Value::Null).unwrap();
    let before = c.control.updated_at;
    setting(&mut c, "controller", json!("local")).unwrap();
    assert!(c.control.updated_at > before);
}

#[test]
fn rejects_unknown_commands_and_null_input() {
    assert!(
        serde_json::from_str::<Command>(
            r#"{"action":"setting","key":"clipboard","value":true,"typo":1}"#
        )
        .is_err()
    );
    // SAFETY: null is explicitly supported and returns an error object.
    let p = unsafe { legato_command(std::ptr::null()) };
    // SAFETY: p is an owned C string returned by the bridge.
    let value: Value =
        serde_json::from_str(unsafe { CStr::from_ptr(p) }.to_str().unwrap()).unwrap();
    assert_eq!(value["ok"], false);
    // SAFETY: returns this allocation exactly once.
    unsafe { legato_free(p) };
}

#[test]
fn notices_keep_the_latest_and_failures_are_not_repeated() {
    let mut s = State::default();
    for i in 0..MAX_NOTICES + 5 {
        s.notify(format!("notice {i}"));
    }
    assert_eq!(s.notices.len(), MAX_NOTICES);
    assert_eq!(s.notices.last().unwrap().id, MAX_NOTICES as u64 + 5);
    s.failed("couldn't send".into());
    s.failed("couldn't send".into());
    assert_eq!(s.failures.len(), 1);
}

#[test]
fn key_mapping_helpers_add_replace_remove_and_validate() {
    let mut c = Config::default();
    let first = parse_key_mapping(Target::Windows, "CapsLock", "ControlLeft").unwrap();
    add_key_mapping(&mut c, first);
    assert_eq!(c.keys.mappings, [first]);

    // Mapping the same key for the same target replaces the older mapping.
    let replaced = parse_key_mapping(Target::Windows, "CapsLock", "Escape").unwrap();
    add_key_mapping(&mut c, replaced);
    assert_eq!(c.keys.mappings, [replaced]);

    // Mapping the same key for a different target keeps both.
    let on_mac = parse_key_mapping(Target::Mac, "CapsLock", "Fn").unwrap();
    add_key_mapping(&mut c, on_mac);
    assert_eq!(c.keys.mappings, [replaced, on_mac]);

    // Snapshot formats labels for the Mac keyboard (from) and target OS (to).
    let view = settings(&c).key_mappings;
    assert_eq!(
        view,
        [
            KeyMappingView {
                target: Target::Windows,
                from: "CapsLock".into(),
                from_label: "Caps Lock".into(),
                to: "Escape".into(),
                to_label: "Esc".into(),
            },
            KeyMappingView {
                target: Target::Mac,
                from: "CapsLock".into(),
                from_label: "Caps Lock".into(),
                to: "Fn".into(),
                to_label: "fn (Globe)".into(),
            },
        ]
    );

    remove_key_mapping(&mut c, replaced);
    assert_eq!(c.keys.mappings, [on_mac]);

    assert!(parse_key_mapping(Target::Windows, "NotAKey", "Escape").is_err());
    assert!(parse_key_mapping(Target::Windows, "CapsLock", "NotAKey").is_err());
}

#[test]
fn mac_key_and_targets_c_abi_return_valid_json() {
    let read = |p: *mut c_char| -> Value {
        // SAFETY: p is an owned C string returned by the bridge.
        let value = serde_json::from_str(unsafe { CStr::from_ptr(p) }.to_str().unwrap()).unwrap();
        // SAFETY: returns this allocation exactly once.
        unsafe { legato_free(p) };
        value
    };

    // macOS virtual key code 63 (0x3f) is fn (Globe); 57 (0x39) is Caps Lock.
    assert_eq!(
        read(legato_mac_key(63)),
        json!({"code": "Fn", "label": "fn (Globe)"})
    );
    assert_eq!(
        read(legato_mac_key(57)),
        json!({"code": "CapsLock", "label": "Caps Lock"})
    );
    assert_eq!(read(legato_mac_key(0xffff)), Value::Null);

    let targets = read(legato_key_targets());
    let mac = targets["mac"].as_array().unwrap();
    let windows = targets["windows"].as_array().unwrap();
    assert_eq!(mac[0], json!({"code": "Fn", "label": "fn (Globe)"}));
    assert!(!windows.iter().any(|k| k["code"] == "Fn"));
    assert!(
        windows
            .iter()
            .any(|k| k["code"] == "ControlLeft" && k["label"] == "Left Ctrl")
    );
}

/// The JSON contract with Swift. `native/macos` decodes this exact file in its tests, so
/// a change here that Swift can't read fails there. Regenerate it with
/// `LEGATO_UPDATE_FIXTURES=1 cargo test -p legato-swift-bridge`.
#[test]
fn snapshot_fixture_matches_the_swift_contract() {
    let mut config = Config::default();
    config
        .keys
        .mappings
        .push(parse_key_mapping(Target::Windows, "CapsLock", "ControlLeft").unwrap());
    let snapshot = Snapshot {
        ready: true,
        error: None,
        version: "0.3.0-alpha.30".into(),
        id: "mac".into(),
        name: "MacBook Pro".into(),
        state_dir: "/tmp/legato-fixture".into(),
        sharing: true,
        settings: settings(&config),
        paired: vec![
            Device {
                id: "pc".into(),
                name: "Windows PC".into(),
                os: Some(os_name(Os::Windows)),
                connected: true,
                path: Some("direct · 2 ms".into()),
                issue: None,
                active: true,
            },
            Device {
                id: "laptop".into(),
                name: "Travel laptop".into(),
                os: Some(os_name(Os::MacOs)),
                connected: false,
                path: None,
                issue: None,
                active: false,
            },
        ],
        nearby: vec![Device {
            id: "new".into(),
            name: "Nearby PC".into(),
            os: None,
            connected: false,
            path: None,
            issue: None,
            active: false,
        }],
        pairing: Some(Pairing {
            id: "new".into(),
            name: "Nearby PC".into(),
            code: "042916".into(),
            incoming: true,
            stage: Stage::Confirm,
        }),
        notice: Some(Notice {
            id: 3,
            text: "Sent 2 MB to \"Windows PC\".".into(),
        }),
        failures: vec!["Couldn't send files to \"Windows PC\": closed".into()],
        reveal: Some(Reveal {
            sequence: 1,
            paths: vec!["/Users/me/Downloads/Legato/a.txt".into()],
        }),
        arrangement: Arrangement {
            local: vec![Rect::new(0.0, 0.0, 1728.0, 1117.0)],
            local_primary: Some(0),
            peers: vec![ArrangedPeer {
                id: "pc".into(),
                name: "Windows PC".into(),
                placed: true,
                displays: vec![Rect::new(-416.0, -1440.0, 2560.0, 1440.0)],
                primary: Some(0),
            }],
            problems: vec![
                "Waiting to connect to \"Travel laptop\" once to learn its displays.".into(),
            ],
        },
    };
    contract_fixture("snapshot", &snapshot);
}

fn contract_fixture(name: &str, value: &impl Serialize) {
    let json = serde_json::to_string_pretty(value).unwrap() + "\n";
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../native/macos/Tests/LegatoTests/Fixtures")
        .join(format!("{name}.json"));
    if std::env::var_os("LEGATO_UPDATE_FIXTURES").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &json).unwrap();
    }
    let saved = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        saved, json,
        "the Swift fixture is out of date; regenerate it (see this test's docs)"
    );
}

#[test]
fn panel_fixtures_match_the_swift_contract() {
    use legato_engine::diagnostics::Metric;

    let speaker = |id: &str, name: &str, remote, available| audio::Speaker {
        id: id.into(),
        name: name.into(),
        remote,
        available,
    };
    let audio = audio::State {
        selected: Some("uid:USB 1".into()),
        outputs: vec![
            speaker("uid:USB 1", "MacBook Pro · Studio Headphones", false, true),
            speaker("uid:builtin", "MacBook Pro · Speakers", false, true),
            speaker("peer:pc", "Windows PC · Desktop Speakers", true, true),
            speaker("peer:laptop", "Travel laptop", true, false),
        ],
        sources: vec![
            audio::Source {
                id: "pc".into(),
                name: "Windows PC".into(),
                selectable: true,
                enabled: true,
                active: true,
                volume: 75,
                level: 48,
                ..Default::default()
            },
            audio::Source {
                id: "laptop".into(),
                name: "Travel laptop".into(),
                selectable: true,
                volume: 100,
                ..Default::default()
            },
            audio::Source {
                id: "this-mac".into(),
                name: "MacBook Pro".into(),
                local: true,
                selectable: true,
                volume: 100,
                ..Default::default()
            },
        ],
        remember: true,
        status: "Playing audio from Windows PC.".into(),
    };
    contract_fixture("audio", &audio);

    let metric = |section: &str, label: &str, value: &str| Metric {
        section: section.into(),
        label: label.into(),
        value: value.into(),
    };
    let dashboard = Dashboard {
        metrics: vec![
            metric("Connection 1", "Path", "Direct"),
            metric("Playback 1", "Buffer / target", "30 / 40 ms"),
            metric("Playback 1", "Clock correction", "+120 ppm"),
            metric("Connection 1", "Round trip", "2.00 ms"),
            metric("Playback 1", "Late / dropped", "1 / 0"),
            metric("Display", "Stream", "3840×2160 · 59.8 fps"),
        ],
    };
    contract_fixture("diagnostics", &dashboard);
}

#[tokio::test]
async fn panel_watch_announces_initial_and_latest_values_and_unsubscribes() {
    use std::time::Duration;
    use tokio::time::timeout;
    let limit = Duration::from_secs(3);
    let (tx, rx) = watch::channel(1);
    let (wake, mut signals) = tokio::sync::mpsc::unbounded_channel();
    let panel = PanelWatch::new(rx, move || {
        let _ = wake.send(());
    });
    assert_eq!(timeout(limit, signals.recv()).await.unwrap(), Some(()));
    assert_eq!(panel.snapshot(), 1);
    for i in 2..=100 {
        tx.send(i).unwrap();
    }
    assert_eq!(timeout(limit, signals.recv()).await.unwrap(), Some(()));
    assert!(signals.try_recv().is_err());
    assert_eq!(panel.snapshot(), 100);
    drop(panel);
    timeout(limit, tx.closed()).await.unwrap();
}

#[test]
fn panel_commands_forward_opaque_ids_and_reject_bad_values() {
    let parse = |command: Value| {
        serde_json::from_value::<Command>(json!({"action":"audio","command":command}))
    };
    let id = "audio: USB \"speaker\" 🖥️";
    let parsed = parse(json!({"action":"select", "id":id})).unwrap();
    assert!(
        matches!(parsed, Command::Audio { command: audio::Command::Select { id: received } } if received == id)
    );
    for command in [
        json!({"action":"off"}),
        json!({"action":"refresh"}),
        json!({"action":"retry"}),
        json!({"action":"enable","id":id,"enabled":true}),
        json!({"action":"volume","id":id,"volume":75}),
        json!({"action":"mute","id":id,"muted":true}),
        json!({"action":"remember","remember":true}),
    ] {
        parse(command).unwrap();
    }
    assert!(parse(json!({"action":"volume","id":id,"volume":-1})).is_err());
    assert!(parse(json!({"action":"select","name":"Speakers"})).is_err());
    assert!(matches!(
        serde_json::from_str::<Command>(r#"{"action":"save_diagnostics"}"#),
        Ok(Command::SaveDiagnostics)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_requests_are_accepted_only_while_adding_a_device() {
    use legato_net::{Net, NetConfig};
    use legato_proto::Os;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let mut nodes = Vec::new();
    for name in ["a", "b"] {
        nodes.push(
            Net::start(NetConfig {
                store_dir: Some(dir.path().join(name)),
                name: name.into(),
                os: Os::MacOs,
                app_version: "test".into(),
                relays: false,
                mdns: false,
            })
            .await
            .unwrap(),
        );
    }
    let (a, b) = (&nodes[0], &nodes[1]);
    let state = Shared::default();
    let refused = async || {
        let err = a.pair(b.addr()).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("not in pairing mode"),
            "{err:#}"
        );
    };

    // Closed until the sheet opens.
    refused().await;

    listen_for_pairing(&state, b, true);
    listen_for_pairing(&state, b, true); // Opening twice keeps one listener.
    let theirs = a.pair(b.addr()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while lock(&state).attempt.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let pairing = lock(&state).pairing.clone().unwrap();
    assert!(pairing.incoming && pairing.name == "a");

    // Closing the sheet refuses new requests but keeps the one being confirmed.
    listen_for_pairing(&state, b, false);
    assert!(lock(&state).listening.is_none());
    assert!(lock(&state).attempt.is_some());
    drop(lock(&state).cancel_pairing());
    drop(theirs);
    refused().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_updates_live_path_and_clears_peer_issues() {
    use legato_net::{PathKind, PeerIssue};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::start(Some(dir.path().to_path_buf()), "test")
        .await
        .unwrap();
    let state = Shared::default();
    let peer = legato_net::Store::open(dir.path().join("peer"))
        .unwrap()
        .identity()
        .unwrap()
        .public();

    // Actionable connection issue is stored on the peer.
    on_status(
        &engine,
        &state,
        Status::PeerIssue {
            id: peer,
            issue: PeerIssue::ProtocolMismatch {
                peer_protocol: 12,
                peer_version: "0.3.0-alpha.30".into(),
                our_protocol: 13,
            },
        },
    );
    assert!(
        lock(&state)
            .peer_issues
            .get(&peer)
            .is_some_and(|text| text.contains("0.3.0-alpha.30"))
    );

    // Connecting clears the issue and records the initial path (e.g. relay).
    on_status(
        &engine,
        &state,
        Status::PeerConnected {
            id: peer,
            name: "PC".into(),
            os: Os::Windows,
            path: Some((PathKind::Relay, Duration::from_millis(45))),
        },
    );
    assert!(!lock(&state).peer_issues.contains_key(&peer));
    assert!(
        lock(&state)
            .connections
            .get(&peer)
            .and_then(|p| p.as_deref())
            .is_some_and(|text| text.contains("relay"))
    );

    // Path upgrade updates the stored path in place.
    on_status(
        &engine,
        &state,
        Status::PeerPathChanged {
            id: peer,
            path: Some((PathKind::Direct, Duration::from_millis(2))),
        },
    );
    assert!(
        lock(&state)
            .connections
            .get(&peer)
            .and_then(|p| p.as_deref())
            .is_some_and(|text| text.contains("direct"))
    );

    // Stopping sharing clears both connections and peer issues.
    on_status(
        &engine,
        &state,
        Status::PeerIssue {
            id: peer,
            issue: PeerIssue::NotPaired,
        },
    );
    on_status(&engine, &state, Status::Sharing(false));
    assert!(lock(&state).connections.is_empty());
    assert!(lock(&state).peer_issues.is_empty());
}
