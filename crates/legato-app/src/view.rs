//! The window's contents.

use iced::widget::{Space, canvas, column, container, responsive, row, scrollable};
use iced::{Alignment, Length, Size};
use iced_m3::dialog::{dialog, modal};
use iced_m3::material_symbols::{Fill, IconName, Style, Symbol};
use iced_m3::{
    ButtonSize, ButtonVariant, Element, MenuItem, NavigationItem, TypeScale, app_bar, badged,
    button, button_group, card, icon_button, list, list_item, loading_indicator, menu,
    navigation_rail, slider, snackbar, split_button, switch, typography,
};
use legato_engine::arrange;
use legato_engine::config::{Remap, Target};
use legato_net::PathKind;
use legato_proto::{Os, format_pairing_code};

use crate::Message;
use crate::editor::Editor;
use crate::keys;
use crate::model::{KeyMappingDraft, Model, Page, PairingStage, os_name};

mod audio;
mod diagnostics;

pub fn root(m: &Model) -> Element<'_, Message> {
    responsive(move |size| window_contents(m, size)).into()
}

fn window_contents(m: &Model, size: Size) -> Element<'_, Message> {
    // Keep the labelled compact rail when a drawer would crowd the page.
    let can_expand = size.width >= 900.0;
    let expanded = m.rail_expanded && can_expand;
    let header: Element<'_, Message> = if can_expand {
        icon_button(Symbol::new(IconName::Menu).style(Style::Rounded))
            .on_press(Message::ToggleRail)
            .into()
    } else {
        Space::new().width(40).height(40).into()
    };
    let rail = navigation_rail(
        [
            (Page::Devices, "Devices", IconName::Devices),
            (Page::Arrangement, "Arrangement", IconName::Dashboard),
            (Page::Audio, "Audio", IconName::GraphicEq),
            (Page::Settings, "Settings", IconName::Settings),
            (Page::Diagnostics, "Diagnostics", IconName::VitalSigns),
        ]
        .map(|(page, label, name)| {
            let symbol = Symbol::new(name).style(Style::Rounded);
            NavigationItem::new(page, label, symbol).selected_icon(symbol.fill(Fill::Filled))
        }),
        Some(m.page),
    )
    .header(header)
    .expanded(expanded)
    .on_select(Message::Page);

    let sharing = switch(m.sharing)
        .label("Sharing")
        .on_toggle(Message::ToggleSharing);
    let body = column![
        app_bar("Legato").action(sharing),
        transfer_failures(m),
        responsive(move |size| {
            let width = (size.width - 48.0).max(0.0);
            let content = match m.page {
                Page::Devices => devices(m, width),
                Page::Arrangement => arrangement(m),
                Page::Audio => audio::page(&m.audio),
                Page::Settings => settings(m, width),
                Page::Diagnostics => diagnostics::page(m),
            };
            let content = container(content).padding([8, 24]).width(Length::Fill);
            if m.page == Page::Arrangement {
                content.height(Length::Fill).into()
            } else {
                scrollable(content).height(Length::Fill).into()
            }
        }),
    ]
    .width(Length::Fill);

    let main = iced_m3::snackbar::host(
        row![rail, body].height(Length::Fill),
        m.notice.as_ref().map(|(id, text)| {
            snackbar(text.clone())
                .id(*id)
                .on_dismiss(Message::DismissNotice)
        }),
    );
    let main = modal(main, add_device_dialog(m), m.add_device_open);
    let picker = if m.page == Page::Audio {
        audio::picker(&m.audio)
    } else {
        dialog(column![])
    };
    let main = modal(main, picker, m.audio.picker_open);
    let main = modal(main, display_options_dialog(m), m.display_options_open);
    let main = modal(main, unpair_dialog(m), m.unpair_open);
    let main = modal(main, key_mapping_dialog(m), m.key_mapping_open);
    let main = iced_m3::focus::scope(modal(main, pairing_dialog(m), m.pairing_open));
    // Draws nothing; see `GpuErrors`. A layer on top, so it doesn't move anything.
    iced::widget::stack![
        main,
        iced::widget::shader(crate::viewer::GpuErrors)
            .width(1)
            .height(1)
    ]
    .into()
}

