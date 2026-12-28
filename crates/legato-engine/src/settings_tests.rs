use std::sync::mpsc;

use super::*;
use crate::test_id as id;

#[tokio::test]
async fn startup_migrates_offline_placements_without_changing_pairings_or_follow_mode() {
    let dir = tempfile::tempdir().unwrap();
    let store = legato_net::store::Store::open(dir.path()).unwrap();
    let local = store.identity().unwrap().public();
    let peer = store.add_peer(id(1), "Mac".into(), Os::MacOs).unwrap();
    std::fs::write(
        config::path(dir.path()),
        "[[neighbor]]\npeer = '8'\nside = 'below'\ndisplay = 2\n[control]\nupdated_at = 33",
    )
    .unwrap();
    let engine = Engine::start(Some(dir.path().into()), "test")
        .await
        .unwrap();
    let config = engine.config();
    assert!(config.neighbors.contains_key(&peer.id));
    assert_eq!(config.control.controller, None);
    assert_eq!(config.control.updated_at, 33);
    assert_eq!(engine.net().id(), local);
    let reopened = legato_net::store::Store::open(dir.path()).unwrap();
    assert_eq!(reopened.peers(), [peer]);
}

#[tokio::test]
async fn concurrent_settings_edits_keep_every_change_and_match_disk() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::start(Some(dir.path().into()), "test")
        .await
        .unwrap();
    let before = engine.config().extend.bitrate_mbps;
    let mut changes = engine.config_updates();
    let barrier = std::sync::Barrier::new(12);
    std::thread::scope(|scope| {
        for _ in 0..12 {
            let engine = &engine;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..3 {
                    engine
                        .update_config(|c| c.extend.bitrate_mbps += 1)
                        .unwrap();
                }
            });
        }
    });
    assert_eq!(engine.config().extend.bitrate_mbps, before + 36);
    assert!(changes.has_changed().unwrap());
    assert_eq!(*changes.borrow_and_update(), engine.config());
    assert_eq!(config::load(engine.net()).unwrap(), engine.config());
}

#[tokio::test]
async fn old_peer_policies_cannot_replace_newer_committed_settings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::start(Some(dir.path().into()), "test")
        .await
        .unwrap();
    let mode = |controller: EndpointId, updated_at| legato_proto::ControlMode {
        controller: Some(controller.to_string()),
        updated_at,
    };
    engine.apply_control_mode(mode(id(1), 10), || true).unwrap();
    // The sharing loop could still have the old snapshot while a local edit commits.
    engine
        .update_config(|c| {
            c.control.controller = Some(engine.net().id());
            c.control.updated_at = 30;
        })
        .unwrap();
    let changes = engine.config_updates();
    engine.apply_control_mode(mode(id(2), 20), || true).unwrap();
    assert!(!changes.has_changed().unwrap());
    assert_eq!(engine.config().control.controller, Some(engine.net().id()));
    engine.apply_control_mode(mode(id(3), 40), || true).unwrap();
    assert!(changes.has_changed().unwrap());
    assert_eq!(engine.config().control.controller, Some(id(3)));
    assert_eq!(config::load(engine.net()).unwrap(), engine.config());
}

#[tokio::test]
async fn a_wire_prefix_cannot_replace_a_designated_controller() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::start(Some(dir.path().into()), "test")
        .await
        .unwrap();
    engine
        .update_config(|c| c.control.controller = Some(id(1)))
        .unwrap();
    let before = engine.config();
    let mode = legato_proto::ControlMode {
        controller: Some(engine.net().id().fmt_short().to_string()),
        updated_at: 99,
    };
    assert!(engine.apply_control_mode(mode, || true).is_err());
    assert_eq!(engine.config(), before);
    assert_eq!(config::load(engine.net()).unwrap(), before);
}

