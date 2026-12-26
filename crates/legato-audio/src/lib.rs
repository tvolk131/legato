//! Native audio I/O. Opening a stream is explicit and independent of display
//! sharing. The caller owns permission prompts and routing policy. Run
//! [stream] encoding, resampling and mixing on a separate worker.
//!
//! Callbacks run on an audio thread. They must return promptly, without waiting
//! for the network or touching the UI. The sample rate is in Hz and the frames
//! contain normalized left and right samples, one pair per instant.

#[cfg(target_os = "macos")]
pub mod mac;
pub mod stream;
#[cfg(windows)]
pub mod win;

// Exercise WASAPI packet conversion on other hosts without Windows bindings.
#[cfg(all(test, not(windows)))]
#[path = "win/pcm.rs"]
mod windows_pcm;

use anyhow::Result;

pub type Frame = [f32; 2];

// A bad sample from a device or mixer must not propagate to other streams.
fn normalize(frames: &mut [Frame]) {
    for value in frames.as_flattened_mut() {
        *value = if value.is_finite() {
            value.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }
}

/// A local playback endpoint. Only the machine that enumerated it interprets
/// the ID. A disappeared endpoint must not silently fall back to a speaker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// Leave the source computer's playback alone.
    Mirror,
    /// Silence the captured playback locally for the life of the stream.
    /// Fail before starting if the backend cannot guarantee this behavior.
    Redirect,
}

/// Dropping the handle stops I/O and releases the callback. A terminal error
/// must be observable even when the device stops producing callbacks.
pub trait AudioStream {
    fn check(&self) -> Result<()>;
}

pub trait AudioBackend {
    type Capture: AudioStream;
    type Playback: AudioStream;

    /// Listing outputs must never start capture or ask for recording access.
    fn outputs() -> Result<Vec<Output>>;

    /// Capture system playback excluding Legato itself. Never open a microphone.
    fn capture(
        mode: CaptureMode,
        receive: impl FnMut(&[Frame], u32) + Send + 'static,
    ) -> Result<Self::Capture>;

    /// Play only on the requested endpoint without changing the system default.
    /// Each callback starts with silence so an underrun cannot repeat old samples.
    fn play(
        output_id: &str,
        render: impl FnMut(&mut [Frame], u32) + Send + 'static,
    ) -> Result<Self::Playback>;
}
