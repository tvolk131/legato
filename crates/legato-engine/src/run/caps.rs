//! The capture callback and the connection loop only enqueue work while
//! holding the desk lock. Calling native APIs there can deadlock a keyboard
//! hook. Native writes and the following keystrokes share the injector FIFO.

use super::*;
use legato_core::locks::CapsLock;

pub(super) struct Desk {
    pub(super) sessions: HashMap<MachineId, Arc<Session>>,
    caps: CapsLock,
    inject: std_mpsc::Sender<Input>,
}

impl Desk {
    pub(super) fn new(inject: std_mpsc::Sender<Input>) -> Result<Self> {
        let mut id = [0; 16];
        getrandom::fill(&mut id)
            .map_err(|e| anyhow::anyhow!("creating a Caps Lock origin: {e}"))?;
        Ok(Self {
            sessions: HashMap::new(),
            caps: CapsLock::new(u128::from_le_bytes(id), platform::caps_lock()),
            inject,
        })
    }

    pub(super) fn connected(&mut self, machine: MachineId, session: Arc<Session>) {
        // Publish the snapshot before capture can send to this connection.
        session.send(self.caps.snapshot());
        self.sessions.insert(machine, session);
    }

    pub(super) fn disconnected(&mut self, machine: MachineId) {
        self.sessions.remove(&machine);
        self.caps.disconnected(machine);
    }

    pub(super) fn press(&mut self, native: bool) {
        self.caps.press();
        for (&machine, session) in &self.sessions {
            session.send(self.caps.progress(machine));
        }
        // A physical key is still in the hook. Let it reach the OS first.
        self.request(!native);
    }

    pub(super) fn request(&self, apply: bool) {
        let _ = self.inject.send(Input::Caps {
            on: self.caps.is_on(),
            apply,
        });
    }

    pub(super) fn receive(&mut self, from: MachineId, msg: Control) {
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

/// Local verification only. No network acknowledgments, idle polling, or
/// promotion of a stale read into an extra press. A new target supersedes
/// pending retries, even when the previous write hasn't settled.
#[derive(Default)]
pub(super) struct NativeCaps {
    pending: Option<Pending>,
}

struct Pending {
    on: bool,
    check: Instant,
    retries: usize,
}

const VERIFY_AFTER: Duration = Duration::from_millis(30);
const RETRY_DELAYS_MS: [u64; 3] = [60, 120, 240];

impl NativeCaps {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|p| p.check)
    }

    pub(super) fn target(&self) -> Option<bool> {
        self.pending.as_ref().map(|p| p.on)
    }

    pub(super) fn request(&mut self, now: Instant, on: bool, apply: bool, set: impl FnOnce(bool)) {
        // A snapshot or Enter can follow immediately behind a toggle. A
        // second SendInput before readback could undo the first one.
        if self.target() == Some(on) {
            return;
        }
        if apply {
            set(on);
        }
        self.pending = Some(Pending {
            on,
            check: now + VERIFY_AFTER,
            retries: 0,
        });
    }

    pub(super) fn tick(
        &mut self,
        now: Instant,
        read: impl FnOnce() -> bool,
        set: impl FnOnce(bool),
    ) {
        let Some(p) = &mut self.pending else { return };
        if now < p.check {
            return;
        }
        if read() == p.on {
            self.pending = None;
        } else if let Some(&delay) = RETRY_DELAYS_MS.get(p.retries) {
            set(p.on);
            p.retries += 1;
            p.check = now + Duration::from_millis(delay);
        } else {
            tracing::warn!(
                desired = p.on,
                attempts = p.retries,
                "Caps Lock still differs after native retries"
            );
            self.pending = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_press_and_immediate_typing_share_the_live_control_stream() {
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
        let mut desk = Desk {
            sessions: HashMap::new(),
            caps: CapsLock::new(1, false),
            inject: tx,
        };
        let peer = MachineId(1);
        let mut remote = CapsLock::new(2, false);
        desk.connected(peer, session.clone());
        remote.receive(peer, &next(&mut events).await).unwrap();
        desk.receive(peer, remote.snapshot());
        remote.receive(peer, &next(&mut events).await).unwrap();

        // A remote toggle, then a physical reversal and a letter without an
        // intervening OS read or peer acknowledgment. No echo may precede it.
        remote.press();
        desk.receive(peer, remote.progress(peer));
        desk.press(true);
        let key = Control::Key {
            usage: 4,
            down: true,
        };
        assert!(session.send(key.clone()));
        let progress = next(&mut events).await;
        assert!(matches!(progress, Control::CapsProgress { presses: 1, .. }));
        remote.receive(peer, &progress).unwrap();
        assert!(!remote.is_on());
        assert_eq!(next(&mut events).await, key);
        desk.disconnected(peer);
        for node in nodes {
            node.shutdown().await;
        }
    }

    #[test]
    fn alternating_keyboards_during_native_settling_queue_both_edges_in_order() {
        let (tx, rx) = std_mpsc::channel();
        let mut desk = Desk {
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

    #[test]
    fn physical_reversal_supersedes_pending_write_without_synthesizing_a_press() {
        let mut native = NativeCaps::default();
        let now = Instant::now();
        let mut writes = vec![];
        native.request(now, true, true, |on| writes.push(on));
        assert_eq!(writes, [true]);
        assert_eq!(native.target(), Some(true));
        native.request(now, true, true, |_| panic!("duplicate native write"));
        native.request(now, false, false, |on| writes.push(on));
        native.tick(now, || panic!("still in the hook"), |on| writes.push(on));
        native.tick(now + VERIFY_AFTER, || false, |on| writes.push(on));
        assert_eq!(writes, [true]);
        assert_eq!(native.deadline(), None);
    }

    #[test]
    fn native_retries_stop_on_success_or_persistent_failure() {
        for settles in [true, false] {
            let mut native = NativeCaps::default();
            let mut writes = vec![];
            native.request(Instant::now(), true, false, |on| writes.push(on));
            for _ in 0..5 {
                let Some(now) = native.deadline() else { break };
                let read = settles && !writes.is_empty();
                native.tick(now, || read, |on| writes.push(on));
            }
            assert_eq!(writes, vec![true; if settles { 1 } else { 3 }]);
            assert_eq!(native.deadline(), None);
        }
    }
}
