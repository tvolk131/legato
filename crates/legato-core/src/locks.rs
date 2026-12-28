//! One Caps Lock across the desk. Every physical press counts, even when two
//! keyboards toggle before either machine hears from the other. Native readback
//! is never a source of presses.

use std::collections::{BTreeMap, HashMap};

use legato_proto::{Control, MAX_CAPS_ORIGINS};

use crate::MachineId;

/// An established group wins over a new arrival. Break ties by lowest ID,
/// including when two groups meet. A sender can only move up in priority
/// (towards a smaller value), never back to a discarded proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Epoch {
    solo: bool,
    id: u128,
}

/// A random origin lives for one sharing run, across every reconnect. A restart
/// can join with a fresh counter even if a survivor remembers the previous one.
#[derive(Debug)]
pub struct CapsLock {
    origin: u128,
    epoch: u128,
    initial_state: bool,
    counters: BTreeMap<u128, u64>,
    /// Which origin and epoch each live connection last announced.
    links: HashMap<MachineId, (u128, Epoch)>,
}

impl CapsLock {
    pub fn new(origin: u128, initial_state: bool) -> Self {
        Self {
            origin,
            epoch: origin,
            initial_state,
            counters: BTreeMap::from([(origin, 0)]),
            links: HashMap::new(),
        }
    }

    pub fn is_on(&self) -> bool {
        self.counters
            .values()
            .fold(self.initial_state, |on, n| on ^ (n & 1 != 0))
    }

    pub fn press(&mut self) {
        *self.counters.get_mut(&self.origin).unwrap() += 1;
    }

    pub fn snapshot(&self) -> Control {
        let mut counters = Vec::with_capacity(self.counters.len());
        counters.push((self.origin, self.counters[&self.origin]));
        counters.extend(
            self.counters
                .iter()
                .filter(|&(&id, _)| id != self.origin)
                .map(|(&id, &n)| (id, n)),
        );
        Control::CapsSnapshot {
            epoch: self.epoch,
            initial_state: self.initial_state,
            counters,
        }
    }

    /// Until the peer knows this epoch send a self-contained update. Even a
    /// press during the initial exchange must be usable before the next key.
    pub fn progress(&self, to: MachineId) -> Control {
        if self
            .links
            .get(&to)
            .is_some_and(|&(_, epoch)| epoch.id == self.epoch)
        {
            Control::CapsProgress {
                epoch: self.epoch,
                presses: self.counters[&self.origin],
            }
        } else {
            self.snapshot()
        }
    }

    pub fn disconnected(&mut self, peer: MachineId) {
        self.links.remove(&peer);
    }

