//! The output owner approves each contributor. The sender opts in by picking
//! the other computer, and can stop sharing by choosing Off.

use iced::widget::{Space, column, container, row};
use iced::{Alignment, Length};
use iced_m3::material_symbols::{IconName, Style, Symbol};
use iced_m3::{
    ButtonVariant, Dialog, Element, SurfaceVariant, TypeScale, button, card, dialog,
    linear_progress, list_item, slider, surface, switch, typography,
};
use legato_engine::audio::{Command, Source, Speaker};

use super::{body, error, heading};
use crate::{Message, audio::Panel};

pub fn page(panel: &Panel) -> Element<'_, Message> {
    let state = &panel.state;
    let selected = state
        .outputs
        .iter()
        .find(|s| Some(&s.id) == state.selected.as_ref());
    let remote = selected.is_some_and(|s| s.remote);
    let on = state.selected.is_some();
    let (icon, title) = if remote {
        (IconName::CastConnected, "Output on paired computer")
    } else if on {
        (IconName::Speaker, "Output on this PC")
    } else {
        (IconName::VolumeOff, "Audio output")
    };
    let output = selected.map_or_else(|| "Off".to_string(), output_name);
    let choose = Message::AudioPicker(true);
    let header = row![
        heading("Audio"),
        Space::new().width(Length::Fill),
        on.then(|| button("Retry")
            .variant(ButtonVariant::Text)
            .on_press(Message::Audio(Command::Retry))),
        on.then(|| button("Turn off")
            .variant(ButtonVariant::Outlined)
            .on_press(Message::Audio(Command::Off))),
    ]
    .align_y(Alignment::Center)
    .spacing(8);
    let output = card(
        row![
            Symbol::new(icon).style(Style::Rounded),
            column![
                typography(title, TypeScale::LabelMedium),
                typography(output, TypeScale::TitleMedium),
                (!state.status.is_empty()).then(|| body(&state.status)),
            ]
            .width(Length::Fill)
            .spacing(4),
            button(if on {
                "Change output…"
            } else {
                "Choose output…"
            })
            .on_press(choose.clone()),
        ]
        .align_y(Alignment::Center)
        .spacing(16),
    )
    .on_press(choose);

    let mut page = column![header, output, panel.error.clone().map(error)].spacing(8);
    if panel.switching() {
        return page.push(body("Changing audio output…")).into();
    }
    if !on {
        return page.push(body(
            "Choose a speaker on this PC to hear approved computers, or mirror this PC’s system audio to a paired computer. Playback continues here.",
        )).into();
    }
    let remember = |remember| Message::Audio(Command::Remember { remember });
    page = page.push(
        list_item("Remember this arrangement")
            .supporting_text("Save these choices and reconnect automatically when Legato starts.")
            .trailing(switch(state.remember).on_toggle(remember))
            .on_press(remember(!state.remember)),
    );
    let instructions = if remote {
        "This PC’s system audio, including calls, also plays on the other computer once approved. Volume and mute affect only the mirrored sound."
    } else if state.sources.iter().all(|s| s.local) {
        "Pair a computer on the Devices page, then approve it here."
    } else if !state.sources.iter().any(|s| !s.local && s.enabled) {
        "Approve at least one computer below. On that computer, choose this PC as the audio output."
    } else {
        "Only approved computers can play here. Each one must also choose this PC as its output."
    };
    page = page
        .push(typography(
            if remote { "Sending from" } else { "Sources" },
            TypeScale::TitleMedium,
        ))
        .push(body(instructions));
    for source in &state.sources {
        page = page.push(source_controls(panel, source));
    }
    page.into()
}

