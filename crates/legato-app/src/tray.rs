//! The menu bar / notification area icon.

use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use iced::futures::channel::mpsc;
use iced::futures::{SinkExt, Stream, StreamExt};
use legato_engine::audio::{Command, Speaker, State};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Open,
    OpenAudio,
    Audio(Command),
    ToggleSharing,
    Quit,
}

fn menu_event(id: &str) -> Option<Event> {
    Some(match id {
        "open" => Event::Open,
        "sharing" => Event::ToggleSharing,
        "audio" => Event::OpenAudio,
        "audio-off" => Event::Audio(Command::Off),
        "audio-refresh" => Event::Audio(Command::Refresh),
        "quit" => Event::Quit,
        // A menu event can arrive after a refresh has reordered the list.
        _ => Event::Audio(Command::Select {
            id: id.strip_prefix("audio-output:")?.into(),
        }),
    })
}

fn output_label(speaker: &Speaker) -> String {
    // Windows interprets ampersands and tabs as menu shortcuts.
    let name = speaker
        .name
        .replace(char::is_control, " ")
        .replace('&', "&&");
    let mut label = if speaker.remote {
        format!("Mirror audio, including calls, to {name} (also plays here)")
    } else {
        name
    };
    if !speaker.available {
        label.push_str(" (unavailable)");
    }
    label
}

type Channel = (
    mpsc::UnboundedSender<Event>,
    Mutex<Option<mpsc::UnboundedReceiver<Event>>>,
);

fn channel() -> &'static Channel {
    static CHANNEL: OnceLock<Channel> = OnceLock::new();
    CHANNEL.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded();
        (tx, Mutex::new(Some(rx)))
    })
}

pub struct Tray {
    _icon: TrayIcon,
    sharing: CheckMenuItem,
    audio: Submenu,
}

impl Tray {
    /// Creates the icon. On macOS this must run on the main thread once the app is running.
    pub fn new(sharing: bool, state: &State) -> Result<Self> {
        let open = MenuItem::with_id("open", "Open Legato", true, None);
        let sharing_item = CheckMenuItem::with_id("sharing", "Sharing", true, sharing, None);
        let audio = Submenu::new("Audio output", true);
        let quit = MenuItem::with_id("quit", "Quit Legato", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &open,
            &PredefinedMenuItem::separator(),
            &sharing_item,
            &audio,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let (rgba, w, h) = crate::icons::tray_rgba()?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Legato")
            .with_icon(Icon::from_rgba(rgba, w, h)?)
            .with_icon_as_template(true)
            .build()?;
        let tx = channel().0.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if let Some(event) = menu_event(&event.id.0) {
                let _ = tx.unbounded_send(event);
            }
        }));
        let tray = Self {
            _icon: icon,
            sharing: sharing_item,
            audio,
        };
        tray.set_audio(state)?;
        Ok(tray)
    }

    pub fn set_sharing(&self, on: bool) {
        self.sharing.set_checked(on);
    }

    pub fn set_audio_error(&self, failed: bool) {
        self.audio.set_text(if failed {
            "Audio output · Check audio settings"
        } else {
            "Audio output"
        });
    }

    pub fn set_audio(&self, state: &State) -> Result<()> {
        let menu = &self.audio;
        while menu.remove_at(0).is_some() {}
        // Only show a check once the engine has accepted the selection.
        let add = |id: &str, name: &str, enabled: bool, selected: bool| {
            if selected {
                menu.append(&CheckMenuItem::with_id(id, name, false, true, None))
            } else {
                menu.append(&MenuItem::with_id(id, name, enabled, None))
            }
        };
        add(
            "audio-off",
            "Off · Clear audio setup",
            true,
            state.selected.is_none(),
        )?;
        for remote in [false, true] {
            let mut outputs = state
                .outputs
                .iter()
                .filter(|s| s.remote == remote)
                .peekable();
            if outputs.peek().is_none() {
                continue;
            }
            menu.append(&PredefinedMenuItem::separator())?;
            if !remote {
                menu.append(&MenuItem::new(
                    crate::audio::local_output_heading(state),
                    false,
                    None,
                ))?;
            }
            for speaker in outputs {
                add(
                    &format!("audio-output:{}", speaker.id),
                    &output_label(speaker),
                    speaker.available,
                    state.selected.as_ref() == Some(&speaker.id),
                )?;
            }
        }
        menu.append_items(&[
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id("audio-refresh", "Refresh outputs", true, None),
            &MenuItem::with_id("audio", "Audio settings…", true, None),
        ])?;
        Ok(())
    }
}

/// Tray events, for a subscription. Only the first subscriber gets them.
pub fn events() -> impl Stream<Item = Event> {
    iced::stream::channel(8, async |mut out| {
        let Some(mut rx) = channel().1.lock().unwrap().take() else {
            return;
        };
        while let Some(event) = rx.next().await {
            if out.send(event).await.is_err() {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_mirroring_describes_playback_and_uses_opaque_ids() {
        let mut speaker = Speaker {
            name: "Work & home\tMac".into(),
            available: true,
            remote: true,
            ..Default::default()
        };
        assert_eq!(
            output_label(&speaker),
            "Mirror audio, including calls, to Work && home Mac (also plays here)"
        );
        speaker.remote = false;
        speaker.available = false;
        assert_eq!(output_label(&speaker), "Work && home Mac (unavailable)");
        assert_eq!(
            menu_event("audio-output:peer:id/with spaces"),
            Some(Event::Audio(Command::Select {
                id: "peer:id/with spaces".into()
            }))
        );
        assert_eq!(menu_event("audio-off"), Some(Event::Audio(Command::Off)));
        assert_eq!(
            menu_event("audio-refresh"),
            Some(Event::Audio(Command::Refresh))
        );
        assert_eq!(menu_event("audio"), Some(Event::OpenAudio));
        assert_eq!(menu_event("unexpected"), None);
    }
}
