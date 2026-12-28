use iced::futures::StreamExt;
use std::assert_matches;
use std::time::Duration;
use tokio::time::timeout;

use super::*;
use legato_engine::config::Remap;

async fn app() -> (tempfile::TempDir, App) {
    app_with_peers(&[]).await
}

async fn app_with_peers(peers: &[EndpointId]) -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let store = legato_net::Store::open(dir.path()).unwrap();
    for id in peers {
        store
            .add_peer(*id, format!("Peer {id}"), legato_proto::Os::MacOs)
            .unwrap();
    }
    let engine = Engine::start(Some(dir.path().into()), "test")
        .await
        .unwrap();
    (dir, App::new(engine))
}

#[tokio::test]
async fn reopening_the_same_display_ignores_old_window_and_end_notifications() {
    let (_dir, mut app) = app().await;
    let peer = iroh::SecretKey::from_bytes(&[11; 32]).public();
    let old = window::Id::unique();
    let current = window::Id::unique();
    app.viewer = Some(Viewer {
        generation: 2,
        peer,
        window: current,
        pictures: app.engine.viewer_frames(),
        cursor: app.engine.viewer_cursor(),
        showing: false,
        repaint: None,
        stats: None,
        fullscreen: false,
        full_screen_on_open: false,
        scale: 1.,
        position: Some(iced::Point::ORIGIN),
        size: Some(Size::new(1280., 720.)),
        changes: 3,
        asked: (640, 360),
    });
    app.model.viewing = Some(peer);
    for message in [
        Message::ViewerShowing(Some(1)),
        Message::ViewerSettled(old, 3),
        Message::WindowClosed(old),
        Message::Notification(Notification::ExtendEnded {
            id: peer,
            generation: 1,
            reason: "old failure".into(),
        }),
    ] {
        let _ = app.update(message);
    }
    let view = app.viewer.as_ref().unwrap();
    assert_eq!(view.window, current);
    assert_eq!(view.asked, (640, 360));
    assert!(!view.showing);
    assert_eq!(app.model.viewing, Some(peer));
    let _ = app.update(Message::Notification(Notification::ExtendEnded {
        id: peer,
        generation: 2,
        reason: String::new(),
    }));
    assert!(app.viewer.is_none() && app.model.viewing.is_none());
}

#[tokio::test]
async fn the_first_picture_after_reopen_wakes_the_view_even_if_close_was_coalesced() {
    let frame = |generation| {
        Arc::new(legato_engine::Picture {
            generation,
            uploads: Default::default(),
            nv12: legato_screen::Nv12 {
                width: 2,
                height: 2,
                stride: 2,
                data: vec![0; 6],
            },
            decoded_at: std::time::Instant::now(),
            mac: Duration::ZERO,
            network: Duration::ZERO,
            decode: Duration::ZERO,
        })
    };
    let (tx, rx) = tokio::sync::watch::channel(Some(frame(1)));
    let mut stream = std::pin::pin!(frame_updates(rx));
    assert_matches!(stream.next().await, Some(Message::ViewerShowing(Some(1))));
    tx.send_replace(None);
    tx.send_replace(Some(frame(2)));
    assert_matches!(
        timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap(),
        Some(Message::ViewerShowing(Some(2)))
    );
}