/// The stats shown over the Mac's display: what's streaming, how far behind it is, and
/// its worst frames (what shows as stutter).
pub fn stats_text(stats: &legato_engine::ViewerStats) -> [String; 4] {
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    let total = stats.mac + stats.network + stats.queue + stats.decode + stats.upload;
    [
        format!(
            "{}×{}{} · {:.0} fps uploaded · {:.1} Mbit/s · {}",
            stats.width,
            stats.height,
            if stats.moving { " while moving" } else { "" },
            stats.fps,
            stats.megabits_per_second,
            if stats.relayed { "via relay" } else { "direct" }
        ),
        format!(
            "Est. {:.0} ms: Mac {:.0} · network {:.0} · queue {:.0} · decode {:.0} · upload {:.0}",
            ms(total),
            ms(stats.mac),
            ms(stats.network),
            ms(stats.queue),
            ms(stats.decode),
            ms(stats.upload)
        ),
        format!(
            "Worst (ms): Mac {:.0} · queue {:.0} · decode {:.0} · upload {:.0} · gap {:.0}",
            ms(stats.mac_max),
            ms(stats.queue_max),
            ms(stats.decode_max),
            ms(stats.upload_max),
            ms(stats.longest_gap),
        ),
        format!(
            "{} received · {} decoded · {} published · {} uploaded · {} stale · {} skipped",
            stats.received,
            stats.decoded,
            stats.published,
            stats.uploaded,
            stats.stale,
            stats.skipped
        ),
    ]
}

/// The window showing a Mac's extra display (`pictures`, once the first has come), with
/// `stats` over it if they're shown.
pub fn viewer(
    name: &str,
    pictures: Option<crate::viewer::Picture>,
    stats: Option<[String; 4]>,
) -> Element<'static, Message> {
    let content: Element<'static, Message> = match pictures {
        Some(pictures) => {
            let picture = iced::widget::shader(pictures)
                .width(Length::Fill)
                .height(Length::Fill);
            match stats {
                Some(lines) => iced::widget::stack![picture, stats_panel(lines)].into(),
                None => picture.into(),
            }
        }
        None => container(
            column![
                container(loading_indicator()).width(48).height(48),
                typography(
                    format!("Waiting for \"{name}\" to add its display…"),
                    TypeScale::BodyLarge
                ),
            ]
            .spacing(16)
            .align_x(Alignment::Center),
        )
        .center(Length::Fill)
        .into(),
    };
    container(content)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(|_| container::Style {
            background: Some(iced::Color::BLACK.into()),
            text_color: Some(iced::Color::WHITE),
            ..Default::default()
        })
        .into()
}

pub(crate) fn stats_panel([line1, line2, line3, line4]: [String; 4]) -> Element<'static, Message> {
    container(
        container(
            column![
                typography(line1, TypeScale::LabelMedium),
                typography(line2, TypeScale::LabelMedium),
                typography(line3, TypeScale::LabelMedium),
                typography(line4, TypeScale::LabelMedium),
            ]
            .spacing(2),
        )
        .padding([6, 10])
        .style(|_| container::Style {
            background: Some(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.6).into()),
            text_color: Some(iced::Color::WHITE),
            border: iced::border::rounded(8),
            ..Default::default()
        }),
    )
    .align_right(Length::Fill)
    .padding(12)
    .into()
}

fn heading(text: &str) -> Element<'_, Message> {
    container(typography(text, TypeScale::TitleMedium))
        .padding([12, 0])
        .into()
}

fn body(text: impl Into<String>) -> Element<'static, Message> {
    typography(text.into(), TypeScale::BodyMedium).into()
}

fn error(text: String) -> Element<'static, Message> {
    typography(text, TypeScale::BodyMedium)
        .style(|theme| iced::widget::text::Style {
            color: Some(theme.colors.error),
        })
        .into()
}

fn transfer_failures(m: &Model) -> Option<Element<'_, Message>> {
    if m.transfer_failures.is_empty() {
        return None;
    }
    let failures = column(m.transfer_failures.iter().map(|text| {
        row![
            container(body(text.clone())).width(Length::Fill),
            button("Dismiss")
                .variant(ButtonVariant::Text)
                .on_press(Message::DismissTransferFailure(text.clone())),
        ]
        .spacing(12)
        .align_y(Alignment::Center)
        .into()
    }))
    .spacing(8);
    Some(
        container(
            container(
                column![
                    typography("File transfers need attention", TypeScale::TitleSmall),
                    container(scrollable(failures).height(Length::Shrink)).max_height(80),
                ]
                .spacing(8),
            )
            .padding(12)
            .width(Length::Fill)
            .style(|theme: &iced_m3::Theme| container::Style {
                background: Some(theme.colors.error_container.into()),
                text_color: Some(theme.colors.on_error_container),
                border: iced::border::rounded(12),
                ..Default::default()
            }),
        )
        .padding([8, 24])
        .into(),
    )
}

