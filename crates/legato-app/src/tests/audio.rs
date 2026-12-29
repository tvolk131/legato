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
        status: "Playing audio from one computer".into(),
    };
    m
}

#[test]
fn picker_explains_mirroring_before_selecting_and_disables_missing_outputs() {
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
    for text in [
        "While sharing is on, paired computers can start listening to each other’s system audio, including calls.",
        "Mirror this PC’s audio, including calls, to the selected output there or the default if none is set. Playback continues here.",
        "Stop sharing audio and clear this setup.",
    ] {
        let notice = ui.find(text).unwrap();
        assert_eq!(notice.visible_bounds(), Some(notice.bounds()));
    }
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
    assert!(
        ui.find("Changes are saved automatically. Turning audio off clears this setup.")
            .is_ok()
    );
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
            Command::Retry,
            Command::Off,
        ]
    );
}

fn choose_local_output_from_off(receiver: &Model, heading: &str) {
    let mut m = receiver.clone();
    m.audio.state.selected = None;
    m.audio.state.sources.clear();
    m.audio.state.status = "Audio is off.".into();
    m.audio.picker_open = true;
    let mut ui = simulator(crate::view::root(&m));
    assert!(ui.find(heading).is_ok());
    ui.click("Headphones · STUDIO-PC").unwrap();
    let messages = ui.into_messages().collect::<Vec<_>>();
    assert!(
        matches!(messages.as_slice(), [Message::Audio(Command::Select { id })] if id == "usb:headphones")
    );
}

#[test]
fn first_local_output_selection_explains_that_the_only_peer_is_included() {
    choose_local_output_from_off(
        &receiver(),
        "This PC · Play your paired computer’s audio automatically",
    );
}

#[test]
fn multiple_paired_computers_can_be_selected_individually() {
    let mut m = receiver();
    m.audio.state.outputs.push(Speaker {
        id: "peer:laptop".into(),
        name: "Laptop · Default output".into(),
        available: true,
        remote: true,
    });
    m.audio.state.sources.insert(
        1,
        Source {
            id: "source:laptop".into(),
            name: "Laptop".into(),
            selectable: true,
            volume: 100,
            ..Default::default()
        },
    );
    m.audio.state.sources[0].enabled = false;
    m.audio.state.sources[0].active = false;
    m.audio.state.sources[0].level = 0;
    m.audio.state.status = "Choose a source.".into();
    choose_local_output_from_off(&m, "This PC · Choose sources in Audio settings");

    let mut ui = sized_simulator((640.0, 480.0), crate::view::root(&m));
    assert!(ui.find("Volume").is_err());
    ui.click("Tommy's MacBook Pro").unwrap();
    let messages = ui.into_messages().collect::<Vec<_>>();
    assert!(
        matches!(messages.as_slice(), [Message::Audio(Command::Enable { id, enabled: true })] if id == "source:mac")
    );
}

#[test]
fn sender_can_mute_the_mirror_without_toggling_the_source() {
    let mut m = receiver();
    m.audio.state.selected = Some("peer:mac".into());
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
