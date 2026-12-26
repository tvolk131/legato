//! Keep each client, its services and the matching COM teardown on one MTA
//! thread. Only the stop event and terminal status cross thread boundaries.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::IAudioClient;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows_core::w;

use crate::AudioStream;

pub(super) fn with_com<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balance one successful initialization on this thread.
            unsafe { CoUninitialize() };
        }
    }
    // SAFETY: called on a fresh worker thread, before using COM.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .context("initializing COM for Windows audio")?;
    let _apartment = Apartment;
    work()
}

fn event(manual_reset: bool) -> Result<OwnedHandle> {
    // SAFETY: transfer sole ownership of the new, unnamed event to Rust.
    unsafe {
        Ok(OwnedHandle::from_raw_handle(
            CreateEventW(None, manual_reset, false, None)?.0,
        ))
    }
}

/// A Windows audio stream. Drop signals the worker even when audio is idle.
pub struct Stream {
    stop: Arc<OwnedHandle>,
    worker: Option<JoinHandle<()>>,
    failure: Arc<OnceLock<String>>,
}

impl Stream {
    pub(super) fn spawn(
        name: &'static str,
        work: impl FnOnce(&Worker) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(event(true)?);
        let failure = Arc::new(OnceLock::new());
        let (started, wait) = mpsc::sync_channel(1);
        let signal = stop.clone();
        let error = failure.clone();
        let worker = thread::Builder::new().name(name.into()).spawn(move || {
            let result = with_com(|| {
                work(&Worker {
                    stop: HANDLE(signal.as_raw_handle()),
                    samples: event(false)?,
                    started: &started,
                })
            });
            if let Err(e) = result {
                let _ = error.set(format!("{name}: {e:#}"));
            }
            // Publish startup errors before disconnecting the waiter.
            drop(started);
        })?;
        let stream = Self {
            stop,
            worker: Some(worker),
            failure,
        };
        if wait.recv().is_err() {
            stream.check()?;
            bail!("{name} worker exited during startup");
        }
        Ok(stream)
    }
}

impl AudioStream for Stream {
    fn check(&self) -> Result<()> {
        if let Some(message) = self.failure.get() {
            bail!("{message}");
        }
        ensure!(
            !self.worker.as_ref().is_some_and(JoinHandle::is_finished),
            "Windows audio worker exited unexpectedly"
        );
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: both threads retain the event while it can be used.
        let _ = unsafe { SetEvent(HANDLE(self.stop.as_raw_handle())) };
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

pub(super) struct Worker<'a> {
    stop: HANDLE,
    // Outlives the audio client, including on initialization failure.
    samples: OwnedHandle,
    started: &'a mpsc::SyncSender<()>,
}

impl Worker<'_> {
    pub(super) fn samples(&self) -> HANDLE {
        HANDLE(self.samples.as_raw_handle())
    }

    /// Return true from the pump to drain another capture packet without
    /// sleeping. Check the stop event first even under continuous load.
    pub(super) fn run(
        &self,
        client: &IAudioClient,
        mut pump: impl FnMut() -> Result<bool>,
    ) -> Result<()> {
        struct Running<'a>(&'a IAudioClient, Option<HANDLE>);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                // SAFETY: this thread started the stream and registered with MMCSS.
                unsafe {
                    let _ = self.0.Stop();
                    if let Some(task) = self.1 {
                        let _ = AvRevertMmThreadCharacteristics(task);
                    }
                }
            }
        }

        // SAFETY: initialization, services, event and buffers are ready.
        // MMCSS scheduling is an optimization and can be disabled by policy.
        unsafe { client.Start() }.context("starting WASAPI")?;
        let priority = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut 0) }.ok();
        let _running = Running(client, priority);
        self.started.send(())?;

        let events = [self.stop, self.samples()];
        let mut drain = false;
        loop {
            // Probe WASAPI on timeout too. A disconnected device can stop
            // signalling events entirely, while silent loopback is valid.
            let timeout = if drain { 0 } else { 1000 };
            // SAFETY: neither handle can close before the worker returns.
            match unsafe { WaitForMultipleObjects(&events, false, timeout) } {
                WAIT_OBJECT_0 => return Ok(()),
                WAIT_FAILED => {
                    return Err(std::io::Error::last_os_error()).context("waiting for WASAPI");
                }
                WAIT_TIMEOUT => {}
                event if event.0 == WAIT_OBJECT_0.0 + 1 => {}
                other => bail!("unexpected WASAPI wait result {other:?}"),
            }
            drain = pump()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::WaitForSingleObject;

    #[test]
    fn startup_and_terminal_failures_are_observable_without_audio_callbacks() {
        let failed = Stream::spawn("startup", |_| bail!("activation failed"));
        assert!(
            failed
                .err()
                .unwrap()
                .to_string()
                .contains("activation failed")
        );

        let mut stream = Stream::spawn("live", |worker| {
            worker.started.send(())?;
            bail!("endpoint invalidated");
        })
        .unwrap();
        stream.worker.take().unwrap().join().unwrap();
        for _ in 0..2 {
            assert!(
                stream
                    .check()
                    .unwrap_err()
                    .to_string()
                    .contains("endpoint invalidated")
            );
        }
    }

    #[test]
    fn drop_wakes_an_idle_worker_and_releases_its_callback() {
        let owner = Arc::new(());
        let callback = owner.clone();
        let (signal, status) = mpsc::channel();
        let stream = Stream::spawn("idle", move |worker| {
            worker.started.send(())?;
            // SAFETY: the worker holds the event for the full wait.
            let result = unsafe { WaitForSingleObject(worker.stop, 5_000) };
            signal.send(result)?;
            drop(callback);
            Ok(())
        })
        .unwrap();
        stream.check().unwrap();
        drop(stream);
        assert_eq!(status.try_recv().unwrap(), WAIT_OBJECT_0);
        assert_eq!(Arc::strong_count(&owner), 1);
    }
}
