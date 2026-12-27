//! Worker-side stereo audio. A packet holds 10 ms of Opus, with the wrapping
//! sequence number supplied separately by the transport. Use one [Encoder]
//! per capture stream and one [Playout] per incoming source.

use anyhow::{Result, ensure};
use kodecs_opus::{Application, Decoder, Mapping, packet};
use rubato::{
    Adjustable, Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction, audioadapter_buffers::direct::InterleavedSlice,
};

use crate::{Frame, normalize};

mod jitter;
use jitter::Jitter;

#[cfg(test)]
mod tests;

/// Maximum Opus payload, excluding any transport header.
pub const MAX_PACKET_BYTES: usize = 1000;
const RATE: u32 = 48_000;
const FRAMES: usize = 480;

fn resampler(input: u32, output: u32, fixed: FixedAsync) -> Result<Async<f32>> {
    // Bound both scratch storage and CPU even for a bogus device format.
    for rate in [input, output] {
        ensure!(
            (8_000..=384_000).contains(&rate),
            "Unsupported sample rate {rate}"
        );
    }
    let params = SincInterpolationParameters::new(128, WindowFunction::BlackmanHarris2)
        .interpolation(SincInterpolationType::Linear);
    Ok(Async::new_sinc(
        f64::from(output) / f64::from(input),
        1.01,
        &params,
        FRAMES,
        2,
        fixed,
    )?)
}

fn convert(filter: &mut Async<f32>, input: &[Frame], output: &mut [Frame]) -> Result<usize> {
    let input = InterleavedSlice::new(input.as_flattened(), 2, input.len())?;
    let len = output.len();
    let mut output = InterleavedSlice::new_mut(output.as_flattened_mut(), 2, len)?;
    let (_, written) = filter.process_into_buffer(&input, &mut output, None)?;
    Ok(written)
}

/// Packetizes arbitrary capture blocks. The rate is fixed by the first push.
pub struct Encoder {
    opus: kodecs_opus::Encoder,
    rate: Option<u32>,
    filter: Option<Async<f32>>,
    input: Vec<Frame>,
    // Hundredths of an input frame elapsed in the current packet.
    phase: u32,
}

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut opus = kodecs_opus::Encoder::new(RATE, 2, Application::Audio)?;
        opus.set_bitrate(128_000)?;
        Ok(Self {
            opus,
            rate: None,
            filter: None,
            input: Vec::new(),
            phase: 0,
        })
    }

    /// Emit each complete packet synchronously. Copy its bytes before returning
    /// from the callback if the transport needs them later.
    pub fn push(
        &mut self,
        mut frames: &[Frame],
        rate: u32,
        mut emit: impl FnMut(&[u8]),
    ) -> Result<()> {
        if let Some(previous) = self.rate {
            ensure!(
                rate == previous,
                "Capture rate changed from {previous} to {rate}"
            );
        } else {
            if rate == RATE {
                self.input.reserve(FRAMES);
            } else {
                let filter = resampler(rate, RATE, FixedAsync::Output)?;
                self.input.reserve(filter.input_frames_max());
                // One frame for the filter's initial lookahead and one for
                // floating-point rounding at an exact packet boundary.
                self.input.resize(2, [0.0; 2]);
                self.filter = Some(filter);
            }
            self.rate = Some(rate);
        }

        while !frames.is_empty() {
            // Use the device clock for packet deadlines, independent of the
            // resampler's fractional input cursor and capture chunk size.
            let count = frames.len().min((rate - self.phase).div_ceil(100) as usize);
            self.input.extend_from_slice(&frames[..count]);
            frames = &frames[count..];
            self.phase += count as u32 * 100;
            if self.phase < rate {
                break;
            }
            self.phase -= rate;

            normalize(&mut self.input);
            let mut converted = [[0.0; 2]; FRAMES];
            let (pcm, consumed) = if let Some(filter) = &mut self.filter {
                let consumed = filter.input_frames_next();
                convert(filter, &self.input, &mut converted)?;
                (converted.as_slice(), consumed)
            } else {
                (self.input.as_slice(), FRAMES)
            };
            let mut packet = [0; MAX_PACKET_BYTES];
            let encoded = self.opus.encode_float(pcm.as_flattened(), &mut packet);
            self.input.drain(..consumed);
            emit(&packet[..encoded?]);
        }
        Ok(())
    }
}

/// Cumulative counters and current jitter buffer state for one source.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlayoutStats {
    pub decoded: u64,
    pub concealed: u64,
    pub invalid: u64,
    pub late: u64,
    pub duplicates: u64,
    pub resyncs: u64,
    /// Queue span including any gaps, in 10 ms packets.
    pub buffered_packets: usize,
    pub target_packets: usize,
    /// Positive means consuming input faster.
    pub correction_ppm: i32,
}

