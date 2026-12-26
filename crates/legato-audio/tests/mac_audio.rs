//! Explicit hardware checks. See docs/macos-audio.md before running any of these.
#![cfg(target_os = "macos")]

use anyhow::{Context, Result, bail, ensure};
use legato_audio::{AudioBackend, AudioStream, CaptureMode, mac::Backend};
use std::env;
use std::f32::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::Duration;

#[test]
#[ignore = "enumerates real output device names and UIDs"]
fn list_outputs() -> Result<()> {
    let outputs = Backend::outputs()?;
    ensure!(!outputs.is_empty(), "No available audio outputs");
    let mut uids = std::collections::HashSet::new();
    for output in &outputs {
        ensure!(
            !output.id.is_empty() && !output.name.is_empty(),
            "Missing output metadata"
        );
        ensure!(uids.insert(&output.id), "Duplicate output UID");
    }
    for output in outputs {
        println!("{output:?}");
    }
    Ok(())
}

#[derive(Default)]
struct Meter {
    frames: AtomicU64,
    signal: AtomicBool,
}

fn monitor(stream: &impl AudioStream, seconds: u32) -> Result<()> {
    for _ in 0..seconds * 10 {
        thread::sleep(Duration::from_millis(100));
        stream.check()?;
    }
    Ok(())
}

fn tap(mode: CaptureMode) -> Result<(impl AudioStream, Arc<Meter>)> {
    let meter = Arc::<Meter>::default();
    let sink = meter.clone();
    let stream = Backend::capture(mode, move |frames, _| {
        sink.frames.fetch_add(frames.len() as u64, Relaxed);
        if frames.iter().flatten().any(|x| x.abs() > 0.0001) {
            sink.signal.store(true, Relaxed);
        }
    })?;
    Ok((stream, meter))
}

#[test]
#[ignore = "may prompt for system audio access and temporarily mute other apps"]
fn capture() -> Result<()> {
    let mode = match env::var("LEGATO_AUDIO_CAPTURE").as_deref() {
        Ok("mirror") => CaptureMode::Mirror,
        Ok("redirect") => CaptureMode::Redirect,
        _ => bail!("Set LEGATO_AUDIO_CAPTURE to mirror or redirect and play audio in another app"),
    };
    let (stream, meter) = tap(mode)?;
    monitor(&stream, 5)?;
    drop(stream);
    ensure!(
        Arc::strong_count(&meter) == 1,
        "Capture callback still held"
    );
    ensure!(meter.frames.load(Relaxed) > 0, "No captured frames");
    ensure!(
        meter.signal.load(Relaxed),
        "Only silence. Check system audio permission and the other app's playback"
    );
    Ok(())
}

fn tone() -> Result<()> {
    let uid = env::var("LEGATO_AUDIO_OUTPUT_UID")
        .context("Set LEGATO_AUDIO_OUTPUT_UID from list_outputs")?;
    let frames = Arc::new(AtomicU64::new(0));
    let rendered = frames.clone();
    let mut phase = 0.0;
    let stream = Backend::play(&uid, move |buffer, rate| {
        let start = rendered.fetch_add(buffer.len() as u64, Relaxed);
        let step = TAU * 440.0 / rate as f32;
        for (i, frame) in buffer.iter_mut().enumerate() {
            let seconds = (start + i as u64) as f32 / rate as f32;
            let fade = (seconds.min(2.0 - seconds) * 50.0).clamp(0.0, 1.0);
            *frame = [0.02 * fade * f32::sin(phase); 2];
            phase = (phase + step) % TAU;
        }
    })?;
    monitor(&stream, 3)?;
    drop(stream);
    ensure!(
        Arc::strong_count(&frames) == 1,
        "Playback callback still held"
    );
    ensure!(frames.load(Relaxed) > 0, "No render callbacks");
    Ok(())
}

#[test]
#[ignore = "plays a quiet two-second tone on the specified real output"]
fn playback() -> Result<()> {
    tone()
}

#[test]
#[ignore = "captures system audio and plays a tone in the same process, requires other apps silent"]
fn self_exclusion() -> Result<()> {
    ensure!(
        env::var("LEGATO_AUDIO_CAPTURE").as_deref() == Ok("exclusion"),
        "Set LEGATO_AUDIO_CAPTURE=exclusion only after checking capture with another app"
    );
    let (stream, meter) = tap(CaptureMode::Mirror)?;
    tone()?;
    stream.check()?;
    drop(stream);
    ensure!(meter.frames.load(Relaxed) > 0, "No captured frames");
    ensure!(
        !meter.signal.load(Relaxed),
        "Captured the test tone or sound from another app"
    );
    Ok(())
}