#[tokio::test]
async fn transfer_failures_survive_navigation_and_success_until_dismissed() {
    let peer = iroh::SecretKey::from_bytes(&[11; 32]).public();
    let (_dir, mut app) = app_with_peers(&[peer]).await;
    let failure =
        Notification::TransferFailed("Couldn't send files to Studio PC: Disk full".into());
    for _ in 0..2 {
        let _ = app.update(Message::Notification(failure.clone()));
    }
    assert_eq!(app.model.transfer_failures.len(), 1);
    let text = app.model.transfer_failures[0].clone();
    assert!(text.contains("Disk full") && text.contains("Studio PC"));
    let _ = app.update(Message::Notification(Notification::TransferFailed(
        "Couldn't receive files from Studio PC: Permission denied".into(),
    )));
    let _ = app.update(Message::Notification(Notification::Notice(
        "Sent 42 bytes to Studio PC".into(),
    )));
    let _ = app.update(Message::DismissNotice);
    for page in [Page::Devices, Page::Settings, Page::Arrangement] {
        let _ = app.update(Message::Page(page));
        let mut ui = iced_test::simulator(view::root(&app.model));
        assert!(ui.find(text.clone()).unwrap().visible_bounds().is_some());
    }
    let _ = app.update(Message::DismissTransferFailure(text.clone()));
    assert_eq!(app.model.transfer_failures.len(), 1);
    assert!(app.model.transfer_failures[0].contains("receive files from"));
    // A fresh occurrence of an acknowledged failure must be shown again.
    let _ = app.update(Message::Notification(failure));
    assert_eq!(app.model.transfer_failures.len(), 2);
    // Immediate send failures use the same persistent feedback.
    let _ = app.update(Message::FilesPicked(peer, vec!["missing-file".into()]));
    assert!(
        app.model
            .transfer_failures
            .iter()
            .any(|p| p.contains("sharing isn't running"))
    );
}

#[tokio::test]
async fn local_settings_preserve_a_newer_peer_policy_before_the_ui_refreshes() {
    let (_dir, mut app) = app().await;
    let peer = iroh::SecretKey::from_bytes(&[11; 32]).public();
    let messages = [
        Message::Remap(false),
        Message::InvertWheel(true),
        Message::Clipboard(false),
        Message::Stats(true),
        Message::SaveSettings,
    ];
    for (n, message) in messages.into_iter().enumerate() {
        app.engine
            .update_config(|c| {
                c.control.controller = Some(peer);
                c.control.updated_at = 100 + n as u64;
            })
            .unwrap();
        if matches!(message, Message::SaveSettings) {
            let _ = app.update(Message::PushDistance(55.0));
        }
        let _ = app.update(message);
        let config = app.engine.config();
        assert_eq!(config.control.controller, Some(peer));
        assert_eq!(config.control.updated_at, 100 + n as u64);
        assert_eq!(app.model.config, config);
        assert_eq!(
            legato_engine::config::load(app.engine.net()).unwrap(),
            config
        );
    }
    let config = app.engine.config();
    assert_eq!(config.keys.remap, Remap::None);
    assert!(config.scrolling.invert_wheel && config.extend.stats);
    assert!(!config.clipboard.enabled);
    assert_eq!(config.switching.push_distance, 55.0);
}

#[tokio::test]
async fn config_subscription_refreshes_the_ui_without_overwriting_drafts() {
    let (_dir, mut app) = app().await;
    let peer = iroh::SecretKey::from_bytes(&[11; 32]).public();
    let mut stream = std::pin::pin!(config_stream(&EngineRef(app.engine.clone())));
    let next = timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    let _ = app.update(next);
    let _ = app.update(Message::PushDistance(65.0));
    let mut options =
        model::DisplayOptions::from_config(app.engine.net().id(), &app.model.config.extend);
    options.fps = 120;
    let _ = app.update(Message::DisplayOptionsChanged(options.clone()));
    app.engine
        .update_config(|c| {
            c.control.controller = Some(peer);
            c.control.updated_at = 200;
            c.extend.stats = true;
        })
        .unwrap();
    let queued = timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    // A config notification queued before our edit must not roll that edit back.
    let _ = app.update(Message::InvertWheel(true));
    let _ = app.update(queued);
    assert_eq!(app.model.config, app.engine.config());
    assert_eq!(app.model.config.control.controller, Some(peer));
    assert_eq!(app.model.push_distance, Some(65.0));
    assert_eq!(app.model.display_options, Some(options));
    let _ = app.update(Message::SaveSettings);
    assert_eq!(app.engine.config().switching.push_distance, 65.0);
    assert_eq!(app.model.push_distance, None);
    // Committing the display dialog edits only its fields, even if another setting
    // changed after the dialog was opened. Sharing is off, so no viewer opens here.
    app.engine
        .update_config(|c| {
            c.extend.stats = false;
            c.control.updated_at = 300;
        })
        .unwrap();
    let _ = app.update(Message::DisplayOptionsDone(true));
    assert_eq!(app.engine.config().extend.fps, 120);
    assert!(!app.engine.config().extend.stats);
    assert_eq!(app.engine.config().control.updated_at, 300);
}