fn source_controls<'a>(panel: &'a Panel, source: &'a Source) -> Element<'a, Message> {
    let enable = |enabled| {
        Message::Audio(Command::Enable {
            id: source.id.clone(),
            enabled,
        })
    };
    let local_mirror = source.local && source.selectable;
    let name = if local_mirror {
        "Mirror this PC into the mix"
    } else {
        &source.name
    };
    let mut title = list_item(name);
    if source.selectable {
        title = title
            .trailing(switch(source.enabled).on_toggle(enable))
            .on_press(enable(!source.enabled));
    }
    if local_mirror {
        title = title.supporting_text(
            "Leave off if apps already play on this output, or you may hear them twice.",
        );
    } else if source.enabled {
        title = title.supporting_text(if source.muted {
            "Muted"
        } else if source.active {
            "Active"
        } else {
            "Waiting for audio"
        });
    }
    let mut controls = column![title];
    if source.enabled {
        let volume = panel.volume(source);
        let adjust = slider(0.0..=100.0, f32::from(volume))
            .step(1.0)
            .on_change(move |v| Message::Volume(source.id.clone(), v.round() as u8))
            .on_release(Message::VolumeReleased(source.id.clone()));
        let mute = button(if source.muted { "Unmute" } else { "Mute" })
            .variant(ButtonVariant::Tonal)
            .selected(source.muted)
            .padding([0, 12])
            .width(96)
            .on_press(Message::Audio(Command::Mute {
                id: source.id.clone(),
                muted: !source.muted,
            }));
        let label = |text| typography(text, TypeScale::LabelLarge).width(60);
        let volume_row = row![
            label("Volume"),
            adjust,
            typography(format!("{volume}%"), TypeScale::LabelLarge).width(42),
            mute,
        ]
        .align_y(Alignment::Center)
        .spacing(12);
        let level_row = row![
            label("Level"),
            linear_progress(f32::from(source.level) / 100.0),
        ]
        .align_y(Alignment::Center)
        .spacing(12);
        controls = controls.push(
            container(column![volume_row, level_row].spacing(6))
                .padding(iced::Padding::new(16.0).top(0)),
        );
    }
    surface(controls)
        .padding(0)
        .variant(SurfaceVariant::Outlined)
        .into()
}

fn output_name(speaker: &Speaker) -> String {
    if speaker.available {
        speaker.name.clone()
    } else {
        format!("{} (unavailable)", speaker.name)
    }
}

/// Keep the consent text on each remote row, including in a scrolled picker.
pub fn picker(panel: &Panel) -> Dialog<'_, Message> {
    let state = &panel.state;
    let off = state.selected.is_none();
    let mut content = column![
        typography("Audio output", TypeScale::HeadlineSmall),
        panel.error.clone().map(error),
        list_item("Off")
            .leading(Symbol::new(IconName::VolumeOff).style(Style::Rounded))
            .selected(off)
            .on_press(if off {
                Message::AudioPicker(false)
            } else {
                Message::Audio(Command::Off)
            }),
    ]
    .spacing(8);
    for remote in [false, true] {
        let title = if remote {
            "Paired computers"
        } else {
            "This PC"
        };
        content = content.push(typography(title, TypeScale::TitleSmall));
        let mut outputs = state
            .outputs
            .iter()
            .filter(|s| s.remote == remote)
            .peekable();
        if outputs.peek().is_none() {
            content = content.push(body(if remote {
                "Pair a computer on the Devices page to see it here."
            } else if panel.refreshing() {
                "Looking for speakers…"
            } else {
                "No outputs found. Connect a speaker or headphones and refresh."
            }));
        }
        for speaker in outputs {
            let selected = state.selected.as_ref() == Some(&speaker.id);
            let icon = if remote {
                IconName::CastConnected
            } else {
                IconName::Speaker
            };
            let mut item = list_item(output_name(speaker))
                .leading(Symbol::new(icon).style(Style::Rounded))
                .selected(selected)
                .disabled(!speaker.available)
                .on_press(if selected {
                    Message::AudioPicker(false)
                } else {
                    Message::Audio(Command::Select {
                        id: speaker.id.clone(),
                    })
                });
            if selected {
                item = item.trailing(Symbol::new(IconName::Check).style(Style::Rounded));
            }
            if remote {
                item = item.supporting_text(
                    "Choosing this device sends it your system audio, including calls. Playback continues on this PC.",
                );
            }
            content = content.push(item);
        }
    }
    dialog(content)
        .actions(
            row![
                button(if panel.refreshing() {
                    "Refreshing…"
                } else {
                    "Refresh outputs"
                })
                .variant(ButtonVariant::Text)
                .on_press_maybe((!panel.refreshing()).then_some(Message::Audio(Command::Refresh))),
                button("Close")
                    .variant(ButtonVariant::Text)
                    .on_press(Message::AudioPicker(false)),
            ]
            .spacing(8),
        )
        .on_dismiss(Message::AudioPicker(false))
}
