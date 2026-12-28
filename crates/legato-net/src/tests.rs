use std::assert_matches;
use std::time::Duration;

use legato_proto::{Control, Datagram, Hello, Os, Point, Screens};
use tokio::time::timeout;

use super::*;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "legato-net-test-{}-{tag}-{}",
        std::process::id(),
        iroh::SecretKey::generate().public().fmt_short()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A node that only talks over loopback: no relays, no mDNS.
async fn node(name: &str, os: Os) -> Net {
    Net::start(NetConfig {
        store_dir: Some(temp_dir(name)),
        name: name.into(),
        os,
        app_version: "test".into(),
        relays: false,
        mdns: false,
    })
    .await
    .unwrap()
}

fn hello(net: &Net) -> Hello {
    Hello {
        protocol: legato_proto::PROTOCOL_VERSION,
        app_version: "test".into(),
        name: net.config().name.clone(),
        os: net.config().os,
        screens: Screens {
            displays: vec![],
            native_per_desk: 1.0,
        },
    }
}

async fn pair(a: &Net, b: &Net, a_accepts: bool, b_accepts: bool) -> (PairOutcome, PairOutcome) {
    let mut incoming = b.listen_for_pairing();
    let attempt = a.pair(b.addr()).await.unwrap();
    let theirs = timeout(Duration::from_secs(5), incoming.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attempt.code, theirs.code, "both sides show the same code");
    assert!(!attempt.incoming && theirs.incoming);
    assert_eq!(theirs.peer.name, a.config().name);
    assert_eq!(attempt.peer.os, b.config().os);
    let (x, y) = tokio::join!(attempt.decide(a_accepts), theirs.decide(b_accepts));
    (x.unwrap(), y.unwrap())
}

#[tokio::test]
async fn pairing_requires_both_sides_to_accept() {
    let (a, b) = (node("a", Os::Windows).await, node("b", Os::MacOs).await);

    let (x, y) = pair(&a, &b, true, false).await;
    assert_eq!(x, PairOutcome::DeclinedThere);
    assert_eq!(y, PairOutcome::DeclinedHere);
    assert!(a.paired_peers().is_empty() && b.paired_peers().is_empty());

    let (x, y) = pair(&a, &b, true, true).await;
    assert_matches!(x, PairOutcome::Paired(ref p) if p.id == b.id() && p.name == "b");
    assert_matches!(y, PairOutcome::Paired(ref p) if p.id == a.id() && p.os == Os::Windows);
    assert_eq!(b.store().peer(&a.id()).unwrap().name, "a");
}

#[tokio::test]
async fn pairing_is_refused_unless_listening() {
    let (a, b) = (node("a", Os::Windows).await, node("b", Os::MacOs).await);
    let err = a.pair(b.addr()).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("not in pairing mode"),
        "{err:#}"
    );
}

#[tokio::test]
async fn pairing_is_refused_once_listening_stops() {
    let (a, b) = (node("a", Os::Windows).await, node("b", Os::MacOs).await);
    let (x, y) = pair(&a, &b, true, false).await;
    assert_eq!(
        (x, y),
        (PairOutcome::DeclinedThere, PairOutcome::DeclinedHere)
    );
    // `pair` dropped b's listener: the Add a device window closed.
    let err = a.pair(b.addr()).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("not in pairing mode"),
        "{err:#}"
    );
    assert!(format!("{err:#}").contains("Add a device"), "{err:#}");
}

#[tokio::test]
async fn sessions_to_unpaired_peers_are_refused_by_both_sides() {
    let (a, b) = (node("a", Os::Windows).await, node("b", Os::MacOs).await);
    let _events = b.start_sessions(hello(&b));

    // Our own hook won't even open a session to a peer we haven't paired with.
    let err = a
        .endpoint()
        .connect(b.addr(), legato_proto::SESSION_ALPN)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("rejected locally"), "{err:#}");

    // And if only one side thinks they're paired, the other side refuses.
    a.shared
        .add_paired(&PeerInfo {
            id: b.id(),
            name: "b".into(),
            os: Os::MacOs,
            app_version: "test".into(),
        })
        .unwrap();
    let conn = a
        .endpoint()
        .connect(b.addr(), legato_proto::SESSION_ALPN)
        .await
        .unwrap();
    let closed = timeout(Duration::from_secs(5), conn.closed())
        .await
        .unwrap();
    assert!(format!("{closed}").contains("not paired"), "{closed}");
}

async fn next_connected(events: &mut mpsc::UnboundedReceiver<SessionEvent>) -> Arc<Session> {
    match timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap()
        .unwrap()
    {
        SessionEvent::Connected(s) => s,
        other => panic!("unexpected {other:?}"),
    }
}

/// Pair two loopback nodes and keep both session event streams alive.
async fn connect(a: &Net, b: &Net) -> [(mpsc::UnboundedReceiver<SessionEvent>, Arc<Session>); 2] {
    pair(a, b, true, true).await;
    a.remember(b.addr());
    b.remember(a.addr());
    let mut a_events = a.start_sessions(hello(a));
    let mut b_events = b.start_sessions(hello(b));
    let a_session = next_connected(&mut a_events).await;
    let b_session = next_connected(&mut b_events).await;
    [(a_events, a_session), (b_events, b_session)]
}

#[tokio::test]
async fn cursor_updates_arrive_in_order_without_video_or_motion() {
    use legato_proto::CursorShape::*;
    let (a, b) = (
        node("cursor-viewer", Os::Windows).await,
        node("cursor-host", Os::MacOs).await,
    );
    let [(mut events, _viewer), (_host_events, host)] = connect(&a, &b).await;
    for shape in [Pointer, ResizeDiagonalUp, Text, Arrow] {
        host.send(Control::CursorShape {
            generation: 27,
            shape,
        });
    }
    for shape in [Pointer, ResizeDiagonalUp, Text, Arrow] {
        let event = timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_matches!(event, SessionEvent::Control { peer, msg } if peer == b.id() && msg == Control::CursorShape { generation: 27, shape });
    }
}

// Drive the wire directly so we can vary the remote offer without changing
// either endpoint's production feature table.
async fn raw_peer() -> (Net, Net, mpsc::UnboundedReceiver<SessionEvent>) {
    let (a, b) = (node("few", Os::Windows).await, node("all", Os::MacOs).await);
    let (dialer, listener) = if a.id().as_bytes() < b.id().as_bytes() {
        (a, b)
    } else {
        (b, a)
    };
    pair(&dialer, &listener, true, true).await;
    let events = listener.start_sessions(hello(&listener));
    (dialer, listener, events)
}

async fn greet(
    dialer: &Net,
    listener: &Net,
) -> (
    iroh::endpoint::Connection,
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
) {
    use crate::framing::{expect_frame, write_frame};
    use legato_proto::{Greeting, features::*};

    let conn = dialer
        .endpoint()
        .connect(listener.addr(), SESSION_ALPN)
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Greeting::Hello(hello(dialer)))
        .await
        .unwrap();
    let Greeting::Hello(remote) = expect_frame(&mut recv).await.unwrap();
    assert_eq!(remote, hello(listener));
    let advertised: Vec<VersionRange> = expect_frame(&mut recv).await.unwrap();
    assert_eq!(advertised, offer(false));
    assert!(!advertised.iter().any(|v| v.feature == AUDIO));
    (conn, send, recv)
}