    /// Returns whether we learned anything to relay. Updating by maximum makes
    /// duplicate snapshots, indirect routes and late progress harmless.
    pub fn receive(&mut self, from: MachineId, msg: &Control) -> Result<bool, &'static str> {
        match msg {
            Control::CapsProgress { epoch, presses } => {
                let Some(&(sender, announced)) = self.links.get(&from) else {
                    return Ok(false);
                };
                if *epoch != self.epoch || *epoch != announced.id {
                    return Ok(false);
                }
                let count = self.counters.get_mut(&sender).unwrap();
                let changed = *presses > *count;
                *count = (*count).max(*presses);
                Ok(changed)
            }
            Control::CapsSnapshot {
                epoch,
                initial_state,
                counters,
            } => self.merge(from, *epoch, *initial_state, counters),
            _ => Err("expected a Caps Lock message"),
        }
    }

    fn merge(
        &mut self,
        from: MachineId,
        epoch: u128,
        initial_state: bool,
        counters: &[(u128, u64)],
    ) -> Result<bool, &'static str> {
        // The frame decoder already checks unique origins and epoch membership.
        let Some(&(sender, _)) = counters.first() else {
            return Err("empty Caps Lock snapshot");
        };
        let incoming = Epoch {
            solo: counters.len() == 1,
            id: epoch,
        };
        if sender == self.origin {
            return Err("peer reused our Caps Lock origin");
        }
        if let Some(&(id, previous)) = self.links.get(&from) {
            if sender != id {
                return Err("Caps Lock origin changed on a live connection");
            }
            if incoming > previous {
                return Ok(false);
            }
        }
        if self.epoch == epoch && self.initial_state != initial_state {
            return Err("conflicting Caps Lock baseline");
        }
        if counters
            .iter()
            .any(|&(id, n)| id == self.origin && n > self.counters[&id])
        {
            return Err("peer advanced our Caps Lock counter");
        }
        let new = counters
            .iter()
            .filter(|(id, _)| !self.counters.contains_key(id))
            .count();
        if self.counters.len() + new > MAX_CAPS_ORIGINS {
            return Err("too many Caps Lock origins");
        }

        // Each origin only ever counts its own presses, independent of baseline.
        let current = Epoch {
            solo: self.counters.len() == 1,
            id: self.epoch,
        };
        let adopt = incoming < current;
        if adopt {
            self.epoch = epoch;
            self.initial_state = initial_state;
        }
        self.links.insert(from, (sender, incoming));
        let mut changed = adopt || new != 0;
        for &(id, n) in counters {
            let count = self.counters.entry(id).or_default();
            if n > *count {
                *count = n;
                changed = true;
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC: MachineId = MachineId(1);
    const MAC: MachineId = MachineId(2);

    fn exchange(pc: &mut CapsLock, mac: &mut CapsLock) {
        let (a, b) = (pc.snapshot(), mac.snapshot());
        pc.receive(MAC, &b).unwrap();
        mac.receive(PC, &a).unwrap();
        pc.receive(MAC, &mac.snapshot()).unwrap();
        mac.receive(PC, &pc.snapshot()).unwrap();
        assert_eq!(pc.epoch, mac.epoch);
        assert_eq!(pc.counters, mac.counters);
        assert_eq!(pc.is_on(), mac.is_on());
    }

    fn pair() -> (CapsLock, CapsLock) {
        let mut pc = CapsLock::new(10, false);
        let mut mac = CapsLock::new(20, true);
        exchange(&mut pc, &mut mac);
        assert!(!pc.is_on());
        (pc, mac)
    }

    #[test]
    fn crossing_presses_cancel_and_a_fast_reversal_counts_immediately() {
        let (mut pc, mut mac) = pair();
        pc.press();
        mac.press();
        let (a, b) = (pc.progress(MAC), mac.progress(PC));
        assert_eq!(
            a,
            Control::CapsProgress {
                epoch: 10,
                presses: 1
            }
        );
        assert!(mac.receive(PC, &a).unwrap());
        assert!(pc.receive(MAC, &b).unwrap());
        assert!(!pc.is_on() && !mac.is_on());
        mac.press();
        assert!(pc.receive(MAC, &mac.progress(PC)).unwrap());
        assert!(pc.is_on() && mac.is_on());
        assert!(!pc.receive(MAC, &b).unwrap());
        assert!(!pc.receive(MAC, &mac.progress(PC)).unwrap());
        assert!(pc.is_on());
    }

    #[test]
    fn joining_press_arrives_before_agreement_and_stale_progress_is_ignored() {
        let mut pc = CapsLock::new(10, false);
        let mut mac = CapsLock::new(20, false);
        pc.receive(MAC, &mac.snapshot()).unwrap();
        mac.press();
        assert!(pc.receive(MAC, &mac.progress(PC)).unwrap());
        assert!(pc.is_on());
        exchange(&mut pc, &mut mac);
        assert!(
            !pc.receive(
                MAC,
                &Control::CapsProgress {
                    epoch: 20,
                    presses: 2
                }
            )
            .unwrap()
        );
        assert!(pc.is_on());
    }

    #[test]
    fn replaying_a_discarded_snapshot_cannot_rebind_a_live_sender() {
        let mut pc = CapsLock::new(10, false);
        let mut mac = CapsLock::new(20, false);
        let old = mac.snapshot();
        exchange(&mut pc, &mut mac);
        assert!(!pc.receive(MAC, &old).unwrap());
        mac.press();
        assert!(pc.receive(MAC, &mac.progress(PC)).unwrap());
        assert!(pc.is_on());
    }

    #[test]
    fn disconnected_presses_merge_and_a_restart_inherits_the_existing_epoch() {
        let (mut pc, mut mac) = pair();
        pc.disconnected(MAC);
        mac.disconnected(PC);
        pc.press();
        mac.press();
        mac.press();
        exchange(&mut pc, &mut mac);
        assert!(mac.is_on());
        let stale = pc.progress(MAC);
        mac.disconnected(PC);
        assert!(!mac.receive(PC, &stale).unwrap());
        let mut restarted = CapsLock::new(1, false);
        exchange(&mut restarted, &mut mac);
        assert_eq!(restarted.epoch, 10);
        assert!(restarted.is_on());
        restarted.press();
        assert!(mac.receive(PC, &restarted.progress(MAC)).unwrap());
        assert!(!mac.is_on());
    }

    #[test]
    fn three_machines_merge_indirect_and_direct_copies_once() {
        let (mut pc, mut mac) = pair();
        let mut third = CapsLock::new(5, true);
        let other = MachineId(3);
        third.receive(MAC, &mac.snapshot()).unwrap();
        mac.receive(other, &third.snapshot()).unwrap();
        pc.receive(MAC, &mac.snapshot()).unwrap();
        third.press();
        assert!(mac.receive(other, &third.progress(MAC)).unwrap());
        assert!(pc.receive(MAC, &mac.snapshot()).unwrap());
        assert!(!pc.receive(other, &third.snapshot()).unwrap());
        assert!(pc.is_on() && mac.is_on() && third.is_on());
        assert!(!mac.receive(PC, &pc.snapshot()).unwrap());
    }

    #[test]
    fn rejecting_a_conflicting_snapshot_leaves_the_link_and_counters_intact() {
        let (mut pc, mut mac) = pair();
        let before = pc.snapshot();
        for counters in [vec![(30, 1), (10, 0)], vec![(20, 1), (10, u64::MAX)]] {
            assert!(
                pc.receive(
                    MAC,
                    &Control::CapsSnapshot {
                        epoch: 10,
                        initial_state: false,
                        counters
                    }
                )
                .is_err()
            );
        }
        assert_eq!(pc.snapshot(), before);
        mac.press();
        assert!(pc.receive(MAC, &mac.progress(PC)).unwrap());
    }
}