/// Resample exactly one decoded packet at a time. Keep the unconsumed part
/// between device requests and apply gain only when mixing into the caller.
struct Render {
    rate: u32,
    filter: Async<f32>,
    block: Vec<Frame>,
    pending: std::ops::Range<usize>,
}

impl Render {
    fn new(rate: u32) -> Result<Self> {
        let filter = resampler(RATE, rate, FixedAsync::Input)?;
        let block = vec![[0.0; 2]; filter.output_frames_max()];
        Ok(Self {
            rate,
            filter,
            block,
            pending: 0..0,
        })
    }

    fn decode(&mut self, decoder: &mut Decoder, jitter: &mut Jitter) -> Result<()> {
        let mut pcm = [[0.0; 2]; FRAMES];
        let packet = jitter.pop();
        let decoded = packet.as_deref().is_some_and(|bytes| {
            matches!(
                decoder.decode_float(bytes, pcm.as_flattened_mut()),
                Ok(FRAMES)
            ) && pcm.as_flattened().iter().all(|sample| sample.is_finite())
        });
        if decoded {
            jitter.stats.decoded += 1;
        } else {
            if packet.is_some() {
                // A corrupt frame must not contaminate the resampler or mix.
                jitter.stats.invalid += 1;
                decoder.reset()?;
            }
            // An empty packet is Opus's loss concealment request.
            decoder.decode_float(&[], pcm.as_flattened_mut())?;
            jitter.stats.concealed += 1;
        }
        let speed = 1.0 + f64::from(jitter.stats.correction_ppm) / 1e6;
        self.filter.set_resample_ratio_relative(1.0 / speed, true)?;
        let len = convert(&mut self.filter, &pcm, &mut self.block)?;
        if !jitter.running() {
            // Fade out the last concealment packet before an idle period.
            for (i, frame) in self.block[..len].iter_mut().enumerate() {
                let scale = (len - 1 - i) as f32 / len as f32;
                *frame = frame.map(|sample| sample * scale);
            }
        }
        self.pending = 0..len;
        Ok(())
    }
}

/// One independently timed peer. Recreate when the route or device rate changes.
pub struct Playout {
    decoder: Decoder,
    jitter: Jitter,
    render: Option<Render>,
    peak: f32,
}

impl Playout {
    pub fn new() -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new(RATE, &Mapping::family0(2)?)?,
            jitter: Jitter::new(),
            render: None,
            peak: 0.,
        })
    }

    /// Highest absolute post-gain sample since the previous meter read.
    pub fn take_peak(&mut self) -> f32 {
        std::mem::take(&mut self.peak)
    }

    pub fn stats(&self) -> PlayoutStats {
        self.jitter.stats()
    }

    /// Enqueue one datagram. Ignore duplicate and obsolete packets. Invalid
    /// framing returns an error without changing the queue or codec state.
    pub fn push(&mut self, seq: u32, packet: &[u8]) -> Result<()> {
        if !(2..=MAX_PACKET_BYTES).contains(&packet.len())
            || packet::samples_per_frame(packet, RATE) != Some(FRAMES)
            || !matches!(packet::frame_sizes(packet).as_deref(), Ok([len]) if *len > 0)
        {
            self.jitter.stats.invalid += 1;
            anyhow::bail!("Expected one 10 ms Opus frame of at most {MAX_PACKET_BYTES} bytes");
        }
        self.jitter.push(seq, packet);
        Ok(())
    }

    /// Add the next device block at linear gain (0 to 8). Zero still advances
    /// time. Initialize output to silence once and clamp only after all sources.
    pub fn mix(&mut self, mut output: &mut [Frame], rate: u32, gain: f32) -> Result<()> {
        ensure!((0.0..=8.0).contains(&gain), "Invalid audio gain {gain}");
        let render = match &mut self.render {
            Some(render) => render,
            slot @ None => slot.insert(Render::new(rate)?),
        };
        ensure!(
            rate == render.rate,
            "Playback rate changed from {} to {rate}",
            render.rate
        );
        while !output.is_empty() {
            if !render.pending.is_empty() {
                let count = output.len().min(render.pending.len());
                for (dest, source) in output.iter_mut().zip(&render.block[render.pending.clone()]) {
                    let left = source[0] * gain;
                    let right = source[1] * gain;
                    self.peak = self.peak.max(left.abs()).max(right.abs());
                    dest[0] += left;
                    dest[1] += right;
                }
                render.pending.start += count;
                output = &mut output[count..];
                continue;
            }

            if !self.jitter.running() {
                let silence = self.jitter.prime(rate, output.len());
                output = &mut output[silence..];
                if !self.jitter.running() {
                    break;
                }
                self.decoder.reset()?;
                render.filter.reset();
            }

            render.decode(&mut self.decoder, &mut self.jitter)?;
        }
        Ok(())
    }
}
