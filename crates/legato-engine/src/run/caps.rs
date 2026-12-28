//! Verifying shared Caps Lock on the injection thread.

use std::time::{Duration, Instant};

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