fn devices(m: &Model, width: f32) -> Element<'_, Message> {
    let paired: Element<'_, Message> = if m.paired.is_empty() {
        column![
            typography("Connect your first device", TypeScale::TitleMedium),
            body(
                "Open Legato on both devices on the same network, then choose Add a device on both."
            ),
        ]
        .spacing(8)
        .into()
    } else {
        list(m.paired.iter().map(|p| {
            let status = match (&p.connection, m.active == Some(p.device.id)) {
                (Some(_), true) => "Connected · in use".to_string(),
                (Some(Some((PathKind::Direct, rtt))), false) => {
                    format!("Connected · {:.0} ms", rtt.as_secs_f64() * 1000.0)
                }
                (Some(Some((PathKind::Relay, rtt))), false) => {
                    format!("Connected via relay · {:.0} ms", rtt.as_secs_f64() * 1000.0)
                }
                (Some(None), false) => "Connected".to_string(),
                (None, _) if m.sharing => p.issue.clone().unwrap_or_else(|| {
                    "Not connected · Open Legato there and check that both devices are online."
                        .to_string()
                }),
                (None, _) => "Sharing is off · Turn on Sharing to reconnect.".to_string(),
            };
            let send = button("Send files…").variant(ButtonVariant::Tonal);
            let send = if p.connection.is_some() {
                send.on_press(Message::SendFiles(p.device.id))
            } else {
                send
            };
            // The main action, with where and how to show it in its menu.
            let display: Option<Element<'_, Message>> = m.can_view(p).then(|| {
                let (label, action) = if m.viewing == Some(p.device.id) {
                    ("Stop display", Message::StopDisplay)
                } else {
                    ("Show as display", Message::ShowDisplay(p.device.id))
                };
                split_button(
                    label,
                    action,
                    [MenuItem::new(
                        "Display options…",
                        Message::DisplayOptions(p.device.id),
                    )],
                )
            });
            let actions = row![
                display,
                send,
                menu(
                    "More",
                    [MenuItem::new("Unpair…", Message::Unpair(p.device.id)).destructive(true)]
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            let status = format!("{} · {status}", os_name(p.device.os));
            if width < 720.0 {
                container(
                    column![
                        typography(p.device.name.clone(), TypeScale::TitleMedium),
                        body(status),
                        actions,
                    ]
                    .spacing(8),
                )
                .padding(16)
                .width(Length::Fill)
                .into()
            } else {
                list_item(p.device.name.clone())
                    .supporting_text(status)
                    .trailing(actions)
                    .into()
            }
        }))
        .into()
    };

    // Adding one is the way forward until something's paired. The badge counts unpaired
    // devices nearby, so a new one gets noticed without anything animating on the page.
    let add = button("Add a device…")
        .variant(if m.paired.is_empty() {
            ButtonVariant::Filled
        } else {
            ButtonVariant::Tonal
        })
        .on_press(Message::AddDevice(true));
    let add: Element<'_, Message> = match unpaired(m).count() {
        0 => add.into(),
        n => badged(add, Some(n as u32)),
    };

    column![
        heading("Devices"),
        body(format!(
            "This device: {} · {}",
            m.this.name,
            os_name(m.this.os)
        )),
        heading("Paired devices"),
        paired,
        container(add).padding([8, 0]),
        (!m.paired.is_empty())
            .then(|| body("Drop files on this window to send them to the device you're using.")),
    ]
    .spacing(8)
    .into()
}

fn unpair_dialog(m: &Model) -> iced_m3::Dialog<'_, Message> {
    let Some(device) = &m.unpair else {
        return dialog(column![]);
    };
    dialog(column![
        typography("Unpair device?", TypeScale::HeadlineSmall),
        body(format!("Unpair \"{}\"? Sharing with this device will stop. You'll need to pair again to reconnect.", device.name)),
    ].spacing(16))
    .actions(row![
        button("Cancel").variant(ButtonVariant::Text).on_press(Message::ConfirmUnpair(false)),
        button("Unpair").variant(ButtonVariant::Text).on_press(Message::ConfirmUnpair(true)),
    ].spacing(8))
    .on_dismiss(Message::ConfirmUnpair(false))
}

/// Legato devices on this network that aren't paired with this one.
fn unpaired(m: &Model) -> impl Iterator<Item = &crate::model::Device> {
    m.nearby.iter().filter(|n| m.paired(&n.id).is_none())
}

