//! Shared desktop behavior. Both native apps read the latest facts and consume
//! one-shot notifications separately. Input, video and meters stay off this path.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use legato_net::{EndpointId, Net, PathKind};
use legato_proto::{FilePurpose, Os, Point, Screens};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    Config, Engine, Status,
    arrange::{self, Editor, EditorPeer},
    config::{KeyMapping, Remap},
    describe, describe_peer_issue,
};

mod pairing;
#[cfg(test)]
mod tests;
pub(crate) use pairing::PairingTasks;

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub id: EndpointId,
    pub name: String,
    pub os: Option<Os>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Paired {
    pub device: Device,
    pub connection: Connection,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Connection {
    #[default]
    Offline,
    Issue(String),
    /// A connected session can be between paths.
    Connected(Option<(PathKind, Duration)>),
}

impl Paired {
    pub fn connected(&self) -> bool {
        matches!(self.connection, Connection::Connected(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Connecting,
    Confirm,
    Waiting,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pairing {
    pub id: String,
    pub name: String,
    #[serde(serialize_with = "serialize_code")]
    pub code: Option<u32>,
    pub incoming: bool,
    pub stage: Stage,
}

fn serialize_code<S: serde::Serializer>(
    code: &Option<u32>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&code.map(|n| format!("{n:06}")).unwrap_or_default())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub sharing: bool,
    pub paired: Vec<Paired>,
    pub nearby: Vec<Device>,
    pub pairing: Option<Pairing>,
    pub active: Option<EndpointId>,
    pub known: HashMap<EndpointId, Screens>,
    pub placed_us: HashMap<EndpointId, Point>,
}

impl State {
    pub fn paired(&self, id: &EndpointId) -> Option<&Paired> {
        self.paired.iter().find(|p| &p.device.id == id)
    }

    pub fn name_of(&self, id: &EndpointId) -> String {
        self.paired(id)
            .map(|p| &p.device)
            .or_else(|| self.nearby.iter().find(|p| &p.id == id))
            .map_or_else(|| id.fmt_short().to_string(), |p| p.name.clone())
    }

    pub fn editor(&self, local: &Screens, config: &Config) -> Editor {
        let peers: Vec<_> = self
            .paired
            .iter()
            .filter_map(|p| {
                let id = p.device.id;
                Some(EditorPeer {
                    id,
                    name: &p.device.name,
                    screens: self.known.get(&id).filter(|s| !s.displays.is_empty())?,
                    placed_us_at: self.placed_us.get(&id).copied(),
                })
            })
            .collect();
        Editor::new(local, &peers, config)
    }

    pub(super) fn refresh(&mut self, net: &Net) {
        self.paired = net
            .paired_peers()
            .into_iter()
            .map(|p| {
                let old = self.paired(&p.id);
                Paired {
                    device: Device {
                        id: p.id,
                        name: p.name,
                        os: Some(p.os),
                    },
                    connection: old.map(|p| p.connection.clone()).unwrap_or_default(),
                }
            })
            .collect();
    }

    fn set_connection(&mut self, net: &Net, id: EndpointId, connection: Connection) {
        // The handshake can complete before the pairing task resumes.
        if self.paired(&id).is_none() {
            self.refresh(net);
        }
        if let Some(peer) = self.paired.iter_mut().find(|p| p.device.id == id) {
            peer.connection = connection;
        }
    }

    fn disconnected(&mut self, id: EndpointId) {
        self.placed_us.remove(&id);
        if self.active == Some(id) {
            self.active = None;
        }
    }

    fn update(&mut self, net: &Net, status: &Status) -> bool {
        match status {
            Status::Sharing(on) => {
                self.sharing = *on;
                if !on {
                    self.active = None;
                    self.placed_us.clear();
                    for p in &mut self.paired {
                        p.connection = Connection::Offline;
                    }
                }
            }
            Status::Controlling(id) | Status::ControlledBy(id) => self.active = *id,
            Status::PeerPlacedUs { id, offset } => match offset {
                Some(o) => {
                    self.placed_us.insert(*id, *o);
                }
                None => {
                    self.placed_us.remove(id);
                }
            },
            Status::PeerConnected { id, path, .. } => {
                self.set_connection(net, *id, Connection::Connected(*path))
            }
            Status::PeerIssue { id, issue } => {
                self.set_connection(net, *id, Connection::Issue(describe_peer_issue(issue)))
            }
            Status::PeerPathChanged { id, path } => {
                if !self.paired(id).is_some_and(Paired::connected) {
                    return false;
                }
                self.set_connection(net, *id, Connection::Connected(*path));
            }
            Status::PeerDisconnected { id, .. } => {
                self.set_connection(net, *id, Connection::Offline);
                self.disconnected(*id);
            }
            _ => return false,
        }
        true
    }
}

/// A single committed edit. Window-local drafts stay in the UI.
#[derive(Debug, Deserialize)]
#[serde(
    tag = "key",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Setting {
    Clipboard(bool),
    Remap(bool),
    InvertWheel(bool),
    PushDistance(f64),
    Controller(Option<String>),
}

impl Setting {
    pub fn apply(self, config: &mut Config) -> Result<()> {
        match self {
            Self::Clipboard(on) => config.clipboard.enabled = on,
            Self::Remap(on) => config.keys.remap = if on { Remap::Auto } else { Remap::None },
            Self::InvertWheel(on) => config.scrolling.invert_wheel = on,
            Self::PushDistance(distance) => {
                ensure!(
                    (0.0..=200.0).contains(&distance),
                    "push distance must be between 0 and 200"
                );
                config.switching.push_distance = distance;
            }
            Self::Controller(id) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs();
                config.control.controller = id;
                config.control.updated_at = now.max(config.control.updated_at.saturating_add(1));
            }
        }
        Ok(())
    }
}

impl Config {
    pub fn add_key_mapping(&mut self, mapping: KeyMapping) {
        self.keys
            .mappings
            .retain(|m| (m.target, m.from) != (mapping.target, mapping.from));
        self.keys.mappings.push(mapping);
    }

    pub fn remove_key_mapping(&mut self, mapping: KeyMapping) {
        self.keys.mappings.retain(|m| *m != mapping);
    }
}

#[derive(Debug, Clone)]
pub enum Notification {
    Notice(String),
    TransferFailed(String),
    Received {
        message: String,
        reveal: Vec<PathBuf>,
    },
    ExtendEnded {
        id: EndpointId,
        generation: u64,
        reason: String,
    },
}

impl Engine {
    pub fn desktop_updates(&self) -> watch::Receiver<State> {
        self.desktop.subscribe()
    }

    pub fn desktop(&self) -> State {
        self.desktop.borrow().clone()
    }

    pub(super) fn publish(&self, status: Status) {
        self.desktop
            .send_if_modified(|s| s.update(&self.net, &status));
        let _ = self.status.send(status);
    }

    pub fn forget(&self, id: EndpointId) -> Result<()> {
        self.net.unpair(&id).context("Couldn't unpair")?;
        self.audio.pairings_changed();
        self.desktop.send_modify(|s| {
            s.disconnected(id);
            s.refresh(&self.net);
        });
        self.update_config(|c| {
            c.forget_neighbor(&id.to_string());
        })
        .context("Device forgotten, but its saved display position couldn't be removed")
    }

    pub fn place(&self, id: EndpointId, top_left: Point) -> Result<()> {
        ensure!(
            top_left.x.is_finite() && top_left.y.is_finite(),
            "invalid position"
        );
        let editor = self
            .desktop()
            .editor(&self.screens.borrow(), &self.config());
        let snapped = editor
            .snap(id, top_left)
            .context("this device's displays aren't known yet")?;
        self.update_config(|c| arrange::place(c, id, snapped))
    }

    pub fn edit(&self, setting: Setting) -> Result<()> {
        self.try_update_config(|c| setting.apply(c))
    }

    /// The desktop consumes the same ordered event log as the CLI. Only actions
    /// that must happen once are delivered to the window.
    pub async fn next_notification(&self) -> Notification {
        loop {
            let event = self.next_status().await;
            let name = |id: &EndpointId| self.desktop.borrow().name_of(id);
            let text = describe(&event, name);
            if let Some(text) = &text {
                tracing::info!("{text}");
            }
            match event {
                Status::Notice(text) | Status::Problem(text) => return Notification::Notice(text),
                Status::Error(e) => return Notification::Notice(format!("Sharing stopped: {e}")),
                Status::FilesSending { .. } | Status::FilesSent { .. } => {
                    return Notification::Notice(text.unwrap());
                }
                Status::FileTransferFailed { .. } => {
                    return Notification::TransferFailed(text.unwrap());
                }
                Status::FilesReceived(r) => {
                    let from = name(&r.from);
                    if r.purpose == FilePurpose::Clipboard {
                        return Notification::Notice(format!(
                            "Files copied on \"{from}\" are ready to paste."
                        ));
                    }
                    return Notification::Received {
                        message: format!(
                            "Received {} item(s) from \"{from}\" in Downloads/Legato.",
                            r.paths.len()
                        ),
                        reveal: if r.purpose == FilePurpose::Drop {
                            r.paths
                        } else {
                            Vec::new()
                        },
                    };
                }
                Status::ExtendEnded {
                    id,
                    generation,
                    reason,
                } => {
                    return Notification::ExtendEnded {
                        id,
                        generation,
                        reason,
                    };
                }
                _ => {}
            }
        }
    }
}
