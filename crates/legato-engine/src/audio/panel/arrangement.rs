//! Each pairing shares just the direction of its audio link. An output owner
//! can have several sources. A source never sends to more than one computer.

use super::*;
use crate::Status;
use legato_audio::AudioBackend;
use legato_net::Session;
use legato_proto::Control;
use legato_proto::audio::{Arrangement, Direction, Signal};

impl Settings {
    fn direction(&self, id: &str) -> Direction {
        if self.selected.as_deref() == Some(id) {
            Direction::Send
        } else if self.sources.contains_key(id) {
            Direction::Receive
        } else {
            Direction::Off
        }
    }

    fn choice(&self, id: &str) -> Option<Arrangement> {
        Some(Arrangement {
            revision: *self.revisions.get(id)?,
            direction: self.direction(id),
        })
    }

    pub(super) fn record_changes(&mut self, old: &Self, peers: &[PairedPeer], confirming: bool) {
        for id in peers.iter().map(key) {
            let direction = self.direction(&id);
            // A saved pre-v3 route is local until explicitly confirmed. Switching
            // speakers or changing gain must not supersede a peer's offline Off.
            let legacy = direction != Direction::Off && !old.revisions.contains_key(&id);
            if old.direction(&id) != direction || (confirming && legacy) {
                self.revisions
                    .entry(id)
                    .and_modify(|r| *r = r.saturating_add(1))
                    .or_insert(NonZeroU64::MIN);
            }
        }
    }

    // Revisions are local to a pair and survive restarts, independent of clock skew.
    // Concurrent edits prefer Off, then the lower endpoint ID's choice.
    fn accepts(&self, id: &str, remote: Arrangement, peer_first: bool) -> bool {
        let Some(local) = self.choice(id) else {
            return true;
        };
        if remote.revision != local.revision {
            return remote.revision > local.revision;
        }
        if remote.direction == Direction::Off || local.direction == Direction::Off {
            return remote.direction == Direction::Off && local.direction != Direction::Off;
        }
        peer_first && remote.direction == local.direction
    }

    fn apply(&mut self, id: &str, remote: Arrangement, default: Option<&Output>) -> Option<String> {
        let other_link = self.device().is_none() && self.selected.as_ref().is_some_and(|s| s != id);
        let other_sources = self.sources.keys().any(|s| s != LOCAL && s != id);
        self.revisions.insert(id.into(), remote.revision);
        let problem = match remote.direction {
            Direction::Off => None,
            Direction::Receive if !other_link && !other_sources => {
                self.mirror_to(id);
                return None;
            }
            Direction::Send if !other_link => {
                if self.device().is_none()
                    && let Some(output) = default
                {
                    self.clear();
                    self.selected = Some(format!("{DEVICE}{}", output.id));
                    self.device_name = output.name.clone();
                }
                if self.device().is_some() {
                    self.sources.entry(id.into()).or_default();
                    return None;
                }
                Some("No default output. Choose a speaker to receive audio.".into())
            }
            _ => Some("Audio is already in use with another computer.".into()),
        };
        // Reject a conflicting request with Off at the same revision. This
        // stops only this link, never reversing or redirecting any other mix.
        if self.direction(id) != Direction::Off {
            self.sources.remove(id);
            if !other_sources {
                self.clear();
            }
        }
        problem
    }
}

impl Panel {
    /// The connection owns this task. Neither disk I/O nor device enumeration
    /// can stall the input loop or the real-time audio worker.
    pub(in crate::audio) fn coordinate<B: AudioBackend + 'static>(
        self: &Arc<Self>,
        session: Arc<Session>,
        status: tokio::sync::mpsc::UnboundedSender<Status>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let id = key(&self.net.store().peer(&session.peer)?);
        let mut remote = session.audio()?.arrangements();
        let mut local = self.settings.subscribe();
        let panel = self.clone();
        let peer_first = session.peer < self.net.id();
        Some(self.runtime.spawn(async move {
            let mut sent = None;
            remote.mark_changed();
            local.mark_changed();
            while !session.is_closed() {
                tokio::select! {
                    Ok(()) = local.changed() => {
                        let next = local.borrow_and_update().choice(&id);
                        if next != sent && let Some(choice) = next {
                            session.send(Control::Audio(Signal::Arrangement(choice)));
                        }
                        sent = next;
                    }
                    Ok(()) = remote.changed() => {
                        let Some(choice) = *remote.borrow_and_update() else { continue };
                        if !local.borrow().accepts(&id, choice, peer_first) { continue }
                        let (panel, session, id) = (panel.clone(), session.clone(), id.clone());
                        let latest = remote.clone();
                        let status = status.clone();
                        if let Err(error) = tokio::task::spawn_blocking(move || {
                            panel.apply_remote::<B>(&session, &id, choice, latest, &status)
                        }).await {
                            tracing::error!("applying audio arrangement: {error}");
                        }
                    }
                    else => break,
                }
            }
        }))
    }

    fn apply_remote<B: AudioBackend>(
        &self,
        session: &Session,
        id: &str,
        remote: Arrangement,
        latest: watch::Receiver<Option<Arrangement>>,
        status: &tokio::sync::mpsc::UnboundedSender<Status>,
    ) {
        // Resolve an initial remote request against the current system default.
        // Once chosen, keep the exact output even if unplugged or no longer default.
        let needs_default =
            remote.direction == Direction::Send && self.settings.borrow().device().is_none();
        let outputs = needs_default.then(B::outputs);
        let mut model = self.model.lock().unwrap();
        if session.is_closed()
            || !model.sharing
            || *latest.borrow() != Some(remote)
            || !self
                .net
                .store()
                .peer(&session.peer)
                .is_some_and(|p| key(&p) == id)
            || !model
                .settings
                .accepts(id, remote, session.peer < self.net.id())
        {
            return;
        }
        if let Some(Ok(devices)) = outputs {
            model.devices = devices;
        } else if needs_default {
            model.devices.clear();
        }
        let mut next = model.settings.clone();
        let default = model.devices.iter().find(|d| needs_default && d.is_default);
        model.problem = next.apply(id, remote, default);
        let start_sending = next.direction(id) == Direction::Send
            && model.settings.direction(id) != Direction::Send;
        if let Err(error) = self.commit(&mut model, next, false) {
            tracing::warn!("saving shared audio arrangement: {error:#}");
        } else if start_sending {
            let _ = status.send(Status::Notice(format!(
                "{} selected this computer’s system audio. Choose Off in Audio to stop mirroring.",
                session.remote.name
            )));
        }
    }
}

#[cfg(test)]
#[test]
fn simultaneous_edits_converge_and_a_missing_default_refuses_a_reversal() {
    let mut settings = Settings::default();
    let choice = |direction| Arrangement {
        revision: NonZeroU64::MIN,
        direction,
    };
    let send = choice(Direction::Send);
    let receive = choice(Direction::Receive);
    let off = choice(Direction::Off);
    assert_eq!(settings.apply("peer", receive, None), None);
    assert_eq!(settings.choice("peer"), Some(send));
    assert!(!settings.accepts("peer", receive, true)); // Already agreed.
    assert!(!settings.accepts("peer", send, false));
    assert!(settings.accepts("peer", send, true));
    assert!(settings.accepts("peer", off, false));
    assert!(settings.apply("peer", send, None).is_some());
    assert_eq!(settings.choice("peer"), Some(off));
    assert!(!settings.accepts("peer", receive, true));
}