/// Unpaired devices nearby, to pair with. While none are found it shows a spinner: the
/// only one in the main window that can run for long, and only while this is open.
fn add_device_dialog(m: &Model) -> iced_m3::Dialog<'_, Message> {
    let found: Vec<_> = unpaired(m).collect();
    let found: Element<'_, Message> = if found.is_empty() {
        column![
            row![
                container(loading_indicator()).width(32).height(32),
                body("Looking for Legato on this network…"),
            ].spacing(12).align_y(Alignment::Center),
            typography("Device not appearing?", TypeScale::TitleSmall),
            body("Open Add a device on both devices and check that they are on the same network. A VPN or a guest network may prevent discovery."),
        ].spacing(12)
        .into()
    } else {
        list(found.into_iter().map(|n| {
            list_item(n.name.clone())
                .supporting_text(os_name(n.os))
                .trailing(button("Pair").on_press(Message::Pair(n.id)))
                .into()
        }))
        .into()
    };
    dialog(
        column![
            typography("Add a device", TypeScale::HeadlineSmall),
            body(
                "Open Add a device on the other device too. It shows up here while it's on \
                 the same network as this one. Pairing requests are accepted only while this \
                 dialog is open."
            ),
            found,
            body("After pairing, your devices can connect across different networks."),
        ]
        .spacing(16),
    )
    .actions(
        row![
            button("Close")
                .variant(ButtonVariant::Text)
                .on_press(Message::AddDevice(false)),
        ]
        .spacing(8),
    )
    .on_dismiss(Message::AddDevice(false))
}

/// The editor's view of this machine and its paired peers, positioned by the settings.
pub fn editor(m: &Model) -> Editor {
    let known: Vec<_> = m
        .paired
        .iter()
        .filter_map(|p| {
            let screens = m.known.get(&p.device.id)?;
            Some(arrange::EditorPeer {
                id: p.device.id,
                name: &p.device.name,
                screens,
                placed_us_at: m.placed_us.get(&p.device.id).copied(),
            })
        })
        .collect();
    let editor = arrange::Editor::new(&m.local, &known, &m.config);
    Editor {
        local: editor.local,
        primary: editor.primary,
        peers: editor.peers,
    }
}

fn arrangement(m: &Model) -> Element<'_, Message> {
    let missing: Vec<_> = m
        .paired
        .iter()
        .filter(|p| !m.known.contains_key(&p.device.id))
        .map(|p| p.device.name.clone())
        .collect();
    let editor = editor(m);
    let unplaced: Vec<_> = editor
        .peers
        .iter()
        .filter(|p| !p.placed)
        .map(|p| p.name.as_str())
        .collect();
    let mut notes = column![].spacing(8);
    if !unplaced.is_empty() {
        notes = notes.push(body(format!(
            "Drag {} next to one of this device's displays.",
            unplaced.join(", ")
        )));
    }
    if !missing.is_empty() {
        notes = notes.push(body(format!(
            "Waiting to connect to {} once to learn its displays.",
            missing.join(", ")
        )));
    }
    for problem in &m.problems {
        notes = notes.push(body(problem.clone()));
    }
    column![
        heading("Arrangement"),
        body(
            "Drag your other devices to where they sit on your desk. The cursor moves across \
             wherever they touch this device's displays."
        ),
        responsive(move |size| {
            card(
                container(
                    canvas(editor.clone())
                        .width(Length::Fill)
                        // Cards reserve 16 px of padding on each side.
                        .height((size.height - 32.0).max(0.0)),
                )
                .id("arrangement-canvas"),
            )
            .into()
        }),
        // Long device lists and diagnostic messages must not consume the canvas.
        container(scrollable(notes).height(Length::Shrink)).max_height(120),
    ]
    .spacing(8)
    .height(Length::Fill)
    .into()
}

fn setting_row<'a>(
    title: &str,
    description: &str,
    on: bool,
    action: Option<fn(bool) -> Message>,
) -> Element<'a, Message> {
    let toggle = switch(on);
    let item = list_item(title).supporting_text(description);
    match action {
        Some(action) => item
            .trailing(toggle.on_toggle(action))
            .on_press(action(!on))
            .into(),
        None => item.trailing(toggle).disabled(true).into(),
    }
}

