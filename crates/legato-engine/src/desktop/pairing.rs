use std::sync::Arc;

use anyhow::{Result, ensure};
use legato_net::{EndpointId, NearbyEvent, PairAttempt, PairOutcome};
use n0_future::StreamExt;
use tokio::task::JoinHandle;

use super::{Connection, Device, Engine, Pairing, Stage, Status};

#[derive(Default)]
pub(crate) struct PairingTasks {
    discovery: Option<JoinHandle<()>>,
    listener: Option<JoinHandle<()>>,
    request: Option<JoinHandle<()>>,
    attempt: Option<PairAttempt>,
    generation: u64,
}

impl Drop for PairingTasks {
    fn drop(&mut self) {
        for task in [&self.discovery, &self.listener, &self.request]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
    }
}

impl Engine {
    /// Keep discovery warm for the device badge. Incoming requests are gated
    /// separately by the lifetime of the Add a device dialog.
    pub fn discover(self: &Arc<Self>, show_badge: bool) {
        let mut tasks = self.pairing.lock().unwrap();
        if tasks.discovery.is_some() {
            return;
        }
        let net = self.net.clone();
        let weak = Arc::downgrade(self);
        tasks.discovery = Some(tokio::spawn(async move {
            let mut events = match net.nearby().await {
                Ok(events) => events,
                Err(e) => {
                    if let Some(engine) = weak.upgrade() {
                        engine.notice(format!("Couldn't look for nearby devices: {e:#}"));
                    }
                    return;
                }
            };
            while let Some(event) = events.next().await {
                let Some(engine) = weak.upgrade() else { return };
                // macOS only shows nearby devices in the sheet. Keep the list
                // warm without waking Swift for every discovery announcement.
                let visible = show_badge || engine.pairing.lock().unwrap().listener.is_some();
                engine.desktop.send_if_modified(|s| {
                    match event {
                        NearbyEvent::Found(p) => {
                            let device = Device {
                                id: p.id,
                                name: p.name,
                                os: p.os,
                            };
                            if s.nearby.contains(&device) {
                                return false;
                            }
                            s.nearby.retain(|n| n.id != p.id);
                            s.nearby.push(device);
                            s.nearby.sort_by(|a, b| a.name.cmp(&b.name));
                        }
                        NearbyEvent::Lost(id) => s.nearby.retain(|n| n.id != id),
                    }
                    visible
                });
            }
        }));
    }

    pub fn listen_for_pairing(self: &Arc<Self>, open: bool) {
        let mut tasks = self.pairing.lock().unwrap();
        if !open {
            self.net.stop_listening_for_pairing();
            if let Some(task) = tasks.listener.take() {
                task.abort();
            }
        } else if tasks.listener.is_none() {
            let mut incoming = self.net.listen_for_pairing();
            let weak = Arc::downgrade(self);
            tasks.listener = Some(tokio::spawn(async move {
                while let Some(attempt) = incoming.recv().await {
                    let Some(engine) = weak.upgrade() else { return };
                    engine.install_attempt(None, Ok(attempt));
                }
            }));
        }
    }

    fn notice(&self, text: String) {
        let _ = self.status.send(Status::Notice(text));
    }

    pub fn pair(self: &Arc<Self>, id: EndpointId) -> Result<()> {
        let mut tasks = self.pairing.lock().unwrap();
        ensure!(
            self.desktop.borrow().pairing.is_none(),
            "pairing already in progress"
        );
        tasks.generation += 1;
        let generation = tasks.generation;
        self.desktop.send_modify(|s| {
            s.pairing = Some(Pairing {
                id: id.to_string(),
                name: s.name_of(&id),
                code: None,
                incoming: false,
                stage: Stage::Connecting,
            })
        });
        let net = self.net.clone();
        let weak = Arc::downgrade(self);
        tasks.request = Some(tokio::spawn(async move {
            let result = net.pair(id).await;
            if let Some(engine) = weak.upgrade() {
                engine.install_attempt(Some(generation), result);
            }
        }));
        Ok(())
    }

    fn install_attempt(&self, outgoing: Option<u64>, result: Result<PairAttempt>) {
        let mut tasks = self.pairing.lock().unwrap();
        let stale = match outgoing {
            Some(g) => g != tasks.generation,
            None => tasks.listener.is_none() || self.desktop.borrow().pairing.is_some(),
        };
        if stale {
            if let Ok(a) = result {
                decline(a);
            }
            return;
        }
        tasks.request = None;
        match result {
            Ok(a) => {
                self.desktop.send_modify(|s| {
                    s.pairing = Some(Pairing {
                        id: a.peer.id.to_string(),
                        name: a.peer.name.clone(),
                        code: Some(a.code),
                        incoming: a.incoming,
                        stage: Stage::Confirm,
                    })
                });
                tasks.attempt = Some(a);
            }
            Err(e) => {
                self.desktop.send_modify(|s| s.pairing = None);
                self.notice(format!("Pairing failed: {e:#}"));
            }
        }
    }

    pub fn confirm_pair(self: &Arc<Self>, accept: bool) -> Result<()> {
        let mut tasks = self.pairing.lock().unwrap();
        if !accept {
            tasks.generation += 1;
            if let Some(task) = tasks.request.take() {
                task.abort();
            }
            if let Some(a) = tasks.attempt.take() {
                decline(a);
            }
            self.desktop.send_modify(|s| s.pairing = None);
            return Ok(());
        }
        let attempt = tasks
            .attempt
            .take()
            .ok_or_else(|| anyhow::anyhow!("no pairing attempt"))?;
        self.desktop
            .send_modify(|s| s.pairing.as_mut().unwrap().stage = Stage::Waiting);
        let generation = tasks.generation;
        let weak = Arc::downgrade(self);
        tasks.request = Some(tokio::spawn(async move {
            let result = attempt.decide(true).await;
            let Some(engine) = weak.upgrade() else { return };
            let mut tasks = engine.pairing.lock().unwrap();
            if tasks.generation != generation {
                return;
            }
            tasks.request = None;
            engine.desktop.send_modify(|s| {
                s.pairing = None;
                if let Ok(PairOutcome::Paired(p)) = &result {
                    s.refresh(&engine.net);
                    if let Some(row) = s
                        .paired
                        .iter_mut()
                        .find(|row| row.device.id == p.id && !row.connected())
                    {
                        row.connection = Connection::Offline;
                    }
                }
            });
            match result {
                Ok(PairOutcome::Paired(p)) => {
                    engine.audio.pairings_changed();
                    engine.notice(format!(
                        "Paired with \"{}\". Arrange its displays to start sharing.",
                        p.name
                    ));
                    if let Err(e) = engine.start_sharing() {
                        engine.notice(format!("{e:#}"));
                    }
                }
                Ok(PairOutcome::DeclinedThere) => {
                    engine.notice("The other device declined pairing.".into())
                }
                Ok(PairOutcome::DeclinedHere) => {}
                Err(e) => engine.notice(format!("Pairing failed: {e:#}")),
            }
        }));
        Ok(())
    }
}

fn decline(attempt: PairAttempt) {
    tokio::spawn(async move {
        let _ = attempt.decide(false).await;
    });
}
