//! Core Audio process taps and device-specific, output-only playback.
//! Open, poll and drop streams on a control thread, outside either callback.

mod callback;
mod capture;
mod hal;
mod playback;

use crate::{AudioBackend, CaptureMode, Frame, Output};
use anyhow::{Result, anyhow};
pub use capture::Capture;
pub use playback::Playback;

pub struct Backend;

impl AudioBackend for Backend {
    type Capture = Capture;
    type Playback = Playback;

    fn outputs() -> Result<Vec<Output>> {
        Ok(hal::outputs()?
            .into_iter()
            .map(|(_, output)| output)
            .collect())
    }

    fn capture(
        mode: CaptureMode,
        receive: impl FnMut(&[Frame], u32) + Send + 'static,
    ) -> Result<Capture> {
        objc2::rc::autoreleasepool(|_| Capture::start(mode, Box::new(receive)))
            .map_err(|error| anyhow!(
                "Cannot capture system audio: {error:#}. Check Screen & System Audio Recording access for this app in Privacy & Security."
            ))
    }

    fn play(
        output_id: &str,
        render: impl FnMut(&mut [Frame], u32) + Send + 'static,
    ) -> Result<Playback> {
        Playback::start(output_id, Box::new(render))
    }
}
