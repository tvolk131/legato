//! Audio controls shared by the window and the native tray menu.

use std::collections::VecDeque;

use iced::Task;
use iced::futures::{SinkExt, Stream};
use legato_engine::audio::{Command, Source, State};
use tokio::sync::watch;

use crate::{App, EngineRef, Message, blocking};

/// Only the first choice of a local output should promise automatic setup.
pub fn local_output_heading(state: &State) -> &'static str {
    match state.outputs.iter().filter(|s| s.remote).count() {
        0 => "This PC",
        1 if state.selected.is_none() => {
            "This PC · Play your paired computer’s audio automatically"
        }
        _ => "This PC · Choose sources in Audio settings",
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Panel {
    pub state: State,
    pub picker_open: bool,
    pub error: Option<String>,
    /// Separate from live levels, which keep changing during a drag.
    pub drag: Option<(String, u8)>,
    /// The first command is in flight. Native enumeration and settings writes
    /// can block, and must finish in the order the user made the edits.
    pending: VecDeque<Command>,
}

impl Panel {
    pub fn new(state: State) -> Self {
        Self {
            state,
            ..Self::default()
        }
    }

    pub fn volume(&self, source: &Source) -> u8 {
        if let Some((id, volume)) = &self.drag
            && id == &source.id
        {
            return *volume;
        }
        self.pending
            .iter()
            .rev()
            .find_map(|command| match command {
                Command::Volume { id, volume } if id == &source.id => Some(*volume),
                _ => None,
            })
            .unwrap_or(source.volume)
    }

    pub fn release(&mut self, source: &str) -> Option<Command> {
        let (id, volume) = self.drag.take_if(|(id, _)| id == source)?;
        Some(Command::Volume { id, volume })
    }

    pub fn refreshing(&self) -> bool {
        self.pending.contains(&Command::Refresh)
    }

    pub fn switching(&self) -> bool {
        self.pending
            .iter()
            .any(|cmd| matches!(cmd, Command::Off | Command::Select { .. }))
    }

    fn enqueue(&mut self, command: Command) -> bool {
        match command {
            Command::Refresh if self.refreshing() => return false,
            Command::Off | Command::Select { .. } => {
                self.picker_open = false;
                self.drag = None;
            }
            Command::Refresh => {}
            // A delayed click on the previous mix must not edit its replacement.
            _ if self.switching() => return false,
            _ => {}
        }
        self.pending.push_back(command);
        self.pending.len() == 1
    }
}

impl App {
    pub fn audio_command(&mut self, command: Command) -> Task<Message> {
        if self.model.audio.enqueue(command) {
            self.run_audio_command()
        } else {
            Task::none()
        }
    }

    fn run_audio_command(&self) -> Task<Message> {
        let Some(command) = self.model.audio.pending.front().cloned() else {
            return Task::none();
        };
        let engine = self.engine.clone();
        Task::perform(
            blocking(move || engine.audio_command(command)),
            Message::AudioComplete,
        )
    }

    pub fn audio_complete(&mut self, result: Result<(), String>) -> Task<Message> {
        self.model.audio.pending.pop_front();
        if let Err(error) = &result {
            tracing::warn!("Audio command failed: {error}");
        }
        if let Some(tray) = &self.tray {
            tray.set_audio_error(result.is_err());
        }
        self.model.audio.error = result.err();
        self.sync_audio();
        self.run_audio_command()
    }

    pub fn sync_audio(&mut self) {
        // Never restore a snapshot queued before our own edit.
        let state = self.engine.audio_updates().borrow().clone();
        let panel = &mut self.model.audio;
        if panel.state.selected != state.selected
            || panel
                .drag
                .as_ref()
                .is_some_and(|(id, _)| !state.sources.iter().any(|s| s.enabled && &s.id == id))
        {
            panel.drag = None;
        }
        if let Some(tray) = &self.tray
            && (panel.state.outputs != state.outputs || panel.state.selected != state.selected)
            && let Err(e) = tray.set_audio(&state)
        {
            tracing::warn!("Updating tray audio outputs: {e:#}");
        }
        panel.state = state;
    }
}

pub fn stream((engine, visible): &(EngineRef, bool)) -> impl Stream<Item = Message> + use<> {
    updates(engine.0.audio_updates(), *visible)
}

/// Keep quick switching available when the window is closed, without waking
/// Iced (and redrawing the viewer) for changes to meters or playback stats.
fn updates(mut rx: watch::Receiver<State>, visible: bool) -> impl Stream<Item = Message> {
    iced::stream::channel(1, async move |mut out| {
        let mut last = None;
        loop {
            let notify = {
                let state = rx.borrow_and_update();
                if visible {
                    true
                } else if last.as_ref().is_some_and(|(selected, outputs)| {
                    selected == &state.selected && outputs == &state.outputs
                }) {
                    false
                } else {
                    last = Some((state.selected.clone(), state.outputs.clone()));
                    true
                }
            };
            if notify && out.send(Message::AudioChanged).await.is_err() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::{FutureExt, StreamExt};
    use legato_engine::audio::Speaker;
    use std::assert_matches;

    #[tokio::test]
    async fn tray_follows_output_changes_but_only_an_open_mixer_follows_levels() {
        let (tx, rx) = watch::channel(State {
            outputs: vec![Speaker {
                id: "usb".into(),
                ..Default::default()
            }],
            sources: vec![Source::default()],
            ..Default::default()
        });
        let mut tray = std::pin::pin!(updates(rx.clone(), false));
        let mut mixer = std::pin::pin!(updates(rx, true));
        assert_matches!(tray.next().await, Some(Message::AudioChanged));
        assert_matches!(mixer.next().await, Some(Message::AudioChanged));

        tx.send_modify(|state| state.sources[0].level = 72);
        assert!(tray.next().now_or_never().is_none());
        assert_matches!(mixer.next().await, Some(Message::AudioChanged));
        tx.send_modify(|state| state.outputs[0].available = true);
        assert_matches!(tray.next().await, Some(Message::AudioChanged));
        tx.send_modify(|state| state.selected = Some("usb".into()));
        assert_matches!(tray.next().await, Some(Message::AudioChanged));

        drop(tx);
        assert!(tray.next().await.is_none());
        assert_matches!(mixer.next().await, Some(Message::AudioChanged));
        assert!(mixer.next().await.is_none());
    }

    #[test]
    fn volume_drafts_survive_meter_updates_and_commit_only_on_matching_release() {
        let mut panel = Panel::default();
        let mut source = Source {
            id: "mac".into(),
            volume: 90,
            ..Default::default()
        };
        for volume in [74, 72, 69] {
            panel.drag = Some((source.id.clone(), volume));
            source.level += 1;
            assert_eq!(panel.volume(&source), volume);
            assert!(panel.pending.is_empty());
        }
        assert_eq!(panel.release("pc"), None);
        let volume = panel.release(&source.id).unwrap();
        assert_eq!(
            volume,
            Command::Volume {
                id: "mac".into(),
                volume: 69
            }
        );
        assert_eq!(panel.release(&source.id), None);
        assert!(panel.enqueue(volume));
        assert_eq!(panel.volume(&source), 69);
        panel.pending.pop_front();
        assert_eq!(panel.volume(&source), 90);
    }

    #[test]
    fn serializes_selection_after_enumeration_and_discards_stale_mixer_edits() {
        let mut panel = Panel {
            picker_open: true,
            ..Default::default()
        };
        let select = Command::Select { id: "usb".into() };
        assert!(panel.enqueue(Command::Refresh));
        assert!(!panel.enqueue(Command::Refresh));
        assert!(!panel.enqueue(select.clone()));
        assert!(!panel.picker_open);
        assert!(!panel.enqueue(Command::Enable {
            id: "mac".into(),
            enabled: true
        }));
        assert!(!panel.enqueue(Command::Mute {
            id: "mac".into(),
            muted: true
        }));
        assert!(!panel.enqueue(Command::Off));
        assert!(!panel.enqueue(Command::Volume {
            id: "mac".into(),
            volume: 32
        }));
        assert_eq!(panel.pending, [Command::Refresh, select, Command::Off]);
    }
}
