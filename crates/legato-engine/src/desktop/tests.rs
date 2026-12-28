use std::sync::Arc;

use legato_net::{NetConfig, PeerIssue, Store};
use tokio::time::timeout;

use super::*;

const LIMIT: Duration = Duration::from_secs(5);

async fn desktop(dir: &std::path::Path, name: &str) -> Arc<Engine> {
    Engine::open(NetConfig {
        name: name.into(),
        store_dir: Some(dir.join(name)),
        os: Os::MacOs,
        app_version: "test".into(),
        relays: false,
        mdns: false,
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn paused_desktops_see_current_facts_and_transfers_survive_the_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
    Store::open(dir.path().join("Mac"))
        .unwrap()
        .add_peer(id, "PC".into(), Os::Windows)
        .unwrap();
    let engine = desktop(dir.path(), "Mac").await;
    let mut slow = engine.desktop_updates();
    engine.publish(Status::Sharing(true));
    engine.publish(Status::PeerIssue {
        id,
        issue: PeerIssue::NotPaired,
    });
    assert!(matches!(
        engine.desktop().paired[0].connection,
        Connection::Issue(_)
    ));
    let connected = Status::PeerConnected {
        id,
        name: "PC".into(),
        os: Os::Windows,
        path: Some((PathKind::Relay, Duration::from_millis(45))),
    };
    engine.publish(connected.clone());
    engine.publish(Status::Controlling(Some(id)));
    engine.publish(Status::PeerPlacedUs {
        id,
        offset: Some(Point::new(20., 10.)),
    });
    engine.publish(Status::FileTransferFailed {
        peer: id,
        sending: true,
        reason: "Disk full".into(),
    });
    for ms in (1..=512).rev() {
        engine.publish(Status::PeerPathChanged {
            id,
            path: Some((PathKind::Direct, Duration::from_millis(ms))),
        });
    }
    assert_eq!(
        slow.borrow_and_update().paired[0].connection,
        Connection::Connected(Some((PathKind::Direct, Duration::from_millis(1))))
    );
    engine.publish(Status::PeerDisconnected {
        id,
        name: "PC".into(),
        reason: "closed".into(),
    });
    engine.publish(connected);
    let late = engine.desktop_updates();
    let state = slow.borrow_and_update().clone();
    assert_eq!(state, *late.borrow());
    assert!(state.paired[0].connected());
    assert_eq!(state.active, None);
    assert!(state.placed_us.is_empty());
    engine.publish(Status::Sharing(false));
    assert_eq!(slow.borrow().paired[0].connection, Connection::Offline);
    assert!(
        matches!(timeout(LIMIT, engine.next_notification()).await.unwrap(), Notification::TransferFailed(s) if s.contains("PC") && s.contains("Disk full"))
    );
    assert!(!slow.borrow().sharing);
}

#[tokio::test]
async fn closing_the_dialog_refuses_new_requests_but_preserves_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let a = desktop(dir.path(), "a").await;
    let b = desktop(dir.path(), "b").await;
    let refused = async || {
        let err = a.net.pair(b.net.addr()).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("not in pairing mode"),
            "{err:#}"
        );
    };
    refused().await;
    b.listen_for_pairing(true);
    b.listen_for_pairing(true);
    let mut updates = b.desktop_updates();
    let attempt = a.net.pair(b.net.addr()).await.unwrap();
    let state = timeout(LIMIT, updates.wait_for(|s| s.pairing.is_some()))
        .await
        .unwrap()
        .unwrap()
        .clone();
    let pairing = state.pairing.unwrap();
    assert!(pairing.incoming && pairing.name == "a");
    assert_eq!(pairing.code, Some(attempt.code));
    b.listen_for_pairing(false);
    assert!(b.desktop().pairing.is_some());
    b.confirm_pair(false).unwrap();
    drop(attempt);
    refused().await;
}

#[tokio::test]
async fn cancel_invalidates_a_late_result_and_stops_a_waiting_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let a = desktop(dir.path(), "a").await;
    let b = desktop(dir.path(), "b").await;
    a.net.remember(b.net.addr());
    let mut incoming = b.net.listen_for_pairing();
    // Cancel synchronously, before the outgoing task gets its first poll.
    a.pair(b.net.id()).unwrap();
    assert_eq!(a.desktop().pairing.unwrap().stage, Stage::Connecting);
    a.confirm_pair(false).unwrap();
    assert!(a.desktop().pairing.is_none());
    let mut updates = a.desktop_updates();
    a.pair(b.net.id()).unwrap();
    let _pending = timeout(LIMIT, incoming.recv()).await.unwrap().unwrap();
    timeout(
        LIMIT,
        updates.wait_for(|s| {
            s.pairing
                .as_ref()
                .is_some_and(|p| p.stage == Stage::Confirm)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    a.confirm_pair(true).unwrap();
    assert_eq!(a.desktop().pairing.unwrap().stage, Stage::Waiting);
    a.confirm_pair(false).unwrap();
    tokio::task::yield_now().await;
    assert!(a.desktop().pairing.is_none());
    assert!(a.confirm_pair(true).is_err());
    assert!(a.net.paired_peers().is_empty());
}
