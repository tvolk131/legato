//! The sharing loop owns peer state by paired endpoint. Capture only needs
//! routes by connection. Publishing a route and its initial Caps Lock snapshot
//! under one lock keeps a press or keystroke from overtaking the snapshot.

use std::collections::{HashMap, hash_map::Entry};
use std::sync::RwLock;

use legato_core::controller::Action;
use legato_core::locks::CapsLock;
use legato_proto::features::CLIPBOARD;
use legato_proto::{ControlMode, Point};

use crate::arrange::{self, ConnectedPeer};

use super::*;

pub(super) struct Peer {
    pub machine: MachineId,
    pub session: Arc<Session>,
    pub screens: Screens,
    pub may_drive: bool,
    pub last_viewer_request: u64,
    /// Where the peer placed us, if it did.
    pub placed_us_at: Option<Point>,
}

impl Peer {
    pub fn remap(&self, config: &Config) -> CaptureCommand {
        let map = config
            .keys
            .remap_for(crate::this_os(), self.session.remote.os);
        CaptureCommand::SetRemap(self.machine, map)
    }
}

/// The policy advertised to a peer also determines whether we accept its input.
fn announce_mode(session: &Session, config: &Config) -> bool {
    session.send(Control::ControlMode(ControlMode {
        controller: config.control.controller.clone(),
        updated_at: config.control.updated_at,
    }));
    config.control.allows(&session.peer.to_string())
}

pub(super) struct Peers {
    by_id: HashMap<EndpointId, Peer>,
    next_machine: u32,
    pub routes: Arc<RwLock<Routes>>,
}

impl Peers {
    pub fn new(inject: std_mpsc::Sender<Input>) -> Result<Self> {
        let mut id = [0; 16];
        getrandom::fill(&mut id)
            .map_err(|e| anyhow::anyhow!("creating a Caps Lock origin: {e}"))?;
        Ok(Self::with_caps(
            inject,
            CapsLock::new(u128::from_le_bytes(id), platform::caps_lock()),
        ))
    }

    fn with_caps(inject: std_mpsc::Sender<Input>, caps: CapsLock) -> Self {
        Self {
            by_id: HashMap::new(),
            next_machine: 1,
            routes: Arc::new(RwLock::new(Routes {
                sessions: HashMap::new(),
                caps,
                inject,
            })),
        }
    }

    pub fn capture_sink(&self, notices: Notices) -> impl FnMut(Action) + use<> {
        let routes = self.routes.clone();
        let mut active = None;
        move |action| {
            match action {
                Action::CapsPress { native } => routes.write().unwrap().press(native),
                Action::CheckCapsLock => routes.read().unwrap().request(false),
                Action::Send { to, msg } => {
                    if matches!(msg, Control::Enter { .. }) {
                        active = Some(to);
                        let _ = notices.send((to, InputNotice::Controlling(true)));
                    }
                    if let Some(s) = routes.read().unwrap().sessions.get(&to) {
                        s.send(msg);
                    }
                }
                Action::Datagram { to, msg } => {
                    if let Some(s) = routes.read().unwrap().sessions.get(&to) {
                        s.send_datagram(&msg);
                    }
                }
                Action::Release { .. } | Action::Unpark => {
                    if let Some(machine) = active.take() {
                        let _ = notices.send((machine, InputNotice::Controlling(false)));
                    }
                }
                // Still on the same peer, just shown in the portal window again.
                Action::Capture | Action::EnterPortal { .. } | Action::ShowOnPortal { .. } => {}
                Action::Drop { to, files } => {
                    let _ = notices.send((to, InputNotice::Drop(files)));
                }
            }
        }
    }

    pub fn session(&self, machine: MachineId) -> Option<Arc<Session>> {
        self.routes
            .read()
            .unwrap()
            .sessions
            .get(&machine)
            .filter(|s| s.is_active())
            .cloned()
    }

    pub fn connect(&mut self, session: Arc<Session>, config: &Config) -> Option<&Peer> {
        if !session.is_active() {
            return None;
        }
        // Net queues Disconnected before a replacement. Never overwrite
        // a live route or let a reconnect inherit queued capture actions.
        let Entry::Vacant(slot) = self.by_id.entry(session.peer) else {
            tracing::warn!(peer = %session.peer, "duplicate connection event");
            return None;
        };
        let machine = MachineId(self.next_machine);
        self.next_machine = machine.0.checked_add(1).expect("exhausted session IDs");
        let peer = slot.insert(Peer {
            machine,
            screens: session.remote.screens.clone(),
            may_drive: announce_mode(&session, config),
            last_viewer_request: 0,
            placed_us_at: None,
            session,
        });
        let mut routes = self.routes.write().unwrap();
        peer.session.send(routes.caps.snapshot());
        routes.sessions.insert(machine, peer.session.clone());
        Some(peer)
    }