fn settings(m: &Model, width: f32) -> Element<'_, Message> {
    let push = m.push_distance.unwrap_or(m.config.switching.push_distance) as f32;
    let input = list([
        setting_row(
            "Mac Command key",
            "On Macs, use the key next to the space bar as Command.",
            m.config.keys.remap == Remap::Auto,
            Some(Message::Remap),
        ),
        setting_row(
            "Reverse mouse wheel",
            "Reverse scrolling when this device is controlled by another device.",
            m.config.scrolling.invert_wheel,
            Some(Message::InvertWheel),
        ),
    ]);
    let mut general = vec![setting_row(
        "Share clipboard",
        "Share copied text, images and files with paired devices.",
        m.config.clipboard.enabled,
        Some(Message::Clipboard),
    )];
    if m.this.os == Some(legato_proto::Os::Windows) {
        general.push(setting_row(
            "Display performance",
            "Show frame rate and delays over the Mac display. Toggle with F10.",
            m.config.extend.stats,
            Some(Message::Stats),
        ));
    }
    general.push(setting_row(
        "Open at login",
        if m.autostart.is_some() {
            "Open Legato when you log in."
        } else {
            "Opening at login is unavailable on this system."
        },
        m.autostart.unwrap_or(false),
        m.autostart
            .map(|_| Message::Autostart as fn(bool) -> Message),
    ));
    column![
        heading("Input"),
        body("Choose whose keyboard and mouse can control your paired devices."),
        control_mode(m, width),
        field(
            "Edge resistance",
            slider(0.0..=100.0, push)
                .step(5.0)
                .labeled(true)
                .on_change(Message::PushDistance)
                .on_release(Message::SaveSettings),
            Some(format!(
                "{push:.0} · How far to push past a shared edge before switching devices."
            ))
        ),
        input,
        key_mappings(m),
        heading("Sharing and startup"),
        list(general),
        heading("About"),
        body(format!("Legato {}", m.version)),
        body(format!("Device id: {}", m.this.id)),
        body(format!("Settings folder: {}", m.state_dir)),
        Space::new().height(16),
    ]
    .spacing(8)
    .into()
}

fn target_name(target: Target) -> &'static str {
    match target {
        Target::Mac => "On Macs",
        Target::Windows => "On Windows PCs",
    }
}

/// This keyboard's own key mappings, and a way to add one.
fn key_mappings(m: &Model) -> Element<'_, Message> {
    let this = m.this.os.unwrap_or(Os::Windows);
    let mappings = &m.config.keys.mappings;
    let rows = mappings.iter().map(|mapping| {
        let from = keys::label(mapping.from.0, this);
        let to = keys::label(mapping.to.0, mapping.target.os());
        // Words, not an arrow: the bundled font has no arrows, and fallback fonts differ.
        let place = match mapping.target {
            Target::Mac => "on Macs",
            Target::Windows => "on Windows PCs",
        };
        list_item(from)
            .supporting_text(format!("Acts as {to} {place}"))
            .trailing(
                icon_button(Symbol::new(IconName::Delete).style(Style::Rounded))
                    .on_press(Message::RemoveKeyMapping(*mapping)),
            )
            .into()
    });
    column![
        typography("Key mappings", TypeScale::TitleSmall),
        body("Make a key on this keyboard act as a different key on your other devices."),
    ]
    .push((!mappings.is_empty()).then(|| list(rows)))
    .push(
        button("Add a key mapping")
            .variant(ButtonVariant::Tonal)
            .on_press(Message::AddKeyMapping),
    )
    .spacing(8)
    .into()
}