#[tokio::test]
async fn competing_controller_changes_converge_in_every_delivery_order() {
    let mode = |id: Option<EndpointId>, updated_at| legato_proto::ControlMode {
        controller: id.map(|id| id.to_string()),
        updated_at,
    };
    let mut ids = [id(1), id(2)];
    ids.sort_by_key(ToString::to_string);
    let [a, b] = ids;
    let changes = [mode(None, 42), mode(Some(a), 42), mode(Some(b), 42)];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start(Some(dir.path().into()), "test")
            .await
            .unwrap();
        for index in order {
            engine
                .apply_control_mode(changes[index].clone(), || true)
                .unwrap();
        }
        let control = engine.config().control;
        assert_eq!(control.updated_at, 42);
        assert!(control.allows(b));
        assert!(!control.allows(a));
        assert_eq!(config::load(engine.net()).unwrap().control, control);

        // Relays repeat the winning value without inventing a new change.
        let updates = engine.config_updates();
        for change in &changes {
            engine.apply_control_mode(change.clone(), || true).unwrap();
        }
        engine.apply_control_mode(mode(None, 99), || false).unwrap();
        assert!(!updates.has_changed().unwrap());
        engine.apply_control_mode(mode(None, 43), || true).unwrap();
        let control = engine.config().control;
        assert!(control.allows(a) && control.allows(b));
        assert_eq!(config::load(engine.net()).unwrap().control, control);
    }
}

#[tokio::test]
async fn a_failed_save_does_not_publish_or_change_the_committed_config() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::start(Some(dir.path().into()), "test")
        .await
        .unwrap();
    engine
        .update_config(|c| c.scrolling.invert_wheel = true)
        .unwrap();
    let before = engine.config();
    let changes = engine.config_updates();
    let path = config::path(dir.path());
    // A directory at the destination forces persist to fail on every supported OS.
    let old = dir.path().join("previous.toml");
    std::fs::rename(&path, &old).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("keep"), "untouched").unwrap();
    assert!(
        engine
            .update_config(|c| c.clipboard.enabled = false)
            .is_err()
    );
    assert_eq!(engine.config(), before);
    assert!(!changes.has_changed().unwrap());
    assert_eq!(
        std::fs::read_to_string(path.join("keep")).unwrap(),
        "untouched"
    );
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::rename(old, path).unwrap();
    assert_eq!(config::load(engine.net()).unwrap(), before);
    assert!(
        !std::fs::read_dir(dir.path()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp"))
    );
}

#[test]
fn replacing_settings_preserves_open_readers_and_publishes_the_new_file() {
    use std::io::Read;

    let dir = tempfile::tempdir().unwrap();
    let before = Config::default();
    config::save(dir.path(), &before).unwrap();
    let mut reader = std::fs::File::open(config::path(dir.path())).unwrap();
    let mut after = before.clone();
    after.extend.bitrate_mbps += 1;
    // Keep the old file open throughout the replacement, not just opportunistically
    // as in the concurrent-reader test. Old and new readers see complete versions.
    config::save(dir.path(), &after).unwrap();
    assert_eq!(
        config::load_from(dir.path(), id(1), &Default::default()).unwrap(),
        after
    );
    let mut old_text = String::new();
    reader.read_to_string(&mut old_text).unwrap();
    let mut old: toml::Table = toml::from_str(&old_text).unwrap();
    old.remove("version");
    assert_eq!(old.try_into::<Config>().unwrap(), before);
    drop(reader);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        let attrs = std::fs::metadata(config::path(dir.path()))
            .unwrap()
            .file_attributes();
        assert_eq!(attrs & FILE_ATTRIBUTE_TEMPORARY, 0);
    }
}

#[test]
fn readers_only_see_complete_settings_during_atomic_replacements() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.keys.mappings = vec![
        config::KeyMapping {
            target: config::Target::Mac,
            from: config::Key(legato_core::keymap::usage::RIGHT_CTRL),
            to: config::Key(legato_core::keymap::usage::FN),
        };
        256
    ];
    let initial = config.clone();
    config::save(dir.path(), &config).unwrap();
    let path = dir.path();
    let read = || config::load_from(path, id(1), &Default::default()).unwrap();
    std::thread::scope(|scope| {
        // Channel disconnection releases either side if the other panics. A barrier
        // and stop flag can leave scope waiting forever, hiding the actual failure.
        let (started, ready) = mpsc::channel();
        let (stop, stopping) = mpsc::channel::<()>();
        let reader = scope.spawn(move || {
            assert_eq!(read(), initial);
            started.send(()).unwrap();
            while matches!(stopping.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                assert_eq!(read().keys.mappings, initial.keys.mappings);
            }
        });
        ready.recv().unwrap();
        for n in 0..20 {
            config.control.updated_at = n;
            config::save(dir.path(), &config).unwrap();
        }
        drop(stop);
        reader.join().unwrap();
    });
    assert_eq!(read(), config);
}
