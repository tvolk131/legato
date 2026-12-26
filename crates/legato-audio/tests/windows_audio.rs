//! Opt-in Windows 11 hardware checks. See docs/windows-audio.md.
#![cfg(windows)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use legato_audio::win::{Backend, Stream};
use legato_audio::{AudioBackend, AudioStream, CaptureMode};

#[test]
#[ignore = "lists real Windows audio output names and IDs"]
fn enumerate_render_outputs() -> Result<()> {
    let outputs = Backend::outputs()?;
    let mut ids = std::collections::HashSet::new();
    for output in &outputs {
        ensure!(!output.name.is_empty() && !output.id.is_empty());
        ensure!(ids.insert(&output.id), "duplicate endpoint ID");
        let mark = if output.is_default { "*" } else { " " };
        println!("{mark} {}  {}", output.name, output.id);
    }
    ensure!(outputs.iter().filter(|o| o.is_default).count() <= 1);
    Ok(())
}

// Keep a single bit of signal information. No samples leave the callback.
fn monitor() -> Result<(Stream, Arc<AtomicBool>)> {
    let heard = Arc::new(AtomicBool::new(false));
    let signal = heard.clone();
    let capture = Backend::capture(CaptureMode::Mirror, move |packet, rate| {
        assert_eq!(rate, 48_000);
        if packet.as_flattened().iter().any(|s| s.abs() > 0.0001) {
            signal.store(true, Ordering::Relaxed);
        }
    })?;
    Ok((capture, heard))
}

#[test]
#[ignore = "captures system playback for three seconds, requires sound from a separate app"]
fn mirror_another_process() -> Result<()> {
    let (capture, heard) = monitor()?;
    thread::sleep(Duration::from_secs(3));
    capture.check()?;
    drop(capture);
    ensure!(
        heard.load(Ordering::Relaxed),
        "no sound detected from another process"
    );
    ensure!(
        Arc::strong_count(&heard) == 1,
        "capture callback still held"
    );
    Ok(())
}

#[test]
#[ignore = "requires a disconnected Windows output selected by LEGATO_TEST_OUTPUT_ID"]
fn reject_disconnected_output() -> Result<()> {
    let id = std::env::var("LEGATO_TEST_OUTPUT_ID")?;
    ensure!(
        !id.is_empty() && Backend::outputs()?.iter().all(|o| o.id != id),
        "unplug the selected output first"
    );
    let error = Backend::play(&id, |_, _| {})
        .err()
        .context("opened a substitute output")?;
    ensure!(
        error.to_string().contains("is not active"),
        "unexpected failure {error:#}"
    );
    Ok(())
}

#[test]
#[ignore = "captures system playback and plays a quiet tone on LEGATO_TEST_OUTPUT_ID"]
fn play_selected_output_and_check_exclusion() -> Result<()> {
    let id = std::env::var("LEGATO_TEST_OUTPUT_ID")
        .context("choose an output from enumerate_render_outputs")?;
    println!("Playing a one-second tone on {id}");

    let (capture, heard) = monitor()?;
    let rendered = Arc::new(AtomicUsize::new(0));
    let count = rendered.clone();
    let mut position = 0;
    let playback = Backend::play(&id, move |frames, rate| {
        assert_eq!(rate, 48_000);
        assert!(frames.iter().all(|frame| *frame == [0.0; 2]));
        for frame in frames {
            if position >= rate {
                break;
            }
            let fade = position.min(rate - position).min(480) as f32 / 480.0;
            let t = position as f32 / rate as f32;
            *frame = [0.025 * fade * (std::f32::consts::TAU * 440.0 * t).sin(); 2];
            position += 1;
        }
        count.store(position as usize, Ordering::Relaxed);
    })?;
    thread::sleep(Duration::from_millis(1500));
    playback.check()?;
    drop(playback);
    capture.check()?;
    drop(capture);
    ensure!(
        Arc::strong_count(&rendered) == 1,
        "playback callback still held"
    );
    ensure!(
        rendered.load(Ordering::Relaxed) == 48_000,
        "incomplete tone"
    );
    ensure!(
        !heard.load(Ordering::Relaxed),
        "loopback detected sound. Silence all other apps before retrying"
    );
    Ok(())
}