fn key_mapping_dialog(m: &Model) -> iced_m3::Dialog<'_, Message> {
    use iced_m3::menu::{SelectOption, select};
    let Some(draft) = m.key_mapping.clone() else {
        return dialog(column![]);
    };
    let this = m.this.os.unwrap_or(Os::Windows);
    let target = draft.target.os();
    let change = |set: &dyn Fn(&mut KeyMappingDraft)| {
        let mut draft = draft.clone();
        set(&mut draft);
        Message::KeyMappingChanged(draft)
    };
    let target_choice = choices(
        draft.target,
        [Target::Mac, Target::Windows].map(|t| (t, target_name(t))),
        |target| {
            change(&|d| {
                d.target = target;
                // Not every key is offered on both.
                if d.to
                    .is_some_and(|to| !keys::targets(target.os()).contains(&to))
                {
                    d.to = None;
                }
            })
        },
    );
    let key: Element<'_, Message> = match draft.from.filter(|_| !draft.listening) {
        Some(from) => row![
            typography(keys::label(from, this), TypeScale::TitleMedium),
            button("Change")
                .variant(ButtonVariant::Text)
                .on_press(change(&|d| d.listening = true)),
        ]
        .spacing(12)
        .align_y(Alignment::Center)
        .into(),
        None => body("Press the key on this keyboard…"),
    };
    let on_select = {
        let draft = draft.clone();
        move |to| {
            Message::KeyMappingChanged(KeyMappingDraft {
                to: Some(to),
                ..draft.clone()
            })
        }
    };
    let acts_as = select(
        "Acts as",
        keys::targets(target)
            .into_iter()
            .map(|key| SelectOption::new(key, keys::label(key, target))),
        draft.to,
    )
    .on_select(on_select);
    let note = (draft.to == Some(legato_core::keymap::usage::FN)).then(|| {
        "Apps that listen for fn, like dictation apps, see it held while you hold the key."
            .to_string()
    });
    let add = button("Add").variant(ButtonVariant::Text);
    let add = match draft.mapping() {
        Some(_) => add.on_press(Message::KeyMappingDone(true)),
        None => add,
    };
    dialog(
        column![
            typography("Add a key mapping", TypeScale::HeadlineSmall),
            field("Where", target_choice, None),
            field("Key", key, None),
            // The menu is labelled already.
            column![acts_as]
                .push(note.map(|note| typography(note, TypeScale::BodySmall)))
                .spacing(6),
        ]
        .spacing(16),
    )
    .actions(
        row![
            button("Cancel")
                .variant(ButtonVariant::Text)
                .on_press(Message::KeyMappingDone(false)),
            add,
        ]
        .spacing(8),
    )
    .on_dismiss(Message::KeyMappingDone(false))
}

fn control_mode(m: &Model, width: f32) -> Element<'_, Message> {
    use iced_m3::menu::{SelectOption, select};
    let this = m.this.id.to_string();
    let mut choices = vec![
        (None, "Any device".to_string()),
        (Some(this.clone()), "Only this device".to_string()),
    ];
    for p in &m.paired {
        choices.push((
            Some(p.device.id.to_string()),
            format!("Only {}", p.device.name),
        ));
    }
    // Normalise a stored id prefix to the full id it matches.
    let selected = m.config.control.controller.as_ref().map(|c| {
        std::iter::once(this.clone())
            .chain(m.paired.iter().map(|p| p.device.id.to_string()))
            .find(|id| id.starts_with(c.as_str()))
            .unwrap_or_else(|| c.clone())
    });
    if !choices.iter().any(|(value, _)| value == &selected) {
        choices.push((selected.clone(), "Unavailable device".into()));
    }
    select(
        "Control from",
        choices
            .into_iter()
            .map(|(value, label)| SelectOption::new(value, label)),
        Some(selected),
    )
    .width(width.min(480.0))
    .on_select(Message::ControlMode)
    .into()
}

/// Fixed sizes offered for the Mac's display, with their short labels.
const FIXED_SIZES: [(u32, u32, &str); 3] = [
    (3840, 2160, "4K"),
    (2560, 1440, "1440p"),
    (1920, 1080, "1080p"),
];

fn quality_name(quality: legato_engine::config::Quality) -> &'static str {
    use legato_engine::config::Quality;
    match quality {
        Quality::Adaptive => "Adaptive",
        Quality::Sharpest => "Sharpest",
        Quality::Balanced => "Balanced",
        Quality::Fastest => "Fastest",
    }
}

/// One choice of a few, as a connected group of toggle buttons.
fn choices<'a, T: Copy + PartialEq, L: Into<String>>(
    selected: T,
    items: impl IntoIterator<Item = (T, L)>,
    on_select: impl Fn(T) -> Message,
) -> Element<'a, Message> {
    button_group(items.into_iter().map(|(value, label)| {
        button(label.into())
            .size(ButtonSize::ExtraSmall)
            .variant(ButtonVariant::Tonal)
            .selected(value == selected)
            .on_press(on_select(value))
    }))
    .connected(true)
    .into()
}

/// A labelled choice, with a line about the current choice under it (if any).
fn field<'a>(
    label: &'static str,
    choice: impl Into<Element<'a, Message>>,
    note: Option<String>,
) -> Element<'a, Message> {
    column![typography(label, TypeScale::TitleSmall), choice.into()]
        .push(note.map(|note| typography(note, TypeScale::BodySmall)))
        .spacing(6)
        .into()
}