    pub fn disconnect(&mut self, id: EndpointId) -> Option<Peer> {
        let peer = self.by_id.remove(&id)?;
        let mut routes = self.routes.write().unwrap();
        routes.sessions.remove(&peer.machine);
        routes.caps.disconnected(peer.machine);
        let _ = routes.inject.send(Input::Disconnected(peer.machine));
        Some(peer)
    }

    pub fn active(&self, id: EndpointId) -> Option<&Peer> {
        self.by_id.get(&id).filter(|p| p.session.is_active())
    }

    pub fn active_mut(&mut self, id: EndpointId) -> Option<&mut Peer> {
        self.by_id.get_mut(&id).filter(|p| p.session.is_active())
    }

    /// Build the shared desk and tell each peer where we placed it.
    pub fn arrange(&self, local: &Screens, config: &Config) -> (Layout, Vec<String>) {
        let connected: Vec<ConnectedPeer<'_>> = self
            .by_id
            .values()
            .map(|p| ConnectedPeer {
                machine: p.machine,
                id: p.session.peer.to_string(),
                name: &p.session.remote.name,
                screens: &p.screens,
                placed_us_at: p.placed_us_at,
            })
            .collect();
        let (layout, problems) = arrange::build(local, &connected, config);
        for p in self.by_id.values() {
            let id = p.session.peer.to_string();
            let ours = config.neighbors.iter().any(|n| n.is_for(&id));
            let offset = ours
                .then(|| layout.machine(p.machine).map(|m| m.offset))
                .flatten();
            p.session.send(Control::Placement { offset });
        }
        (layout, problems)
    }

    pub fn configure(
        &mut self,
        new: &Config,
        old: &Config,
        capture: &Capture,
        inject: &std_mpsc::Sender<Input>,
    ) {
        capture.send(CaptureCommand::SetConfig(controller_config(new)));
        let _ = inject.send(Input::InvertWheel(new.scrolling.invert_wheel));
        let mode_changed = new.control != old.control;
        for p in self.by_id.values_mut() {
            capture.send(p.remap(new));
            if mode_changed {
                let allowed = announce_mode(&p.session, new);
                if p.may_drive && !allowed {
                    let _ = inject.send(Input::Disconnected(p.machine));
                }
                p.may_drive = allowed;
            }
        }
    }
}

// The capture callback and sharing loop only enqueue work while holding
// this lock. Native API calls here can deadlock a keyboard hook.
pub(super) struct Routes {
    sessions: HashMap<MachineId, Arc<Session>>,
    caps: CapsLock,
    inject: std_mpsc::Sender<Input>,
}

impl Routes {
    pub fn clipboard(&self) -> Vec<Arc<Session>> {
        self.sessions
            .values()
            .filter(|s| s.features.supports(CLIPBOARD) && s.is_active())
            .cloned()
            .collect()
    }

    fn press(&mut self, native: bool) {
        self.caps.press();
        for (&machine, session) in &self.sessions {
            session.send(self.caps.progress(machine));
        }
        // A physical key is still in the hook. Let it reach the OS first.
        self.request(!native);
    }

    pub fn request(&self, apply: bool) {
        let _ = self.inject.send(Input::Caps {
            on: self.caps.is_on(),
            apply,
        });
    }