#[tokio::test]
async fn failed_ui_saves_restore_committed_values_and_show_the_error() {
    let (dir, mut app) = app().await;
    let before = app.engine.config();
    std::fs::create_dir(legato_engine::config::path(dir.path())).unwrap();
    let _ = app.update(Message::InvertWheel(!before.scrolling.invert_wheel));
    assert_eq!(app.engine.config(), before);
    assert_eq!(app.model.config, before);
    assert!(
        app.model
            .notice
            .as_ref()
            .unwrap()
            .1
            .contains("Couldn't save settings")
    );
    let _ = app.update(Message::DisplayOptions(app.engine.net().id()));
    let options = app.model.display_options.clone();
    let _ = app.update(Message::DisplayOptionsDone(true));
    assert!(
        app.model.display_options_open,
        "failed saves keep the dialog editable"
    );
    assert_eq!(app.model.display_options, options);
    assert_eq!(app.engine.config(), before);
}

#[tokio::test]
async fn choosing_a_controller_always_advances_the_latest_policy() {
    let (_dir, mut app) = app().await;
    let future = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 100;
    app.engine
        .update_config(|c| c.control.updated_at = future)
        .unwrap();
    let _ = app.update(Message::ControlMode(Some(app.engine.net().id())));
    assert_eq!(app.engine.config().control.updated_at, future + 1);
    let _ = app.update(Message::ControlMode(None));
    assert_eq!(app.engine.config().control.updated_at, future + 2);
    assert_eq!(app.engine.config().control.controller, None);
}

#[tokio::test]
async fn failed_unpair_keeps_the_device_and_its_arrangement_for_retry() {
    let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
    let (dir, mut app) = app_with_peers(&[id]).await;
    app.engine
        .update_config(|c| {
            c.neighbors.insert(
                id,
                legato_engine::config::Position::Anchored {
                    side: legato_core::Side::Below,
                    display: 1,
                    align: Default::default(),
                    nudge: 0.0,
                },
            );
        })
        .unwrap();
    let before = app.engine.config();
    let blocker = dir.path().join("peers.tmp");
    std::fs::create_dir(&blocker).unwrap();
    let _ = app.update(Message::Unpair(id));
    let _ = app.update(Message::ConfirmUnpair(true));
    assert!(app.model.desktop.paired(&id).is_some());
    assert_eq!(app.engine.config(), before);
    assert!(
        app.model
            .notice
            .as_ref()
            .unwrap()
            .1
            .contains("Couldn't unpair")
    );
    std::fs::remove_dir(blocker).unwrap();
    let _ = app.update(Message::Unpair(id));
    let _ = app.update(Message::ConfirmUnpair(true));
    assert!(app.model.desktop.paired(&id).is_none());
    assert!(app.engine.config().neighbors.is_empty());
}

