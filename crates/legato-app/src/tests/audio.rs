use legato_engine::audio::{Command, Source, Speaker, State};

use super::*;

fn receiver() -> Model {
    let mut m = model(Page::Audio);
    m.audio.state = State {
        selected: Some("usb:headphones".into()),
        outputs: vec![
            Speaker {
                id: "usb:headphones".into(),
                name: "Headphones · STUDIO-PC".into(),
                available: true,
                remote: false,
            },
            Speaker {
                id: "monitor".into(),
                name: "HDMI monitor · STUDIO-PC".into(),
                ..Default::default()
            },
            Speaker {
                id: "peer:mac".into(),
                name: "Tommy's MacBook Pro · MacBook Pro Speakers".into(),
                available: true,
                remote: true,
            },
        ],
        sources: vec![
            Source {
                id: "source:mac".into(),
                name: "Tommy's MacBook Pro".into(),
                selectable: true,
                enabled: true,
                active: true,
                volume: 78,
                level: 42,
                ..Default::default()
            },
            Source {
                id: "this".into(),
                name: "STUDIO-PC".into(),
                local: true,
                selectable: true,
                volume: 100,
                ..Default::default()
            },
        ],
        remember: false,
        status: "Playing audio from one computer".into(),
    };
    m
}

#[test]
fn picker_shows_consent_before_selecting_and_disables_missing_outputs() {
    let mut m = receiver();
    let mut ui = simulator(crate::view::root(&m));
    ui.click("Change output…").unwrap();
    assert_eq!(
        ui.into_messages()
            .filter(|msg| matches!(msg, Message::AudioPicker(true)))
            .count(),
        1
    );
    m.audio.picker_open = true;
    let mut ui = sized_simulator((920.0, 640.0), crate::view::root(&m));
    snapshot(&mut ui, "audio-picker");
    let notice = ui.find("Choosing this device sends it your system audio, including calls. Playback continues on this PC.").unwrap();
    assert_eq!(notice.visible_bounds(), Some(notice.bounds()));
    ui.click("HDMI monitor · STUDIO-PC (unavailable)").unwrap();
    ui.click("Tommy's MacBook Pro · MacBook Pro Speakers")
        .unwrap();
    let commands = ui
        .into_messages()
        .filter_map(|msg| match msg {
            Message::Audio(cmd) => Some(cmd),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        commands,
        [Command::Select {
            id: "peer:mac".into()
        }]
    );

    let mut ui = sized_simulator((640.0, 480.0), crate::view::root(&m));
    ui.click("Refresh outputs").unwrap();
    ui.click("Off").unwrap();
    let messages = ui.into_messages().collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|msg| matches!(msg, Message::Audio(Command::Refresh)))
    );
    assert!(
        messages
            .iter()
            .any(|msg| matches!(msg, Message::Audio(Command::Off)))
    );
}

#[test]
fn receiver_controls_use_source_ids_and_commit_volume_on_release() {
    let m = receiver();
    let mut ui = sized_simulator((920.0, 640.0), crate::view::root(&m));
    snapshot(&mut ui, "audio-mixer");
    assert!(ui.find("78%").is_ok() && ui.find("Level").is_ok());
    let volume = ui.find("Volume").unwrap().bounds();
    let percentage = ui.find("78%").unwrap().bounds();
    ui.point_at((
        (volume.x + volume.width + percentage.x) / 2.0,
        volume.center_y(),
    ));
    ui.simulate(iced_test::simulator::click());
    for label in [
        "Mute",
        "Tommy's MacBook Pro",
        "Mirror this PC into the mix",
        "Remember this arrangement",
        "Retry",
        "Turn off",
    ] {
        let target = ui.click(label).unwrap();
        assert_eq!(target.visible_bounds(), Some(target.bounds()), "{label}");
    }
    let messages = ui.into_messages().collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|msg| matches!(msg, Message::Volume(id, _) if id == "source:mac"))
    );
    assert!(
        messages
            .iter()
            .any(|msg| matches!(msg, Message::VolumeReleased(id) if id == "source:mac"))
    );
    let commands = messages
        .into_iter()
        .filter_map(|msg| match msg {
            Message::Audio(command) => Some(command),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        commands,
        [
            Command::Mute {
                id: "source:mac".into(),
                muted: true
            },
            Command::Enable {
                id: "source:mac".into(),
                enabled: false
            },
            Command::Enable {
                id: "this".into(),
                enabled: true
            },
            Command::Remember { remember: true },
            Command::Retry,
            Command::Off,
        ]
    );
}

#[test]
fn local_selection_waits_for_explicit_approval() {
    let mut m = receiver();
    m.audio.state.selected = None;
    m.audio.state.sources.clear();
    m.audio.picker_open = true;
    let mut ui = simulator(crate::view::root(&m));
    ui.click("Headphones · STUDIO-PC").unwrap();
    let messages = ui.into_messages().collect::<Vec<_>>();
    assert!(
        matches!(messages.as_slice(), [Message::Audio(Command::Select { id })] if id == "usb:headphones")
    );

    let mut m = receiver();
    m.audio.state.sources[0].enabled = false;
    m.audio.state.sources[0].active = false;
    m.audio.state.status = "Waiting for approval".into();
    let mut ui = sized_simulator((640.0, 480.0), crate::view::root(&m));
    assert!(ui.find("Approve at least one computer below. On that computer, choose this PC as the audio output.").is_ok());
    assert!(ui.find("Volume").is_err());
    ui.click("Tommy's MacBook Pro").unwrap();
    assert!(ui.into_messages().any(|msg| matches!(msg, Message::Audio(Command::Enable { id, enabled: true }) if id == "source:mac")));
}

#[test]
fn sender_can_mute_the_mirror_without_a_source_approval_switch() {
    let mut m = receiver();
    m.audio.state.selected = Some("peer:mac".into());
    m.audio.state.remember = true;
    m.audio.state.status = "Connected".into();
    m.audio.state.sources = vec![Source {
        id: "this".into(),
        name: "STUDIO-PC".into(),
        enabled: true,
        local: true,
        active: true,
        muted: true,
        volume: 55,
        ..Default::default()
    }];
    let mut ui = sized_simulator((640.0, 640.0), crate::view::root(&m));
    snapshot_theme(&mut ui, "audio-sender-dark", true);
    ui.click("STUDIO-PC").unwrap();
    let target = ui.click("Unmute").unwrap();
    assert_eq!(target.visible_bounds(), Some(target.bounds()));
    assert!(target.bounds().height <= 24.0);
    let messages = ui.into_messages().collect::<Vec<_>>();
    assert!(
        matches!(messages.as_slice(), [Message::Audio(Command::Mute { id, muted: false })] if id == "this")
    );
}