    pub fn receive(&mut self, from: MachineId, msg: Control) {
        let before = self.caps.is_on();
        match self.caps.receive(from, &msg) {
            Err(reason) => tracing::warn!("Ignoring Caps Lock update: {reason}"),
            Ok(changed) => {
                let snapshot = matches!(msg, Control::CapsSnapshot { .. });
                if before != self.caps.is_on() {
                    self.request(true);
                } else if snapshot {
                    // Recheck native state on reconnect even if no counters changed.
                    self.request(false);
                }
                if changed {
                    // A third machine may be reachable only through us. A
                    // progress frame always means *our* presses, so relay a
                    // snapshot. No response to a normal two-computer press.
                    for (&machine, session) in &self.sessions {
                        if machine != from || snapshot {
                            session.send(self.caps.snapshot());
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_caps_press_and_immediate_typing_share_the_live_control_stream() {
        async fn next(events: &mut mpsc::UnboundedReceiver<SessionEvent>) -> Control {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match events.recv().await.unwrap() {
                        SessionEvent::Control { msg, .. } => return msg,
                        SessionEvent::PathChanged { .. } => {}
                        event => panic!("unexpected event {event:?}"),
                    }
                }
            })
            .await
            .unwrap()
        }

        let root = tempfile::tempdir().unwrap();
        let (nodes, session, mut events) =
            crate::files::receive_tests::connected(root.path()).await;
        let (tx, _rx) = std_mpsc::channel();
        let mut peers = Peers::with_caps(tx, CapsLock::new(1, false));
        let peer = peers
            .connect(session.clone(), &Config::default())
            .unwrap()
            .machine;
        let routes = &peers.routes;
        let mut remote = CapsLock::new(2, false);
        assert!(matches!(next(&mut events).await, Control::ControlMode(_)));
        remote.receive(peer, &next(&mut events).await).unwrap();
        routes.write().unwrap().receive(peer, remote.snapshot());
        remote.receive(peer, &next(&mut events).await).unwrap();

        // A remote toggle, then a physical reversal and a letter without an
        // intervening OS read or peer acknowledgment. No echo may precede it.
        remote.press();
        let key = Control::Key {
            usage: 4,
            down: true,
        };
        routes.write().unwrap().receive(peer, remote.progress(peer));
        let (notices, _) = mpsc::unbounded_channel();
        let mut capture = peers.capture_sink(notices);
        capture(Action::CapsPress { native: true });
        capture(Action::Send {
            to: peer,
            msg: key.clone(),
        });
        let progress = next(&mut events).await;
        assert!(matches!(progress, Control::CapsProgress { presses: 1, .. }));
        remote.receive(peer, &progress).unwrap();
        assert!(!remote.is_on());
        assert_eq!(next(&mut events).await, key);
        peers.disconnect(session.peer);
        assert!(matches!(
            peers.routes.read().unwrap().caps.progress(peer),
            Control::CapsSnapshot { .. }
        ));
        for node in nodes {
            node.shutdown().await;
        }
    }

    #[tokio::test]
    async fn reconnect_retires_capture_and_injection_routes_even_after_the_session_closes() {
        let root = tempfile::tempdir().unwrap();
        let (nodes, old, _events) = crate::files::receive_tests::connected(root.path()).await;
        let (tx, rx) = std_mpsc::channel();
        let mut peers = Peers::with_caps(tx, CapsLock::new(1, false));
        let config = Config::default();
        let id = old.peer;
        let first = peers.connect(old.clone(), &config).unwrap().machine;
        assert_ne!(first, MachineId::LOCAL);
        assert!(peers.connect(old.clone(), &config).is_none());
        peers.active_mut(id).unwrap().last_viewer_request = 9;
        assert_eq!(peers.routes.read().unwrap().clipboard().len(), 1);
        let (tx, mut notices) = mpsc::unbounded_channel();
        let mut capture = peers.capture_sink(tx);
        capture(Action::Drop {
            to: first,
            files: vec!["note.txt".into()],
        });

        // Net can retire a session before the loop handles its disconnect.
        for node in &nodes {
            node.stop_sessions();
        }
        assert!(peers.active(id).is_none() && peers.active_mut(id).is_none());
        assert!(peers.routes.read().unwrap().clipboard().is_empty());
        assert_eq!(peers.disconnect(id).unwrap().machine, first);
        assert!(peers.routes.read().unwrap().sessions.is_empty());
        assert!(peers.disconnect(id).is_none());
        assert!(matches!(rx.try_recv(), Ok(Input::Disconnected(m)) if m == first));
        assert!(rx.try_recv().is_err());

        let mut events = nodes[0].start_sessions(old.remote.clone());
        let _other = nodes[1].start_sessions(old.remote.clone());
        let Some(SessionEvent::Connected(new)) =
            tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await
                .unwrap()
        else {
            panic!()
        };
        let second = peers.connect(new.clone(), &config).unwrap().machine;
        assert_ne!(first, second);
        assert!(peers.connect(old, &config).is_none());
        assert_eq!(peers.active(id).unwrap().last_viewer_request, 0);
        let (target, InputNotice::Drop(_)) = notices.try_recv().unwrap() else {
            panic!("expected the queued file drop");
        };
        assert_eq!(target, first);
        assert!(peers.session(target).is_none());
        assert!(Arc::ptr_eq(&peers.session(second).unwrap(), &new));
        for node in nodes {
            node.shutdown().await;
        }
    }

    #[test]
    fn alternating_keyboards_during_native_settling_queue_both_caps_edges_in_order() {
        let (tx, rx) = std_mpsc::channel();
        let mut desk = Routes {
            sessions: HashMap::new(),
            caps: CapsLock::new(1, false),
            inject: tx,
        };
        let mut other = CapsLock::new(2, false);
        let peer = MachineId(1);
        other.receive(peer, &desk.caps.snapshot()).unwrap();
        desk.receive(peer, other.snapshot());
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Caps {
                on: false,
                apply: false
            })
        ));
        for _ in 0..100 {
            other.press();
            let msg = other.progress(peer);
            desk.receive(peer, msg.clone());
            desk.press(true);
            desk.receive(peer, msg);
            assert!(matches!(
                rx.try_recv(),
                Ok(Input::Caps {
                    on: true,
                    apply: true
                })
            ));
            assert!(matches!(
                rx.try_recv(),
                Ok(Input::Caps {
                    on: false,
                    apply: false
                })
            ));
            assert!(
                rx.try_recv().is_err(),
                "duplicate progress must not schedule a write"
            );
            other.receive(peer, &desk.caps.progress(peer)).unwrap();
            assert!(!other.is_on() && !desk.caps.is_on());
        }
    }
}