#[tokio::test]
async fn unpair_requires_confirmation_and_removes_only_the_selected_peer() {
    let peers = [7, 8].map(|n| iroh::SecretKey::from_bytes(&[n; 32]).public());
    let (_dir, mut app) = app_with_peers(&peers).await;
    for id in peers {
        app.engine
            .update_config(|c| {
                c.neighbors.insert(
                    id,
                    legato_engine::config::Position::Anchored {
                        side: legato_core::Side::Below,
                        display: 1,
                        align: Default::default(),
                        nudge: 0.0,
                    },
                );
            })
            .unwrap();
    }
    let before = app.engine.config();
    let _ = app.update(Message::Unpair(peers[0]));
    assert!(app.model.unpair_open);
    assert_eq!(app.model.desktop.paired.len(), 2);
    let _ = app.update(Message::ConfirmUnpair(false));
    assert!(!app.model.unpair_open);
    // A stale confirm after cancellation must not remove anything.
    let _ = app.update(Message::ConfirmUnpair(true));
    assert_eq!(app.model.desktop.paired.len(), 2);
    assert_eq!(app.engine.config(), before);
    let _ = app.update(Message::Unpair(peers[1]));
    let _ = app.update(Message::ConfirmUnpair(true));
    assert!(!app.model.unpair_open);
    assert!(app.model.desktop.paired(&peers[0]).is_some());
    assert!(app.model.desktop.paired(&peers[1]).is_none());
    let config = legato_engine::config::load(app.engine.net()).unwrap();
    assert_eq!(config.neighbors.len(), 1);
    assert!(config.neighbors.contains_key(&peers[0]));
    let _ = app.update(Message::Unpair(peers[1]));
    assert!(!app.model.unpair_open);
}

