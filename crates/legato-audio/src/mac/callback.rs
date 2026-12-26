//! Shared by the HAL input and output callbacks. The native refcon borrows
//! the Arc's stable allocation until the control thread unregisters it.

use anyhow::{Result, bail, ensure};
use crossbeam_utils::atomic::AtomicCell;
use std::any::Any;
use std::cell::Cell;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
enum Failure {
    Panic,
    InvalidBuffer,
    Stopped,
}

// Moving the thin pointer gives the audio thread exclusive access to FnMut,
// even if a driver unexpectedly calls us again before the last call returns.
struct Handler<F> {
    callback: F,
    // Even a custom panic payload's destructor runs on the control thread.
    panic: Option<Box<dyn Any + Send>>,
}

type Slot<F> = AtomicCell<Option<Box<Handler<F>>>>;

pub(super) struct State<F> {
    pub rate: u32,
    handler: Slot<F>,
    failure: AtomicCell<Option<Failure>>,
    ticks: AtomicU64,
}

impl<F> State<F> {
    pub fn invoke(&self, run: impl FnOnce(&mut F) -> bool) -> bool {
        if self.failure.load().is_some() {
            return false;
        }
        let Some(mut handler) = self.handler.take() else {
            return false;
        };
        let result = catch_unwind(AssertUnwindSafe(|| run(&mut handler.callback)));
        match result {
            Ok(true) => {
                self.ticks.fetch_add(1, Ordering::Relaxed);
            }
            Ok(false) => self.failure.store(Some(Failure::InvalidBuffer)),
            Err(payload) => {
                self.failure.store(Some(Failure::Panic));
                handler.panic = Some(payload);
            }
        }
        self.handler.store(Some(handler));
        self.failure.load().is_none()
    }
}

pub(super) struct Callback<F> {
    state: Arc<State<F>>,
    progress: Cell<(u64, Instant)>,
}

impl<F> Callback<F> {
    pub fn new(rate: u32, handler: F) -> Self {
        const { assert!(Slot::<F>::is_lock_free() && AtomicCell::<Option<Failure>>::is_lock_free()) };
        Self {
            state: Arc::new(State {
                rate,
                handler: Slot::new(Some(Box::new(Handler {
                    callback: handler,
                    panic: None,
                }))),
                failure: AtomicCell::new(None),
                ticks: AtomicU64::new(0),
            }),
            progress: Cell::new((0, Instant::now())),
        }
    }

    pub fn context(&self) -> *mut c_void {
        Arc::as_ptr(&self.state).cast_mut().cast()
    }

    pub fn started(&self) {
        // The first permission prompt can keep start() blocked for a while.
        self.progress.set((0, Instant::now()));
    }

    pub fn check(&self, device: impl FnOnce(u32) -> Result<()>) -> Result<()> {
        match self.state.failure.load() {
            None => {}
            Some(Failure::InvalidBuffer) => bail!("Unexpected Core Audio buffer layout"),
            Some(Failure::Panic) => bail!("Audio callback panicked"),
            Some(Failure::Stopped) => bail!("Audio stream stopped"),
        }
        self.check_progress(Instant::now())
            .and_then(|()| device(self.state.rate))
            .inspect_err(|_| self.state.failure.store(Some(Failure::Stopped)))
    }

    // Polling, clock reads and diagnostics all stay off the real-time thread.
    fn check_progress(&self, now: Instant) -> Result<()> {
        let (last, when) = self.progress.get();
        let ticks = self.state.ticks.load(Ordering::Relaxed);
        if ticks != last {
            self.progress.set((ticks, now));
        } else {
            ensure!(
                now.duration_since(when) < Duration::from_secs(3),
                "No audio callbacks for three seconds"
            );
        }
        Ok(())
    }

    pub fn unregistered(&self, result: Result<()>) {
        if let Err(error) = result {
            // If HAL failed to unregister the refcon, it may still dereference
            // it. Leave an inert allocation alive, but release the user's FnMut.
            self.state.failure.store(Some(Failure::Stopped));
            let _ = Arc::into_raw(self.state.clone());
            while self.state.handler.take().is_none() {
                std::thread::yield_now();
            }
            tracing::warn!(%error, "could not unregister Core Audio callback");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_counts_silent_callbacks_and_detects_stalls() {
        let callback = Callback::new(48_000, ());
        let (_, start) = callback.progress.get();
        assert!(
            callback
                .check_progress(start + Duration::from_secs(3))
                .is_err()
        );
        assert!(callback.state.invoke(|_| true));
        assert!(
            callback
                .check_progress(start + Duration::from_secs(4))
                .is_ok()
        );
        assert!(
            callback
                .check_progress(start + Duration::from_secs(6))
                .is_ok()
        );
        assert!(
            callback
                .check_progress(start + Duration::from_secs(7))
                .is_err()
        );
    }

    #[test]
    fn terminal_errors_prevent_more_user_callbacks() {
        let callback = Callback::new(44_100, ());
        assert!(callback.check(|_| bail!("disconnected")).is_err());
        assert!(callback.check(|_| Ok(())).is_err());
        assert!(!callback.state.invoke(|_| true));
        let callback = Callback::new(44_100, ());
        assert!(!callback.state.invoke(|_| false));
        assert!(callback.check(|_| Ok(())).is_err());
        assert!(!callback.state.invoke(|_| true));
    }

    #[test]
    fn concurrent_entry_never_waits_or_reborrows_the_handler() {
        let callback = Callback::new(48_000, ());
        assert!(callback.state.invoke(|_| !callback.state.invoke(|_| true)));
        assert!(callback.state.invoke(|_| true));
    }

    #[test]
    fn failed_unregister_releases_handler_and_leaves_an_inert_refcon() {
        let resource = Arc::new(());
        let callback = Callback::new(48_000, resource.clone());
        let pointer = callback.context().cast::<State<Arc<()>>>();
        callback.unregistered(Err(anyhow::anyhow!("device lost")));
        drop(callback);
        assert_eq!(Arc::strong_count(&resource), 1);
        // SAFETY: this test owns the single deliberately leaked strong ref.
        let state = unsafe { Arc::from_raw(pointer) };
        assert!(!state.invoke(|_| true));
    }
}