#[tokio::test]
async fn incompatible_required_feature_is_reported_before_connecting() {
    use legato_proto::features::*;

    for (feature, name) in [(INPUT, "input"), (LAYOUT, "layout")] {
        let (dialer, listener, mut events) = raw_peer().await;
        timeout(Duration::from_secs(10), async {
            let (_conn, mut send, mut recv) = greet(&dialer, &listener).await;
            let mut offer = SUPPORTED.to_vec();
            let range = offer.iter_mut().find(|v| v.feature == feature).unwrap();
            range.min = range.max + 1;
            range.max = range.min;
            crate::framing::write_frame(&mut send, &offer)
                .await
                .unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read(&mut [0; 1]).await.unwrap(), None);
            assert_matches!(events.recv().await, Some(SessionEvent::PeerIssue {
                peer, issue: PeerIssue::FeatureMismatch { feature, peer_version },
            }) if peer == dialer.id() && feature == name && peer_version == "test");
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn input_only_peer_skips_unknown_extensions_and_cannot_use_optional_streams() {
    use crate::framing::{read_payload, write_frame};
    use legato_proto::{FileHeader, FilePurpose, features::*};

    let (dialer, listener, mut events) = raw_peer().await;
    timeout(Duration::from_secs(10), async {
        let (conn, mut send, mut recv) = greet(&dialer, &listener).await;
        assert!(
            events.try_recv().is_err(),
            "session published before negotiation"
        );
        let mut offer = SUPPORTED.to_vec();
        offer.retain(|v| matches!(v.feature, INPUT | LAYOUT));
        offer.push(VersionRange {
            feature: Feature(77),
            min: 1,
            max: 2,
        });
        write_frame(&mut send, &offer).await.unwrap();
        let session = next_connected(&mut events).await;
        assert_eq!(session.features.version(INPUT), Some(3));
        assert!(!session.features.supports(DISPLAY));
        assert!(!session.send(Control::Keyframe {
            generation: 77,
            track: 0
        }));
        assert!(session.open_video(77, 0).await.is_err());
        let file = FileHeader {
            batch: 1,
            count: 1,
            index: 0,
            name: "empty".into(),
            purpose: FilePurpose::Send,
            size: Some(0),
        };
        assert!(
            session
                .send_file(file.clone(), &mut tokio::io::empty())
                .await
                .is_err()
        );
        // An unexpected optional stream cannot reach the engine even if it
        // bypasses the sending Session's feature checks.
        let (mut file_send, mut reply) = conn.open_bi().await.unwrap();
        write_frame(&mut file_send, &file).await.unwrap();
        // Keep the send side open so a transport ACK alone cannot satisfy
        // this assertion. The listener must actively stop reading.
        assert_matches!(file_send.stopped().await, Ok(Some(_)));
        assert!(!matches!(reply.read(&mut [0; 1]).await, Ok(Some(_))));
        for tag in [legato_proto::blob::VIDEO, legato_proto::blob::CLIPBOARD] {
            let mut stream = conn.open_uni().await.unwrap();
            stream
                .write_all(&[tag, 0, 0, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            assert_matches!(stream.stopped().await, Ok(Some(_)));
        }
        // Unknown feature 77 contains arbitrary bytes. The following input
        // must remain aligned and valid in both directions.
        send.write_all(&[8, 0, 0, 0, 77, 0, 1, 0, 1, 0, 0xff, 0xff])
            .await
            .unwrap();
        send.write_all(&Control::Leave.encode(session.features).unwrap())
            .await
            .unwrap();
        assert_matches!(
            events.recv().await,
            Some(SessionEvent::Control {
                msg: Control::Leave,
                ..
            })
        );
        assert!(session.send(Control::Yield));
        let frame = read_payload(&mut recv).await.unwrap().unwrap();
        assert_eq!(
            Control::decode(&frame, session.features).unwrap(),
            Some(Control::Yield)
        );

        // An unknown kind for negotiated input cannot be skipped safely.
        send.write_all(&[6, 0, 0, 0, 1, 0, 3, 0, 99, 0])
            .await
            .unwrap();
        assert_matches!(events.recv().await, Some(SessionEvent::Disconnected { .. }));
    })
    .await
    .expect("feature negotiation must make progress");
}

#[tokio::test]
async fn paired_peers_connect_and_exchange_input() {
    let (a, b) = (node("a", Os::Windows).await, node("b", Os::MacOs).await);
    let [(mut a_events, a_session), (mut b_events, b_session)] = connect(&a, &b).await;
    assert_eq!(a_session.peer, b.id());
    assert_eq!(b_session.remote.name, "a");
    assert_eq!(a_session.path().map(|(k, _)| k), Some(PathKind::Direct));
    assert!(Arc::ptr_eq(&a.active_sessions()[0], &a_session));
    let before = a_session.traffic();
    assert_eq!(a_session.take_input_write_us(), None);

    // The lock update must precede the first character, even in one burst.
    let msgs = [
        Control::CapsSnapshot {
            epoch: 7,
            initial_state: false,
            counters: vec![(7, 0)],
        },
        Control::Enter {
            visit: 42,
            seq: 1,
            pos: Point::new(864.0, 0.5),
        },
        Control::CapsProgress {
            epoch: 7,
            presses: 1,
        },
        Control::Key {
            usage: 0x04,
            down: true,
        },
        Control::Key {
            usage: 0x04,
            down: false,
        },
        Control::Leave,
    ];
    for msg in &msgs {
        assert!(a_session.send(msg.clone()));
    }
    for expected in &msgs {
        match timeout(Duration::from_secs(5), b_events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SessionEvent::Control { peer, msg } => {
                assert_eq!(peer, a.id());
                assert_eq!(&msg, expected);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    let [median, tail] = a_session.take_input_write_us().unwrap();
    assert!(median <= tail);
    assert!(a_session.traffic().sent_bytes > before.sent_bytes);
    assert!(b_session.traffic().received_bytes > 0);
    assert_eq!(b_session.take_input_write_us(), None);

    // Datagrams: loopback doesn't lose them, but they may still be reordered.
    let motion = Datagram::Motion {
        visit: 42,
        after: 1,
        seq: 2,
        pos: Point::new(10.0, 20.0),
    };
    assert!(b_session.send_datagram(&motion));
    match timeout(Duration::from_secs(5), a_events.recv())
        .await
        .unwrap()
        .unwrap()
    {
        SessionEvent::Datagram { msg, .. } => assert_eq!(msg, motion),
        other => panic!("unexpected {other:?}"),
    }

    // Unpairing drops the session on both sides.
    assert!(a.unpair(&b.id()).unwrap());
    assert!(a.active_sessions().is_empty());
    for events in [&mut a_events, &mut b_events] {
        match timeout(Duration::from_secs(10), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SessionEvent::Disconnected { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn changed_displays_reach_connected_peers_and_the_next_handshake() {
    let (a, b) = (
        node("screens-a", Os::Windows).await,
        node("screens-b", Os::MacOs).await,
    );
    let [(_a_events, _a_session), (mut b_events, b_session)] = connect(&a, &b).await;
    let screens = Screens {
        native_per_desk: 1.5,
        displays: vec![legato_proto::Display {
            id: 7,
            bounds: legato_proto::Rect::new(-2560.0, 0.0, 2560.0, 1440.0),
            pixel_scale: 1.0,
            ui_scale: 1.5,
            primary: true,
            name: "Reconnected monitor".into(),
        }],
    };
    a.update_screens(screens.clone());
    let event = timeout(Duration::from_secs(5), b_events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_matches!(
        event,
        SessionEvent::Control { peer, msg: Control::Screens(ref got) }
            if peer == a.id() && got == &screens
    );
    b_session.close();
    let reconnected = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(SessionEvent::Connected(s)) = b_events.recv().await {
                break s;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(reconnected.remote.screens, screens);
}

#[test]
fn adverts_round_trip_and_fit() {
    let mut config = NetConfig::for_this_machine("test");
    config.os = Os::MacOs;
    config.name = "Tommy's MacBook Pro | work".into();
    let text = advert(&config);
    assert_eq!(
        parse_advert(&text),
        Some((Some(Os::MacOs), "Tommy's MacBook Pro | work".into()))
    );
    config.name = "é".repeat(500);
    assert!(advert(&config).len() <= 245);
    assert_eq!(parse_advert("irohv1|mac|x"), None);
}

#[tokio::test]
async fn blobs_and_files_arrive_intact() {
    let (a, b) = (node("a", Os::Windows).await, node("b", Os::MacOs).await);
    let [(_a_events, a_session), (mut b_events, _b_session)] = connect(&a, &b).await;

    let blob: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    a_session.send_blob(legato_proto::blob::CLIPBOARD, blob.clone());
    match timeout(Duration::from_secs(10), b_events.recv())
        .await
        .unwrap()
        .unwrap()
    {
        SessionEvent::Blob {
            tag, data, peer, ..
        } => {
            assert_eq!(peer, a.id());
            assert_eq!(tag, legato_proto::blob::CLIPBOARD);
            assert_eq!(data, blob);
        }
        other => panic!("unexpected {other:?}"),
    }

    let contents: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7) as u8).collect();
    let header = legato_proto::FileHeader {
        batch: 1,
        name: "folder/photo.jpg".into(),
        size: Some(contents.len() as u64),
        count: 1,
        index: 0,
        purpose: legato_proto::FilePurpose::Send,
    };
    let mut sender = {
        let session = a_session.clone();
        let header = header.clone();
        let contents = contents.clone();
        tokio::spawn(async move { session.send_file(header, &mut contents.as_slice()).await })
    };
    let mut file = match timeout(Duration::from_secs(10), b_events.recv())
        .await
        .unwrap()
        .unwrap()
    {
        SessionEvent::File { file, .. } => file,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(file.header, header);
    let mut received = Vec::new();
    assert_eq!(
        file.recv(&mut received).await.unwrap(),
        contents.len() as u64
    );
    assert_eq!(received, contents);
    assert!(
        timeout(Duration::from_millis(50), &mut sender)
            .await
            .is_err(),
        "transport delivery is not a save acknowledgment"
    );
    file.complete(&Ok(())).await.unwrap();
    sender.await.unwrap().unwrap();
}

#[tokio::test]
async fn video_frames_arrive_in_order() {
    let (a, b) = (node("a", Os::MacOs).await, node("b", Os::Windows).await);
    let [(_a_events, a_session), (mut b_events, _b_session)] = connect(&a, &b).await;

    let frames: Vec<VideoFrame> = (0..20u32)
        .map(|i| VideoFrame {
            data: vec![i as u8; 1000 + i as usize * 5000],
            keyframe: i % 10 == 0,
            sender_time: Duration::from_micros(15_000 + u64::from(i) * 10),
            skipped: (i % 3) as u16,
            pts: Duration::from_micros(u64::from(i) * 16_667),
        })
        .collect();
    let sender = {
        let frames = frames.clone();
        tokio::spawn(async move {
            let mut video = a_session
                .open_video(77, legato_proto::video_track::MOVING)
                .await
                .unwrap();
            for f in &frames {
                video.send(f).await.unwrap();
            }
            video.finish();
        })
    };
    let mut video = match timeout(Duration::from_secs(10), b_events.recv())
        .await
        .unwrap()
        .unwrap()
    {
        SessionEvent::Video { peer, video } => {
            assert_eq!(peer, a.id());
            assert_eq!(video.track, legato_proto::video_track::MOVING);
            assert_eq!(video.generation, 77);
            video
        }
        other => panic!("unexpected {other:?}"),
    };
    for expected in &frames {
        let got = timeout(Duration::from_secs(10), video.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(&got, expected);
    }
    assert_eq!(video.next().await.unwrap(), None, "the stream ends cleanly");
    sender.await.unwrap();
}

async fn internet_node(dir: &std::path::Path, name: &str, os: Os) -> Net {
    let net = Net::start(NetConfig {
        store_dir: Some(dir.to_path_buf()),
        name: name.into(),
        os,
        app_version: "test".into(),
        relays: true,
        mdns: false,
    })
    .await
    .unwrap();
    timeout(Duration::from_secs(20), net.endpoint().online())
        .await
        .expect("reached a relay");
    net
}

/// Paired machines on different networks: after a restart neither knows where the other
/// is, so they must find each other through n0's DNS and connect through a relay.
#[tokio::test]
#[ignore = "uses n0's public relays and DNS"]
async fn paired_peers_find_each_other_without_the_local_network() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let (dir_a, dir_b) = (temp_dir("anywhere-a"), temp_dir("anywhere-b"));
    {
        let a = internet_node(&dir_a, "a", Os::Windows).await;
        let b = internet_node(&dir_b, "b", Os::MacOs).await;
        pair(&a, &b, true, true).await;
        a.clone().shutdown().await;
        b.clone().shutdown().await;
    }
    let a = internet_node(&dir_a, "a", Os::Windows).await;
    let b = internet_node(&dir_b, "b", Os::MacOs).await;
    let started = std::time::Instant::now();
    let mut a_events = a.start_sessions(hello(&a));
    let mut b_events = b.start_sessions(hello(&b));
    let wait = |events: &'static str| {
        move |r: Result<Option<SessionEvent>, _>| match r {
            Ok(Some(SessionEvent::Connected(s))) => s,
            other => panic!("{events}: {other:?}"),
        }
    };
    let a_session = wait("a")(timeout(Duration::from_secs(40), a_events.recv()).await);
    let _b_session = wait("b")(timeout(Duration::from_secs(40), b_events.recv()).await);
    eprintln!(
        "connected after {:?} via {:?}",
        started.elapsed(),
        a_session.path()
    );
}

/// One machine drops off and comes back at a new address (like switching Wi-Fi to a
/// hotspot) while the other keeps running. They must find each other again, whichever of
/// them is the one that dials.
#[tokio::test]
#[ignore = "uses n0's public relays and DNS"]
async fn a_peer_that_moves_networks_is_found_again() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    for move_the_dialer in [true, false] {
        let (dir_a, dir_b) = (temp_dir("move-a"), temp_dir("move-b"));
        let (a_id, b_id) = {
            let a = internet_node(&dir_a, "a", Os::Windows).await;
            let b = internet_node(&dir_b, "b", Os::MacOs).await;
            pair(&a, &b, true, true).await;
            let ids = (a.id(), b.id());
            a.clone().shutdown().await;
            b.clone().shutdown().await;
            ids
        };
        let a_dials = a_id.as_bytes() < b_id.as_bytes();
        let (stay_dir, moving_dir) = if a_dials == move_the_dialer {
            (&dir_b, &dir_a)
        } else {
            (&dir_a, &dir_b)
        };
        let role = if move_the_dialer {
            "dialer"
        } else {
            "listener"
        };
        let connected = |r: Result<Option<SessionEvent>, _>, what: &str| match r {
            Ok(Some(SessionEvent::Connected(s))) => s,
            other => panic!("moving the {role}: {what}: {other:?}"),
        };

        let stay = internet_node(stay_dir, "stay", Os::Windows).await;
        let mut stay_events = stay.start_sessions(hello(&stay));
        let before = internet_node(moving_dir, "moving", Os::MacOs).await;
        let mut before_events = before.start_sessions(hello(&before));
        connected(
            timeout(Duration::from_secs(40), before_events.recv()).await,
            "first connect",
        );
        connected(
            timeout(Duration::from_secs(40), stay_events.recv()).await,
            "first connect",
        );

        before.clone().shutdown().await;
        match timeout(Duration::from_secs(20), stay_events.recv()).await {
            Ok(Some(SessionEvent::Disconnected { .. })) => {}
            other => panic!("moving the {role}: expected a disconnect, got {other:?}"),
        }
        let started = std::time::Instant::now();
        let after = internet_node(moving_dir, "moving", Os::MacOs).await;
        let _after_events = after.start_sessions(hello(&after));
        let s = connected(
            timeout(Duration::from_secs(90), stay_events.recv()).await,
            "reconnect",
        );
        eprintln!(
            "moving the {role}: reconnected after {:?} via {:?}",
            started.elapsed(),
            s.path()
        );
        stay.shutdown().await;
        after.shutdown().await;
    }
}

/// Not a test: a paired device in its own process, for tests that need to freeze one.
/// Runs only when `LEGATO_HELPER_DIR` is set.
#[tokio::test]
#[ignore = "helper process for a_peer_that_vanishes_silently_is_found_again"]
async fn helper_node() {
    let Some(dir) = std::env::var_os("LEGATO_HELPER_DIR") else {
        return;
    };
    let net = internet_node(std::path::Path::new(&dir), "moving", Os::MacOs).await;
    let mut events = net.start_sessions(hello(&net));
    while let Some(event) = events.recv().await {
        if let SessionEvent::Connected(_) = event {
            println!("helper connected");
        }
    }
}

/// Like switching the Mac from Wi-Fi to a hotspot: the old connection isn't closed, it
/// just stops answering (a frozen process), and the device reappears elsewhere (a new
/// process with the same identity). The machine that stayed must find it again.
#[cfg(unix)]
#[tokio::test]
#[ignore = "uses n0's public relays and DNS, and runs helper processes"]
async fn a_peer_that_vanishes_silently_is_found_again() {
    use std::process::{Child, Command, Stdio};
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let spawn = |dir: &std::path::Path| -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "tests::helper_node", "--nocapture"])
            .env("LEGATO_HELPER_DIR", dir)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let signal = |child: &Child, sig: &str| {
        Command::new("kill")
            .args([sig, &child.id().to_string()])
            .status()
            .unwrap();
    };
    for move_the_dialer in [false, true] {
        let (dir_a, dir_b) = (temp_dir("vanish-a"), temp_dir("vanish-b"));
        let (a_id, b_id) = {
            let a = internet_node(&dir_a, "a", Os::Windows).await;
            let b = internet_node(&dir_b, "b", Os::MacOs).await;
            pair(&a, &b, true, true).await;
            let ids = (a.id(), b.id());
            a.clone().shutdown().await;
            b.clone().shutdown().await;
            ids
        };
        let a_dials = a_id.as_bytes() < b_id.as_bytes();
        let (stay_dir, moving_dir) = if a_dials == move_the_dialer {
            (&dir_b, &dir_a)
        } else {
            (&dir_a, &dir_b)
        };
        let role = if move_the_dialer {
            "dialer"
        } else {
            "listener"
        };

        let stay = internet_node(stay_dir, "stay", Os::Windows).await;
        let mut stay_events = stay.start_sessions(hello(&stay));
        let mut before = spawn(moving_dir);
        match timeout(Duration::from_secs(60), stay_events.recv()).await {
            Ok(Some(SessionEvent::Connected(_))) => {}
            other => panic!("moving the {role}: first connect: {other:?}"),
        }
        // It drops off the network without a word.
        signal(&before, "-STOP");
        match timeout(Duration::from_secs(30), stay_events.recv()).await {
            Ok(Some(SessionEvent::Disconnected { .. })) => {}
            other => panic!("moving the {role}: expected a disconnect, got {other:?}"),
        }
        // And turns up somewhere else.
        let started = std::time::Instant::now();
        let mut after = spawn(moving_dir);
        let result = timeout(Duration::from_secs(90), stay_events.recv()).await;
        for child in [&mut before, &mut after] {
            signal(child, "-KILL");
            let _ = child.wait();
        }
        match result {
            Ok(Some(SessionEvent::Connected(s))) => eprintln!(
                "moving the {role}: reconnected after {:?} via {:?}",
                started.elapsed(),
                s.path()
            ),
            other => panic!(
                "moving the {role}: no reconnect after {:?}: {other:?}",
                started.elapsed()
            ),
        }
        stay.shutdown().await;
    }
}

#[tokio::test]
async fn failed_pairing_changes_preserve_allow_list_and_live_session() {
    let (a, b) = (
        node("save-a", Os::Windows).await,
        node("save-b", Os::MacOs).await,
    );
    let [(_ae, session), (mut be, _bs)] = connect(&a, &b).await;
    let blocker = a.store().dir().join("peers.tmp");
    std::fs::create_dir(&blocker).unwrap();
    assert!(a.unpair(&b.id()).is_err());
    assert!(a.shared.allowed.read().unwrap().contains(&b.id()));
    assert_eq!(a.paired_peers().len(), 1);
    assert!(session.send(Control::Leave));
    assert_matches!(
        timeout(Duration::from_secs(5), be.recv()).await.unwrap(),
        Some(SessionEvent::Control {
            msg: Control::Leave,
            ..
        })
    );
    let new = PeerInfo {
        id: iroh::SecretKey::generate().public(),
        name: "new".into(),
        os: Os::MacOs,
        app_version: "test".into(),
    };
    assert!(a.shared.add_paired(&new).is_err());
    assert!(!a.shared.allowed.read().unwrap().contains(&new.id));
    assert_eq!(a.paired_peers().len(), 1);
    std::fs::remove_dir(blocker).unwrap();
    assert!(a.unpair(&b.id()).unwrap());
    assert!(!a.shared.allowed.read().unwrap().contains(&b.id()));
    assert!(a.paired_peers().is_empty());
    assert_matches!(
        timeout(Duration::from_secs(5), be.recv()).await.unwrap(),
        Some(SessionEvent::Disconnected { .. })
    );
}

/// No session or pairing traffic arrives within `wait`.
async fn assert_quiet(events: &mut mpsc::UnboundedReceiver<SessionEvent>, wait: Duration) {
    if let Ok(event) = timeout(wait, events.recv()).await {
        panic!("unexpected session event {event:?}");
    }
}

#[tokio::test]
async fn pairing_again_keeps_the_running_session() {
    let (a, b) = (
        node("repair-a", Os::Windows).await,
        node("repair-b", Os::MacOs).await,
    );
    let [(mut ae, _), (mut be, _)] = connect(&a, &b).await;
    // E.g. after unpairing on only one side: the other side still has the peer paired.
    pair(&a, &b, true, true).await;
    // A second dial loop would connect again at once and replace the session, over
    // and over.
    assert_quiet(&mut ae, Duration::from_secs(3)).await;
    assert_quiet(&mut be, Duration::from_millis(100)).await;
}

#[tokio::test]
async fn buffered_events_cannot_publish_after_input_only_reconnect() {
    use legato_proto::features::*;

    let (dialer, listener, mut events) = raw_peer().await;
    timeout(Duration::from_secs(10), async {
        let (_old, mut send, _recv) = greet(&dialer, &listener).await;
        crate::framing::write_frame(&mut send, &SUPPORTED)
            .await
            .unwrap();
        let reader = next_connected(&mut events).await;
        let clipboard = || SessionEvent::Blob {
            peer: dialer.id(),
            tag: legato_proto::blob::CLIPBOARD,
            generation: 1,
            data: vec![42],
        };
        reader.publish(clipboard());
        assert_matches!(events.recv().await, Some(SessionEvent::Blob { .. }));

        // Hold a fully read event across a real session replacement. Its
        // originating connection had clipboard permission, the new one doesn't.
        let delayed = clipboard();
        let (_new, mut send, _recv) = greet(&dialer, &listener).await;
        let mut offer = SUPPORTED.to_vec();
        offer.retain(|v| matches!(v.feature, INPUT | LAYOUT));
        crate::framing::write_frame(&mut send, &offer)
            .await
            .unwrap();
        assert_matches!(events.recv().await, Some(SessionEvent::Disconnected { .. }));
        let current = next_connected(&mut events).await;
        assert!(!current.features.supports(CLIPBOARD));
        assert!(!reader.is_active());
        assert!(current.is_active());
        reader.publish(delayed);
        reader.publish(SessionEvent::Control {
            peer: dialer.id(),
            msg: Control::Leave,
        });
        reader.publish(SessionEvent::Datagram {
            peer: dialer.id(),
            msg: legato_proto::Datagram::Pointer {
                seq: 1,
                pos: legato_proto::Point::default(),
            },
        });
        reader.publish(SessionEvent::PathChanged {
            peer: dialer.id(),
            path: None,
        });
        assert_matches!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stale_handshakes_cannot_replace_a_session_or_report_issues() {
    use legato_proto::features::SUPPORTED;

    for restart in [false, true] {
        let (dialer, listener, mut events) = raw_peer().await;
        timeout(Duration::from_secs(10), async {
            let (old, mut delayed, _recv) = greet(&dialer, &listener).await;
            if restart {
                events = listener.start_sessions(hello(&listener));
            }
            let (bad, mut incompatible, _recv) = greet(&dialer, &listener).await;
            let (_new, mut send, _recv) = greet(&dialer, &listener).await;
            crate::framing::write_frame(&mut send, &SUPPORTED)
                .await
                .unwrap();
            let live = next_connected(&mut events).await;
            crate::framing::write_frame(&mut delayed, &SUPPORTED)
                .await
                .unwrap();
            old.closed().await;
            crate::framing::write_frame(&mut incompatible, &SUPPORTED[1..].to_vec())
                .await
                .unwrap();
            incompatible.finish().unwrap();
            bad.closed().await;
            send.write_all(&Control::Leave.encode(live.features).unwrap())
                .await
                .unwrap();
            assert_matches!(
                events.recv().await,
                Some(SessionEvent::Control {
                    msg: Control::Leave,
                    ..
                })
            );
            assert!(live.is_active());
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_replaced_session_is_reported_disconnected_before_the_new_one() {
    let (a, b) = (
        node("replace-a", Os::Windows).await,
        node("replace-b", Os::MacOs).await,
    );
    let [(mut ae, _), (mut be, _)] = connect(&a, &b).await;
    let (dialer, peer) = if a.id().as_bytes() < b.id().as_bytes() {
        (&a, b.id())
    } else {
        (&b, a.id())
    };
    // A second connection, as when a restarted peer dials before the old one times out.
    let shared = dialer.shared.clone();
    let endpoint = shared.endpoint.get().unwrap().clone();
    tokio::spawn(async move {
        let _ = session::dial(&shared, &endpoint, peer, None).await;
    });
    // Whichever side registers the new connection first closes the old one itself (and
    // used to report nothing); the other may see the old one closed by its peer first.
    // Either way: exactly one disconnect, then the new session.
    for events in [&mut ae, &mut be] {
        assert_matches!(
            timeout(Duration::from_secs(10), events.recv())
                .await
                .unwrap(),
            Some(SessionEvent::Disconnected { .. })
        );
        next_connected(events).await;
    }
    assert_quiet(&mut ae, Duration::from_millis(500)).await;
    assert_quiet(&mut be, Duration::from_millis(100)).await;
}

#[tokio::test]
async fn protocol_mismatch_is_reported_once_on_both_sides() {
    let (a, b) = (
        node("mismatch-a", Os::Windows).await,
        node("mismatch-b", Os::MacOs).await,
    );
    pair(&a, &b, true, true).await;
    a.remember(b.addr());
    b.remember(a.addr());

    let mut hello_a = hello(&a);
    hello_a.protocol = legato_proto::PROTOCOL_VERSION - 1;
    hello_a.app_version = "0.2.0".into();
    let mut hello_b = hello(&b);
    hello_b.protocol = legato_proto::PROTOCOL_VERSION + 1;
    hello_b.app_version = "0.4.0".into();

    let mut ae = a.start_sessions(hello_a);
    let mut be = b.start_sessions(hello_b);

    let a_event = timeout(Duration::from_secs(10), ae.recv())
        .await
        .unwrap()
        .unwrap();
    assert_matches!(
        a_event,
        SessionEvent::PeerIssue {
            peer,
            issue: PeerIssue::ProtocolMismatch {
                peer_protocol,
                ref peer_version,
                our_protocol,
            },
        } if peer == b.id()
            && peer_protocol == legato_proto::PROTOCOL_VERSION + 1
            && peer_version == "0.4.0"
            && our_protocol == legato_proto::PROTOCOL_VERSION
    );

    let b_event = timeout(Duration::from_secs(10), be.recv())
        .await
        .unwrap()
        .unwrap();
    assert_matches!(
        b_event,
        SessionEvent::PeerIssue {
            peer,
            issue: PeerIssue::ProtocolMismatch {
                peer_protocol,
                ref peer_version,
                our_protocol,
            },
        } if peer == a.id()
            && peer_protocol == legato_proto::PROTOCOL_VERSION - 1
            && peer_version == "0.2.0"
            && our_protocol == legato_proto::PROTOCOL_VERSION
    );

    // Subsequent backoff retries do not spam duplicate issues.
    assert_quiet(&mut ae, Duration::from_millis(2500)).await;
    assert_quiet(&mut be, Duration::from_millis(100)).await;
}

#[tokio::test]
async fn one_sided_unpair_reports_not_paired_while_connected_and_when_dialing() {
    // Part 1: unpairing an active session notifies the remaining peer, regardless of
    // whether the dialer or the listener unpairs.
    for dialer_unpairs in [true, false] {
        let (a, b) = (
            node("unpair-live-a", Os::Windows).await,
            node("unpair-live-b", Os::MacOs).await,
        );
        let [(mut ae, _), (mut be, _)] = connect(&a, &b).await;
        let a_is_dialer = a.id().as_bytes() < b.id().as_bytes();
        let (unpairing, remaining, unpairing_events, remaining_events) =
            if a_is_dialer == dialer_unpairs {
                (&a, &b, &mut ae, &mut be)
            } else {
                (&b, &a, &mut be, &mut ae)
            };
        assert!(unpairing.unpair(&remaining.id()).unwrap());

        assert_matches!(
            timeout(Duration::from_secs(10), unpairing_events.recv())
                .await
                .unwrap(),
            Some(SessionEvent::Disconnected { peer, .. }) if peer == remaining.id()
        );
        assert_quiet(unpairing_events, Duration::from_millis(300)).await;

        assert_matches!(
            timeout(Duration::from_secs(10), remaining_events.recv())
                .await
                .unwrap(),
            Some(SessionEvent::Disconnected { peer, ref reason })
                if peer == unpairing.id() && reason.contains("unpaired")
        );
        assert_matches!(
            timeout(Duration::from_secs(5), remaining_events.recv())
                .await
                .unwrap(),
            Some(SessionEvent::PeerIssue {
                peer,
                issue: PeerIssue::NotPaired,
            }) if peer == unpairing.id()
        );
    }

    // Part 2: dialing a peer that already unpaired us reports NotPaired once.
    let (c, d) = (
        node("unpair-dial-c", Os::Windows).await,
        node("unpair-dial-d", Os::MacOs).await,
    );
    let (dialer, listener) = if c.id().as_bytes() < d.id().as_bytes() {
        (&c, &d)
    } else {
        (&d, &c)
    };
    pair(dialer, listener, true, true).await;
    dialer.remember(listener.addr());
    assert!(listener.unpair(&dialer.id()).unwrap());

    let _le = listener.start_sessions(hello(listener));
    let mut de = dialer.start_sessions(hello(dialer));
    assert_matches!(
        timeout(Duration::from_secs(10), de.recv()).await.unwrap(),
        Some(SessionEvent::PeerIssue {
            peer,
            issue: PeerIssue::NotPaired,
        }) if peer == listener.id()
    );
    assert_quiet(&mut de, Duration::from_millis(2500)).await;
}

#[tokio::test]
async fn remember_wakes_sleeping_dialer_and_unpair_aborts_it() {
    let (a, b) = (
        node("wake-a", Os::Windows).await,
        node("wake-b", Os::MacOs).await,
    );
    let (dialer, listener) = if a.id().as_bytes() < b.id().as_bytes() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    pair(dialer, listener, true, true).await;
    // Start sessions without knowing listener's address so the dialer fails and enters
    // backoff sleep (1 s -> 2 s -> 4 s).
    let mut le = listener.start_sessions(hello(listener));
    let mut de = dialer.start_sessions(hello(dialer));
    tokio::time::sleep(Duration::from_millis(3300)).await;
    // Now the dialer is in its 4-second backoff sleep; learning the address wakes it at once.
    let started = std::time::Instant::now();
    dialer.remember(listener.addr());
    let _s = next_connected(&mut de).await;
    let _ls = next_connected(&mut le).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "expected instant wake, took {:?}",
        started.elapsed()
    );

    // Unpairing aborts and removes the dialer immediately rather than leaving it sleeping.
    assert!(dialer.unpair(&listener.id()).unwrap());
    {
        let hub = dialer.shared.sessions.lock().unwrap();
        assert!(hub.as_ref().unwrap().dialers.is_empty());
    }
}

#[tokio::test]
async fn truncated_blob_is_rejected_without_dropping_the_session() {
    let (a, b) = (
        node("blob-a", Os::Windows).await,
        node("blob-b", Os::MacOs).await,
    );
    let [(_ae, a_session), (mut be, _b_session)] = connect(&a, &b).await;

    // Send a clipboard blob claiming 100 bytes, but finish after only 5 bytes.
    let mut send = a_session.conn.open_uni().await.unwrap();
    send.write_all(&[legato_proto::blob::CLIPBOARD])
        .await
        .unwrap();
    send.write_all(&1u64.to_le_bytes()).await.unwrap();
    send.write_all(&100u64.to_le_bytes()).await.unwrap();
    send.write_all(b"short").await.unwrap();
    send.finish().unwrap();

    // The truncated blob must not be delivered, and subsequent valid blobs still arrive.
    a_session.send_blob(legato_proto::blob::CLIPBOARD, b"complete".to_vec());
    let event = timeout(Duration::from_secs(5), be.recv())
        .await
        .unwrap()
        .unwrap();
    assert_matches!(
        event,
        SessionEvent::Blob { tag, ref data, .. }
            if tag == legato_proto::blob::CLIPBOARD && data == b"complete"
    );
}

#[test]
fn clipboard_orders_blobs_and_file_batches_across_local_edits_and_reconnects() {
    let a = iroh::SecretKey::from_bytes(&[1; 32]).public();
    let b = iroh::SecretKey::from_bytes(&[2; 32]).public();
    let order = session::ClipboardOrder::default();
    assert!(order.begin(a, 10, true));
    assert!(order.begin(a, 10, true), "same batch");
    assert!(order.begin(a, 11, false));
    assert!(!order.current(a, 10));
    assert!(!order.begin(a, 10, true), "late file header");
    assert!(!order.begin(a, 11, false), "duplicate blob");
    assert!(order.begin(b, 1, true), "independent counter");
    assert!(!order.current(a, 11));
    assert!(order.current(b, 1));
    order.invalidate(); // local copy or disabling sharing
    assert!(!order.current(b, 1));
    assert!(!order.begin(b, 1, true));
    assert!(!order.begin(a, 10, false));
    assert!(order.begin(b, 2, true));
    order.cancel(b, 2);
    assert!(!order.current(b, 2));
    assert!(!order.begin(b, 2, true), "late header after cancellation");
    assert!(order.begin(b, 3, true));
    order.disconnected(a);
    assert!(order.current(b, 3));
    assert!(order.begin(a, 1, false), "counter can restart on reconnect");
    assert!(!order.current(b, 3));
    order.disconnected(a);
    assert!(!order.current(a, 1));
}

#[tokio::test]
async fn a_stalled_blob_cannot_overwrite_a_newer_copy_or_a_local_edit() {
    let (a, b) = (
        node("copy-a", Os::Windows).await,
        node("copy-b", Os::MacOs).await,
    );
    let [(_ae, sender), (mut events, receiver)] = connect(&a, &b).await;
    timeout(Duration::from_secs(10), async {
        for generation in [1u64, 3] {
            let mut slow = sender.conn.open_uni().await.unwrap();
            slow.write_all(&[legato_proto::blob::CLIPBOARD]).await.unwrap();
            slow.write_all(&generation.to_le_bytes()).await.unwrap();
            slow.write_all(&3u64.to_le_bytes()).await.unwrap();
            while !receiver.current_copy(generation) {
                tokio::task::yield_now().await;
            }
            if generation == 1 {
                let mut fast = sender.conn.open_uni().await.unwrap();
                fast.write_all(&[legato_proto::blob::CLIPBOARD]).await.unwrap();
                fast.write_all(&2u64.to_le_bytes()).await.unwrap();
                fast.write_all(&3u64.to_le_bytes()).await.unwrap();
                fast.write_all(b"new").await.unwrap();
                fast.finish().unwrap();
                assert_matches!(events.recv().await, Some(SessionEvent::Blob { generation: 2, data, .. }) if data == b"new");
            } else {
                b.invalidate_clipboard();
            }
            assert!(!receiver.current_copy(generation));
            slow.write_all(b"old").await.unwrap();
            slow.finish().unwrap();
            slow.stopped().await.unwrap();
        }
        assert_quiet(&mut events, Duration::from_millis(100)).await;
    }).await.unwrap();
}

#[tokio::test]
async fn superseded_clipboard_blob_is_replaced_by_newest() {
    let (a, b) = (
        node("blob-latest-a", Os::Windows).await,
        node("blob-latest-b", Os::MacOs).await,
    );
    let [(_ae, a_session), (mut be, receiver)] = connect(&a, &b).await;

    // Occupy all receiver blob slots so the next blob stays in flight long enough to be
    // superseded deterministically.
    let mut blockers = Vec::new();
    for index in 0..session::MAX_CONCURRENT_BLOBS {
        let mut send = a_session.conn.open_uni().await.unwrap();
        send.write_all(&[legato_proto::blob::CLIPBOARD])
            .await
            .unwrap();
        send.write_all(&(index as u64 + 1).to_le_bytes())
            .await
            .unwrap();
        send.write_all(&100u64.to_le_bytes()).await.unwrap();
        blockers.push(send);
        timeout(Duration::from_secs(5), async {
            while !receiver.current_copy(index as u64 + 1) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    // Queue a large stale payload (exceeding the initial QUIC stream window so it remains
    // in flight), then supersede it twice before unblocking the receiver.
    a_session.send_blob(legato_proto::blob::CLIPBOARD, vec![0xAA; 4 * 1024 * 1024]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    a_session.send_blob(legato_proto::blob::CLIPBOARD, b"middle".to_vec());
    a_session.send_blob(legato_proto::blob::CLIPBOARD, b"newest".to_vec());

    for mut send in blockers {
        let _ = send.reset(1u32.into());
    }

    let event = timeout(Duration::from_secs(10), be.recv())
        .await
        .unwrap()
        .unwrap();
    assert_matches!(
        event,
        SessionEvent::Blob { tag, ref data, .. }
            if tag == legato_proto::blob::CLIPBOARD && data == b"newest"
    );
    assert_quiet(&mut be, Duration::from_millis(400)).await;
}

#[tokio::test]
async fn pairing_protocol_mismatch_reports_version_and_recovers() {
    // Part 1: acceptor sends its own Hello before closing on mismatch, and resets busy
    // state so a later valid pairing still succeeds.
    let (a, b) = (
        node("pair-mismatch-a", Os::Windows).await,
        node("pair-mismatch-b", Os::MacOs).await,
    );
    let mut incoming = b.listen_for_pairing();
    let conn = a.endpoint().connect(b.addr(), PAIR_ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    crate::framing::write_frame(
        &mut send,
        &legato_proto::Pair::Hello {
            protocol: legato_proto::PROTOCOL_VERSION + 1,
            app_version: "0.9.0".into(),
            name: "future".into(),
            os: Os::Windows,
        },
    )
    .await
    .unwrap();
    let reply: legato_proto::Pair = timeout(
        Duration::from_secs(5),
        crate::framing::expect_frame(&mut recv),
    )
    .await
    .unwrap()
    .unwrap();
    assert_matches!(
        reply,
        legato_proto::Pair::Hello { protocol, ref name, .. }
            if protocol == legato_proto::PROTOCOL_VERSION && name == "pair-mismatch-b"
    );
    conn.close(0u32.into(), b"protocol mismatch");
    assert!(
        timeout(Duration::from_millis(200), incoming.recv())
            .await
            .is_err(),
        "mismatched pairing must not prompt the user"
    );
    drop(incoming);

    // Wait briefly for the acceptor handler to finish and clear `pairing_busy`, then pair normally.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (oa, ob) = pair(&a, &b, true, true).await;
    assert!(matches!(oa, PairOutcome::Paired(_)));
    assert!(matches!(ob, PairOutcome::Paired(_)));

    // Part 2: initiator preserves the friendly version-mismatch error even if the remote
    // peer closes the connection immediately after sending its mismatched Hello.
    let mismatch_peer = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .alpns(vec![PAIR_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let peer_addr = mismatch_peer.addr();
    let server = tokio::spawn(async move {
        let incoming = mismatch_peer.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let _theirs: legato_proto::Pair = crate::framing::expect_frame(&mut recv).await.unwrap();
        crate::framing::write_frame(
            &mut send,
            &legato_proto::Pair::Hello {
                protocol: legato_proto::PROTOCOL_VERSION + 2,
                app_version: "0.9.0".into(),
                name: "future".into(),
                os: Os::MacOs,
            },
        )
        .await
        .unwrap();
        send.finish().unwrap();
        let _ = timeout(Duration::from_secs(2), conn.closed()).await;
        mismatch_peer.close().await;
    });

    let err = a.pair(peer_addr).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("Legato 0.9.0") && msg.contains("Update both to the same version"),
        "expected version mismatch error, got: {msg}"
    );
    server.await.unwrap();
}

#[test]
fn next_dial_wait_uses_long_backoff_for_persistent_issues() {
    let mut backoff = session::MIN_BACKOFF;
    let mut waits = Vec::new();
    for _ in 0..6 {
        let (wait, next) = session::next_dial_wait(backoff, Duration::from_secs(1), false);
        waits.push(wait);
        backoff = next;
    }
    assert_eq!(
        waits,
        vec![
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
            Duration::from_secs(10),
            Duration::from_secs(10),
        ]
    );
    // Long-lived sessions reset backoff back to MIN_BACKOFF.
    let (wait, next) = session::next_dial_wait(backoff, Duration::from_secs(31), false);
    assert_eq!(wait, session::MIN_BACKOFF);
    assert_eq!(next, Duration::from_secs(2));

    // Active peer issues wait ISSUE_BACKOFF (60 s).
    let (wait, _) = session::next_dial_wait(session::MIN_BACKOFF, Duration::from_secs(1), true);
    assert_eq!(wait, session::ISSUE_BACKOFF);
}

#[tokio::test]
async fn wake_all_wakes_offline_dialer_and_skips_unpaired_issue() {
    let (a, b) = (
        node("relay-wake-a", Os::Windows).await,
        node("relay-wake-b", Os::MacOs).await,
    );
    let (dialer, listener) = if a.id().as_bytes() < b.id().as_bytes() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    pair(dialer, listener, true, true).await;

    // Start without listener's address so dialer enters backoff sleep (1 s -> 2 s -> 4 s).
    let mut le = listener.start_sessions(hello(listener));
    let mut de = dialer.start_sessions(hello(dialer));
    tokio::time::sleep(Duration::from_millis(3300)).await;

    // Add listener's address directly to MemoryLookup without calling `remember()` so we
    // specifically test `hub.wake_all()` (the relay-reconnect wakeup path).
    dialer.memory.add_endpoint_info(listener.addr());
    let started = std::time::Instant::now();
    dialer
        .shared
        .sessions
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .wake_all();
    let _s = next_connected(&mut de).await;
    let _ls = next_connected(&mut le).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "expected wake_all to wake sleeping dialer immediately, took {:?}",
        started.elapsed()
    );

    // Part 2: when a peer has a NotPaired issue, wake_all / wake_discovered do not wake
    // its dialer while it is in ISSUE_BACKOFF.
    let (c, d) = (
        node("relay-skip-c", Os::Windows).await,
        node("relay-skip-d", Os::MacOs).await,
    );
    let (dialer, listener) = if c.id().as_bytes() < d.id().as_bytes() {
        (&c, &d)
    } else {
        (&d, &c)
    };
    pair(dialer, listener, true, true).await;
    dialer.remember(listener.addr());
    assert!(listener.unpair(&dialer.id()).unwrap());

    let mut le = listener.start_sessions(hello(listener));
    let mut de = dialer.start_sessions(hello(dialer));
    assert_matches!(
        timeout(Duration::from_secs(10), de.recv()).await.unwrap(),
        Some(SessionEvent::PeerIssue {
            peer,
            issue: PeerIssue::NotPaired,
        }) if peer == listener.id()
    );

    // Re-add dialer on listener's allow-list without re-pairing on dialer so a dial
    // attempt would succeed immediately if wake_all/wake_discovered woke it.
    listener.shared.allowed.write().unwrap().insert(dialer.id());
    {
        let hub = dialer.shared.sessions.lock().unwrap();
        let hub = hub.as_ref().unwrap();
        hub.wake_all();
        hub.wake_discovered(&listener.id());
    }
    assert_quiet(&mut de, Duration::from_millis(500)).await;
    assert_quiet(&mut le, Duration::from_millis(100)).await;

    // Explicit `add_peer` (as happens on re-pair) clears the issue and wakes immediately.
    session::add_peer(&dialer.shared, dialer.endpoint(), listener.id());
    let _ds = next_connected(&mut de).await;
    let _ls = next_connected(&mut le).await;
}

#[tokio::test]
async fn incoming_files_enforce_stall_timeout_and_concurrency_limit() {
    let (a, b) = (
        node("file-limit-a", Os::MacOs).await,
        node("file-limit-b", Os::Windows).await,
    );
    let [(_ae, a_session), (mut be, _b_session)] = connect(&a, &b).await;

    // 1. A stalled sender mid-file trips IncomingFile::recv_with_timeout instead of hanging.
    let (mut writer, mut reader) = tokio::io::duplex(64);
    tokio::io::AsyncWriteExt::write_all(&mut writer, b"part")
        .await
        .unwrap();
    let header = legato_proto::FileHeader {
        batch: 99,
        name: "stalled.bin".into(),
        size: Some(1024),
        count: 1,
        index: 0,
        purpose: legato_proto::FilePurpose::Send,
    };
    let sender = {
        let a_session = a_session.clone();
        tokio::spawn(async move { a_session.send_file(header, &mut reader).await })
    };
    let mut file = match timeout(Duration::from_secs(5), be.recv())
        .await
        .unwrap()
        .unwrap()
    {
        SessionEvent::File { file, .. } => file,
        other => panic!("unexpected {other:?}"),
    };
    let mut out = Vec::new();
    let err = file
        .recv_with_timeout(&mut out, Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("timed out"),
        "expected stall timeout error, got: {err:#}"
    );
    file.complete(&Err(err)).await.unwrap();
    assert!(
        timeout(Duration::from_secs(5), sender)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    drop(writer);

    // 2. Incoming files are capped at MAX_CONCURRENT_FILES until earlier files complete.
    let total = session::MAX_CONCURRENT_FILES + 2;
    let mut send_tasks = Vec::new();
    for i in 0..total {
        let a_session = a_session.clone();
        let h = legato_proto::FileHeader {
            batch: 100,
            name: format!("f{i}.bin"),
            size: Some(300 * 1024),
            count: total as u32,
            index: i as u32,
            purpose: legato_proto::FilePurpose::Send,
        };
        send_tasks.push(tokio::spawn(async move {
            let data = vec![i as u8; 300 * 1024];
            a_session.send_file(h, &mut data.as_slice()).await
        }));
    }

    let mut held = Vec::new();
    for _ in 0..session::MAX_CONCURRENT_FILES {
        match timeout(Duration::from_secs(10), be.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SessionEvent::File { file, .. } => held.push(file),
            other => panic!("unexpected {other:?}"),
        }
    }
    // No more than MAX_CONCURRENT_FILES should be admitted until a slot is released.
    assert_quiet(&mut be, Duration::from_millis(200)).await;

    // Drain held files; releasing permits admits the remaining 2 files.
    for mut file in held {
        let expected = file.header.index as u8;
        let mut buf = Vec::new();
        assert_eq!(file.recv(&mut buf).await.unwrap(), 300 * 1024);
        assert!(buf.iter().all(|&b| b == expected));
        file.complete(&Ok(())).await.unwrap();
    }
    for _ in 0..2 {
        match timeout(Duration::from_secs(10), be.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SessionEvent::File { mut file, .. } => {
                let expected = file.header.index as u8;
                let mut buf = Vec::new();
                assert_eq!(file.recv(&mut buf).await.unwrap(), 300 * 1024);
                assert!(buf.iter().all(|&b| b == expected));
                file.complete(&Ok(())).await.unwrap();
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    for task in send_tasks {
        task.await.unwrap().unwrap();
    }
}

#[test]
fn relay_drops_are_only_warned_about_when_they_last() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut log = RelayLog::default();
    // Nothing is lost before the first relay connects.
    assert_eq!(log.update(at(0), None), None);
    assert_eq!(log.deadline(), None);
    let reachable = |url: &str| Some(RelayNote::Reachable(url.into()));
    assert_eq!(log.update(at(100), Some("a")), reachable("a"));

    // A blip: back on the same relay before the grace period is over.
    assert_eq!(log.update(at(1_000), None), None);
    assert_eq!(log.deadline(), Some(at(1_000) + RELAY_GRACE));
    let blip = RelayNote::Blip(Duration::from_millis(125));
    assert_eq!(log.update(at(1_125), Some("a")), Some(blip));
    assert_eq!(log.deadline(), None);

    // A quick move to another relay is worth knowing.
    assert_eq!(log.update(at(2_000), None), None);
    assert_eq!(log.update(at(2_100), Some("b")), reachable("b"));

    // A real outage is warned about once, and its end says how long it lasted.
    assert_eq!(log.update(at(5_000), None), None);
    assert_eq!(log.overdue(), RelayNote::Lost);
    assert_eq!(log.deadline(), None);
    let back = RelayNote::Back("b".into(), Duration::from_secs(60));
    assert_eq!(log.update(at(65_000), Some("b")), Some(back));

    // The next loss gets its own grace period.
    assert_eq!(log.update(at(70_000), None), None);
    assert_eq!(log.deadline(), Some(at(70_000) + RELAY_GRACE));
}

#[tokio::test]
async fn desktop_offers_audio_to_live_pairings_without_restarting_other_sessions() {
    let desktop = |n: &Net| n.start_sessions_with_audio(hello(n), AudioOffer::AllPaired);
    let a = node("desktop", Os::MacOs).await;
    let b = node("first", Os::Windows).await;
    let c = node("later", Os::Windows).await;
    pair(&a, &b, true, true).await;
    a.remember(b.addr());
    b.remember(a.addr());
    let mut ae = desktop(&a);
    let mut be = desktop(&b);
    let first = next_connected(&mut ae).await;
    assert!(next_connected(&mut be).await.audio().is_some());

    pair(&a, &c, true, true).await;
    let mut ce = desktop(&c);
    a.remember(c.addr());
    c.remember(a.addr());
    assert!(next_connected(&mut ce).await.audio().is_some());
    let later = next_connected(&mut ae).await;
    assert_eq!(later.peer, c.id());
    assert!(later.audio().is_some());
    assert!(first.is_active());
}

#[tokio::test]
async fn only_mutually_selected_peers_can_exchange_audio_alongside_input() {
    use legato_proto::audio::{Header, Signal};
    use std::num::NonZeroU64;

    let a = node("audio-source", Os::Windows).await;
    let b = node("audio-output", Os::MacOs).await;
    let c = node("input-only", Os::Windows).await;
    pair(&a, &b, true, true).await;
    pair(&b, &c, true, true).await;
    for peer in [&a, &c] {
        peer.remember(b.addr());
        b.remember(peer.addr());
    }
    let mut ae = a.start_sessions_with_audio(hello(&a), AudioOffer::Only(HashSet::from([b.id()])));
    let mut be = b.start_sessions_with_audio(hello(&b), AudioOffer::Only(HashSet::from([a.id()])));
    let mut ce = c.start_sessions_with_audio(hello(&c), AudioOffer::Only(HashSet::from([b.id()])));
    let ab = next_connected(&mut ae).await;
    let cb = next_connected(&mut ce).await;
    let mut ba = next_connected(&mut be).await;
    let mut bc = next_connected(&mut be).await;
    if ba.peer != a.id() {
        std::mem::swap(&mut ba, &mut bc);
    }
    let id = NonZeroU64::new(9).unwrap();
    let header = Header {
        stream: id,
        seq: 33,
    };
    for session in [&bc, &cb] {
        assert!(session.audio().is_none());
        assert!(!session.send(Control::Audio(Signal::Offer(id))));
        assert!(session.send_audio(header, &[2]).is_err());
    }
    assert!(ab.send(Control::Audio(Signal::Offer(id))));
    // The next reliable control acts as a barrier and must bypass audio.
    assert!(ab.send(Control::Yield));
    timeout(Duration::from_secs(5), async {
        assert_matches!(
            be.recv().await,
            Some(SessionEvent::Control {
                msg: Control::Yield,
                ..
            })
        );
        let inbox = ba.audio().unwrap();
        assert_eq!(inbox.next_signal().unwrap(), Some(Signal::Offer(id)));
        assert!(ab.send_audio(header, &[7; 300]).unwrap());
        // Bad audio is dropped without ending the session.
        ab.conn
            .send_datagram(bytes::Bytes::from_static(&[legato_proto::audio::TAG]))
            .unwrap();
        let motion = Datagram::Pointer {
            seq: 2,
            pos: Point::new(42., 70.),
        };
        assert!(ab.send_datagram(&motion));
        assert_matches!(be.recv().await, Some(SessionEvent::Datagram { msg, .. }) if msg == motion);
        let packet = loop {
            if let Some(packet) = inbox.next_packet() {
                break packet;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(packet.header, header);
        assert_eq!(&packet.opus[..], &[7; 300]);
        assert!(inbox.next_packet().is_none());
    })
    .await
    .unwrap();
    // A retained worker handle cannot send through a retired connection.
    a.stop_sessions();
    assert!(ab.is_closed());
    assert!(!ab.send(Control::Audio(Signal::Started(id))));
    assert!(ab.send_audio(header, &[7; 300]).is_err());
}