fn display_options_dialog(m: &Model) -> iced_m3::Dialog<'_, Message> {
    use crate::model::DisplayOptions;
    use iced_m3::{SelectOption, select};
    use legato_engine::config::{MovingSize, Placement, Quality, Resolution};
    let Some(o) = m.display_options.clone() else {
        return dialog(column![]);
    };
    let name = m.name_of(&o.peer);
    let displays = m.displays();
    // What choosing something sends: these options with that one thing changed.
    let change = |set: &dyn Fn(&mut DisplayOptions)| {
        let mut o = o.clone();
        set(&mut o);
        Message::DisplayOptionsChanged(o)
    };
    let display = o.display.clamp(1, displays.len().max(1));
    let display_size = displays
        .get(display - 1)
        .map(|d| (d.bounds.width as u32, d.bounds.height as u32));

    // Where: full screen or a window, then (for full screen) which display.
    let full = o.placement == Placement::FullScreen;
    let mut where_ = column![choices(
        o.placement,
        [
            (Placement::FullScreen, "Full screen"),
            (Placement::Window, "In a window")
        ],
        |placement| change(&|o| o.placement = placement),
    )]
    .spacing(8);
    if full && displays.len() > 1 {
        where_ = where_.push(if displays.len() <= 4 {
            choices(
                display,
                (1..=displays.len()).map(|i| (i, format!("Display {i}"))),
                |display| change(&|o| o.display = display),
            )
        } else {
            let o = o.clone();
            select(
                "Display",
                (1..=displays.len()).map(|i| SelectOption::new(i, format!("Display {i}"))),
                Some(display),
            )
            .on_select(move |display| {
                Message::DisplayOptionsChanged(DisplayOptions {
                    display,
                    ..o.clone()
                })
            })
            .into()
        });
    }
    // Which display (and its size) is in the size note, under the next choice.
    let where_note = (!full).then(|| "A window you can move and resize.".to_string());

    // The Mac's display: its size ("match" depends on where it's shown) and refresh rate.
    let shown = if full { display_size } else { None };
    let size = match o.resolution {
        Resolution::Match => shown,
        Resolution::Fixed => Some(o.fixed),
    };
    let size_choice = choices(
        (o.resolution, o.fixed),
        std::iter::once(((Resolution::Match, o.fixed), "Match"))
            .chain(FIXED_SIZES.map(|(w, h, label)| ((Resolution::Fixed, (w, h)), label))),
        |(resolution, fixed)| {
            change(&|o| {
                o.resolution = resolution;
                o.fixed = fixed;
            })
        },
    );
    let refresh_choice = choices(
        o.fps,
        legato_core::extend::FRAME_RATES.map(|rate| (rate, format!("{rate} Hz"))),
        |fps| change(&|o| o.fps = fps),
    );
    let hz = o.fps;
    let display_note = match (o.resolution, shown) {
        (Resolution::Match, Some((w, h))) if displays.len() > 1 => format!(
            "A {w}×{h} display at {hz} Hz: the size of display {display}, counted from the left."
        ),
        (Resolution::Match, Some((w, h))) => {
            format!("A {w}×{h} display at {hz} Hz: the size of the screen.")
        }
        (Resolution::Match, None) => {
            format!("The window's size, updated when you finish resizing it, at {hz} Hz.")
        }
        (Resolution::Fixed, _) => format!("A {}×{} display at {hz} Hz.", o.fixed.0, o.fixed.1),
    };

    // The stream: how it gets here, and so what you see.
    let quality_choice = choices(
        o.quality,
        [
            Quality::Adaptive,
            Quality::Sharpest,
            Quality::Balanced,
            Quality::Fastest,
        ]
        .map(|q| (q, quality_name(q))),
        |quality| change(&|o| o.quality = quality),
    );
    let moving_choice = row![
        typography("While things move", TypeScale::LabelLarge),
        choices(
            o.while_moving,
            [
                (MovingSize::Hd, "1080p (quicker)"),
                (MovingSize::Qhd, "1440p (sharper)"),
            ],
            |size| change(&|o| o.while_moving = size),
        ),
    ]
    .spacing(12)
    .align_y(Alignment::Center);
    // What the Mac would send for these choices.
    let request_with = |quality: Quality| {
        size.map(|(w, h)| {
            let mut extend = m.config.extend.clone();
            o.save_to(&mut extend);
            extend.quality = quality;
            extend.request_for(w, h)
        })
    };
    let stream_note = match request_with(o.quality) {
        Some(r) => {
            let sent = legato_core::extend::frames_sent(&r);
            let mut note = if r.moving_width > 0 {
                format!(
                    "You'll see {}×{} when still and {}×{} while things move, at up to \
                     {sent} fps.",
                    r.stream_width, r.stream_height, r.moving_width, r.moving_height
                )
            } else {
                format!(
                    "You'll see {}×{} at up to {sent} fps.",
                    r.stream_width, r.stream_height
                )
            };
            if sent < hz {
                // Which quality would keep up with the display, if any.
                let quicker = [Quality::Balanced, Quality::Fastest]
                    .into_iter()
                    .filter(|&q| q != o.quality)
                    .find(|&q| {
                        request_with(q).is_some_and(|r| legato_core::extend::frames_sent(&r) >= hz)
                    });
                note.push_str(" Legato limits streaming at this resolution");
                note.push_str(&match quicker {
                    Some(q) => format!("; {} allows up to {hz} fps.", quality_name(q)),
                    None => ".".to_string(),
                });
            }
            note
        }
        // In a window, sizes follow the window.
        None => match (o.quality, o.quality.cap()) {
            (Quality::Adaptive, _) => {
                let (w, h) = o.while_moving.cap();
                format!(
                    "You'll see the window's full size when still and up to {w}×{h} while \
                     things move, at up to {} fps.",
                    hz.min(legato_core::extend::max_fps(w, h))
                )
            }
            (_, Some((w, h))) => format!(
                "You'll see up to {w}×{h}, at up to {} fps.",
                hz.min(legato_core::extend::max_fps(w, h))
            ),
            (_, None) => format!(
                "You'll see the window's full size. Legato limits streaming to 60 fps at 4K, \
                 120 at 1440p and 144 at 1080p, up to your chosen {hz} Hz."
            ),
        },
    };

    let content = column![
        column![
            typography("Display options", TypeScale::HeadlineSmall),
            body(name)
        ]
        .spacing(4),
        field("Show on", where_, where_note),
        field("Resolution", size_choice, None),
        field("Refresh rate", refresh_choice, Some(display_note)),
        field(
            "Stream quality",
            column![quality_choice]
                .push((o.quality == Quality::Adaptive).then_some(moving_choice))
                .spacing(6),
            Some(stream_note)
        ),
    ]
    .spacing(12);
    dialog(scrollable(content).height(Length::Shrink))
        .actions(
            row![
                button("Cancel")
                    .variant(ButtonVariant::Text)
                    .on_press(Message::DisplayOptionsDone(false)),
                button("Show")
                    .variant(ButtonVariant::Text)
                    .on_press(Message::DisplayOptionsDone(true)),
            ]
            .spacing(8)
            .wrap(),
        )
        .on_dismiss(Message::DisplayOptionsDone(false))
}