#[tokio::test]
async fn watch_subscription_delivers_initial_and_latest_values_then_closes() {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let mut stream = std::pin::pin!(watch_stream(rx, |value| Message::Stats(*value)));
    assert_matches!(stream.next().await, Some(Message::Stats(false)));
    // These updates must neither deadlock on a retained read guard nor replay every
    // intermediate value when the UI next polls the subscription.
    tx.send_replace(true);
    tx.send_replace(false);
    tx.send_replace(true);
    assert_matches!(stream.next().await, Some(Message::Stats(true)));
    drop(tx);
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn key_mappings_are_added_from_a_key_press_replaced_and_removed() {
    use legato_core::keymap::usage;
    use legato_engine::config::{Key, KeyMapping, Target};
    let (_dir, mut app) = app().await;
    let window = iced::window::Id::unique();
    let viewer = iced::window::Id::unique();
    app.window = Some(window);
    let add = |app: &mut App, to: u16| {
        let _ = app.update(Message::AddKeyMapping);
        assert!(app.model.key_mapping_open);
        let draft = app.model.key_mapping.clone().unwrap();
        assert!(draft.listening && draft.from.is_none());
        let _ = app.update(Message::KeyMappingChanged(model::KeyMappingDraft {
            target: Target::Mac,
            ..draft
        }));
        // Not keys pressed in another window, like the Mac display's viewer.
        let _ = app.update(Message::KeyMappingPressed(viewer, usage::LEFT_SHIFT));
        let _ = app.update(Message::KeyMappingPressed(window, usage::RIGHT_CTRL));
        // Only the first key press is taken.
        let _ = app.update(Message::KeyMappingPressed(window, usage::LEFT_CTRL));
        let draft = app.model.key_mapping.clone().unwrap();
        assert_eq!(draft.from, Some(usage::RIGHT_CTRL));
        assert!(!draft.listening);
        let _ = app.update(Message::KeyMappingChanged(model::KeyMappingDraft {
            to: Some(to),
            ..draft
        }));
        let _ = app.update(Message::KeyMappingDone(true));
        assert!(!app.model.key_mapping_open);
    };
    let mapping = |to| KeyMapping {
        target: Target::Mac,
        from: Key(usage::RIGHT_CTRL),
        to: Key(to),
    };

    add(&mut app, usage::LEFT_GUI);
    assert_eq!(app.model.config.keys.mappings, [mapping(usage::LEFT_GUI)]);
    // The same key on the same kind of machine replaces the older mapping.
    add(&mut app, usage::FN);
    assert_eq!(app.model.config.keys.mappings, [mapping(usage::FN)]);
    assert_eq!(
        legato_engine::config::load(app.engine.net()).unwrap(),
        app.engine.config()
    );

    // Cancelling adds nothing, and a key press after closing changes nothing.
    let _ = app.update(Message::AddKeyMapping);
    let _ = app.update(Message::KeyMappingDone(false));
    let _ = app.update(Message::KeyMappingPressed(window, usage::LEFT_SHIFT));
    assert_eq!(app.model.key_mapping.as_ref().unwrap().from, None);
    assert_eq!(app.engine.config().keys.mappings, [mapping(usage::FN)]);

    // While it waits for a new key, there's nothing to add.
    let _ = app.update(Message::AddKeyMapping);
    let draft = model::KeyMappingDraft {
        target: Target::Mac,
        from: Some(usage::LEFT_ALT),
        to: Some(usage::FN),
        listening: true,
    };
    assert_eq!(draft.mapping(), None);
    let _ = app.update(Message::KeyMappingChanged(draft));
    let _ = app.update(Message::KeyMappingDone(true));
    assert_eq!(app.engine.config().keys.mappings, [mapping(usage::FN)]);

    // Closing the window stops listening for a key.
    let _ = app.update(Message::AddKeyMapping);
    let _ = app.update(Message::WindowClosed(window));
    assert!(!app.model.key_mapping_open);

    // Removing goes by the mapping shown, even if the list changed since.
    app.engine
        .update_config(|c| {
            c.keys.mappings.insert(
                0,
                KeyMapping {
                    target: Target::Windows,
                    from: Key(usage::CAPS_LOCK),
                    to: Key(usage::LEFT_CTRL),
                },
            )
        })
        .unwrap();
    let _ = app.update(Message::RemoveKeyMapping(mapping(usage::FN)));
    assert_eq!(
        app.engine.config().keys.mappings,
        [KeyMapping {
            target: Target::Windows,
            from: Key(usage::CAPS_LOCK),
            to: Key(usage::LEFT_CTRL),
        }]
    );
    assert_eq!(app.model.config, app.engine.config());
}

#[tokio::test]
async fn audio_and_diagnostics_follow_the_main_window_and_finish_work_after_close() {
    let (_dir, mut app) = app().await;
    let main = window::Id::unique();
    app.window = Some(main);
    let idle = app.subscription().units();
    let _ = app.update(Message::Tray(tray::Event::OpenAudio));
    assert_eq!(app.model.page, Page::Audio);
    assert_eq!(app.subscription().units(), idle + 1);
    let _ = app.update(Message::Minimized(main, true));
    assert_eq!(app.subscription().units(), idle);
    let _ = app.update(Message::Minimized(main, false));
    assert_eq!(app.subscription().units(), idle + 1);

    // Inspect the tasks without running native enumeration or writing a report.
    assert_eq!(app.update(Message::AudioPicker(true)).units(), 1);
    assert!(app.model.audio.refreshing());
    assert_eq!(app.update(Message::Audio(Command::Refresh)).units(), 0);
    let _ = app.update(Message::WindowClosed(main));
    assert_eq!(app.subscription().units(), idle);
    assert!(!app.model.audio.picker_open);
    let _ = app.update(Message::AudioComplete(Err("No audio service".into())));
    assert_eq!(app.model.audio.error.as_deref(), Some("No audio service"));
    assert!(!app.model.audio.refreshing());

    app.window = Some(main);
    let _ = app.update(Message::Page(Page::Diagnostics));
    assert_eq!(app.subscription().units(), idle + 1);
    let mut stream = std::pin::pin!(diagnostics_stream(&EngineRef(app.engine.clone())));
    assert_matches!(stream.next().await, Some(Message::DiagnosticsChanged));
    assert_eq!(app.update(Message::SaveDiagnostics).units(), 1);
    assert_eq!(app.update(Message::SaveDiagnostics).units(), 0);
    let _ = app.update(Message::WindowClosed(main));
    assert_eq!(app.subscription().units(), idle);
    let _ = app.update(Message::DiagnosticsSaved(Ok("report.json".into())));
    assert_eq!(app.model.report, Report::Saved("report.json".into()));
}