fn pairing_dialog(m: &Model) -> iced_m3::Dialog<'_, Message> {
    let (title, code, stage, name) = match &m.pairing {
        Some(p) => (
            if p.incoming {
                format!("\"{}\" wants to pair", p.name)
            } else {
                format!("Pair with \"{}\"?", p.name)
            },
            p.code.map(format_pairing_code),
            p.stage.clone(),
            p.name.clone(),
        ),
        None => (String::new(), None, PairingStage::Connecting, String::new()),
    };
    let mut content = column![typography(title, TypeScale::HeadlineSmall)].spacing(16);
    content = match (&stage, code) {
        (PairingStage::Connecting, _) | (_, None) => content.push(
            row![
                container(loading_indicator()).width(32).height(32),
                body(format!("Connecting to \"{name}\"…"))
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        ),
        (_, Some(code)) => content
            .push(body(format!("Check that \"{name}\" shows the same code:")))
            .push(typography(code, TypeScale::DisplayMedium)),
    };
    if stage == PairingStage::Waiting {
        content = content.push(
            row![
                container(loading_indicator()).width(32).height(32),
                body(format!("Waiting for \"{name}\" to confirm…"))
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        );
    }
    let confirm = button("Codes match").variant(ButtonVariant::Text);
    let confirm = if stage == PairingStage::Confirm {
        confirm.on_press(Message::ConfirmPair(true))
    } else {
        confirm
    };
    dialog(content)
        .actions(
            row![
                button("Cancel")
                    .variant(ButtonVariant::Text)
                    .on_press(Message::ConfirmPair(false)),
                confirm,
            ]
            .spacing(8)
            .wrap(),
        )
        .on_dismiss(Message::ConfirmPair(false))
        .dismiss_on_outside(false)
}
