//! Hardware H.264 encoding with VideoToolbox, tuned for latency: real-time, no frame
//! reordering, low-latency rate control, keyframes on request.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::CVPixelBuffer;
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_H264_ConstrainedHigh_AutoLevel,
    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
};

use crate::h264;

/// One encoded picture, as an Annex B access unit (SPS and PPS included on keyframes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Presentation time, from the start of the stream.
    pub pts: Duration,
    /// When the picture appeared on the display, if the caller said.
    pub shown_at: Option<std::time::Instant>,
    /// Which track it's for (see [`crate::adaptive`]), if the caller said.
    pub track: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Average bits per second.
    pub bitrate: u32,
}

struct Sink {
    on_frame: Mutex<Box<dyn FnMut(Result<EncodedFrame>) + Send>>,
    /// Pictures the encoder dropped rather than encoding (it couldn't keep up).
    dropped: std::sync::atomic::AtomicU32,
}

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    sink: *mut Sink,
}

// SAFETY: VTCompressionSession may be used from any thread; the sink is only touched
// through its mutex.
unsafe impl Send for Encoder {}
// SAFETY: as above; callers serialise `encode` themselves when frame order matters.
unsafe impl Sync for Encoder {}

fn check(status: i32, what: &str) -> Result<()> {
    if status != 0 {
        bail!("{what} failed (OSStatus {status})");
    }
    Ok(())
}

fn set(session: &VTCompressionSession, key: &CFString, value: &CFType) -> Result<()> {
    // SAFETY: a valid session, key and value.
    let status = unsafe { VTSessionSetProperty(session, key, Some(value)) };
    check(status, &format!("setting {key}"))
}

/// Peak byte budget per second (1.5× average bitrate) for VideoToolbox's 1-second
/// `DataRateLimits` cap.
fn peak_bytes_per_second(bitrate: u32) -> i64 {
    let clamped = u64::from(bitrate.clamp(1_000_000, 200_000_000));
    ((clamped * 3) / 16).max(1) as i64
}

/// Applies the target average bitrate and a best-effort 1-second peak data-rate cap
/// (1.5× average) so bursty scenes do not saturate the link.
fn apply_bitrate(session: &VTCompressionSession, bitrate: u32) -> Result<()> {
    let clamped = bitrate.clamp(1_000_000, 200_000_000);
    // SAFETY: VideoToolbox compression property keys are valid static CFStrings.
    unsafe {
        set(
            session,
            kVTCompressionPropertyKey_AverageBitRate,
            &CFNumber::new_i64(clamped.into()),
        )?;
        let bytes = CFNumber::new_i64(peak_bytes_per_second(clamped));
        let seconds = CFNumber::new_f64(1.0);
        let limits = CFArray::<CFNumber>::from_objects(&[&*bytes, &*seconds]);
        if let Err(e) = set(
            session,
            kVTCompressionPropertyKey_DataRateLimits,
            limits.as_opaque(),
        ) {
            tracing::debug!("peak data-rate limit isn't supported: {e:#}");
        }
    }
    Ok(())
}

impl Encoder {
    /// Starts an encoder. `on_frame` is called on a VideoToolbox thread with each encoded
    /// frame, in order.
    pub fn new(
        config: EncoderConfig,
        on_frame: impl FnMut(Result<EncodedFrame>) + Send + 'static,
    ) -> Result<Self> {
        let sink: *mut Sink = Box::into_raw(Box::new(Sink {
            on_frame: Mutex::new(Box::new(on_frame)),
            dropped: std::sync::atomic::AtomicU32::new(0),
        }));
        // SAFETY: standard VideoToolbox setup; `sink` outlives the session (freed in Drop
        // after the session is invalidated).
        unsafe {
            let spec = CFDictionary::<CFString, CFBoolean>::from_slices(
                &[kVTVideoEncoderSpecification_EnableLowLatencyRateControl],
                &[CFBoolean::new(true)],
            );
            let mut out = ptr::null_mut();
            let status = VTCompressionSession::create(
                None,
                config.width as i32,
                config.height as i32,
                kCMVideoCodecType_H264,
                Some(spec.as_opaque()),
                None,
                None,
                Some(output),
                sink.cast(),
                NonNull::from(&mut out),
            );
            if status != 0 || out.is_null() {
                drop(Box::from_raw(sink));
                bail!("couldn't start the H.264 encoder (OSStatus {status})");
            }
            let session = CFRetained::from_raw(NonNull::new_unchecked(out));
            let encoder = Self { session, sink };
            let s = &encoder.session;
            set(s, kVTCompressionPropertyKey_RealTime, CFBoolean::new(true))?;
            set(
                s,
                kVTCompressionPropertyKey_AllowFrameReordering,
                CFBoolean::new(false),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_H264_ConstrainedHigh_AutoLevel,
            )?;
            apply_bitrate(s, config.bitrate)?;
            set(
                s,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                &CFNumber::new_i32(config.fps as i32),
            )?;
            // Keyframes are sent when a viewer asks, plus one a minute to heal any damage.
            set(
                s,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                &CFNumber::new_i32((config.fps * 60) as i32),
            )?;
            check(s.prepare_to_encode_frames(), "preparing the encoder")?;
            Ok(encoder)
        }
    }

    /// Queues a picture. With `keyframe`, it's encoded so a decoder can start from it.
    pub fn encode(&self, image: &CVPixelBuffer, pts: Duration, keyframe: bool) -> Result<()> {
        // SAFETY: a live session and pixel buffer; the options dictionary is retained for
        // the call.
        unsafe {
            let options = keyframe.then(|| {
                CFDictionary::<CFString, CFBoolean>::from_slices(
                    &[kVTEncodeFrameOptionKey_ForceKeyFrame],
                    &[CFBoolean::new(true)],
                )
            });
            let status = self.session.encode_frame(
                image,
                CMTime::new(pts.as_micros() as i64, 1_000_000),
                kCMTimeInvalid,
                options.as_deref().map(|o| o.as_opaque()),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            check(status, "encoding a frame")
        }
    }

    /// Encodes a picture and waits until it has been delivered to `on_frame`.
    ///
    /// Left to itself the encoder keeps about five frames in flight, which adds about
    /// five frame intervals of lag (80 ms at 60 fps) and holds the last pictures back
    /// when the screen goes still. Waiting costs throughput instead: about 16 ms per
    /// 4K frame and 8 ms per 1440p frame on Apple silicon.
    pub fn encode_now(&self, image: &CVPixelBuffer, pts: Duration, keyframe: bool) -> Result<()> {
        self.encode(image, pts, keyframe)?;
        self.flush();
        Ok(())
    }

    /// Encodes a picture, then waits until the one before it (at `previous`) has been
    /// delivered, leaving this one in flight. For when frames take most of their time
    /// budget: the encoder works on one while the other goes out, at the cost of about a
    /// frame of delay. Call [`Encoder::flush`] if no picture follows soon.
    pub fn encode_overlapped(
        &self,
        image: &CVPixelBuffer,
        pts: Duration,
        keyframe: bool,
        previous: Option<Duration>,
    ) -> Result<()> {
        self.encode(image, pts, keyframe)?;
        if let Some(previous) = previous {
            // SAFETY: a live session.
            unsafe {
                self.session
                    .complete_frames(CMTime::new(previous.as_micros() as i64, 1_000_000))
            };
        }
        Ok(())
    }

    /// Updates the target average bitrate (and peak cap) on the live session.
    pub fn set_bitrate(&self, bitrate: u32) -> Result<()> {
        apply_bitrate(&self.session, bitrate)
    }

    /// How many pictures the encoder has dropped so far.
    pub fn dropped(&self) -> u32 {
        // SAFETY: the sink lives as long as the encoder.
        unsafe { &*self.sink }
            .dropped
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Waits until every queued picture has been delivered.
    pub fn flush(&self) {
        // SAFETY: a live session.
        unsafe { self.session.complete_frames(kCMTimeInvalid) };
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: after invalidation no more callbacks arrive, so the sink can go.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Box::from_raw(self.sink));
        }
    }
}

unsafe extern "C-unwind" fn output(
    refcon: *mut c_void,
    _frame_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: `refcon` is the sink passed at creation, alive until the session is gone.
    let sink = unsafe { &*(refcon as *const Sink) };
    let result = if status != 0 {
        Err(anyhow::anyhow!("encoding failed (OSStatus {status})"))
    } else if sample.is_null() {
        // The encoder dropped the frame.
        sink.dropped
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return;
    } else {
        // SAFETY: VideoToolbox passes a valid sample buffer for the call's duration.
        unsafe { to_annex_b(&*sample) }
    };
    if let Ok(mut on_frame) = sink.on_frame.lock() {
        on_frame(result);
    }
}

/// Converts an encoded sample buffer (AVCC) to an Annex B access unit.
unsafe fn to_annex_b(sample: &CMSampleBuffer) -> Result<EncodedFrame> {
    // SAFETY: CoreMedia accessors on a valid sample buffer.
    unsafe {
        let Some(block) = sample.data_buffer() else {
            bail!("encoded frame has no data");
        };
        let len = block.data_length();
        let keyframe = !not_sync(sample);
        let Some(format) = sample.format_description() else {
            bail!("encoded frame has no format");
        };
        let mut out = Vec::with_capacity(len + 64);
        let mut count = 0usize;
        let mut nal_len = 0i32;
        check(
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                &format,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
                &mut nal_len,
            ),
            "reading H.264 parameter sets",
        )?;
        if keyframe {
            for i in 0..count {
                let mut set = ptr::null();
                let mut size = 0usize;
                check(
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        &format,
                        i,
                        &mut set,
                        &mut size,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    ),
                    "reading an H.264 parameter set",
                )?;
                h264::push_nal(std::slice::from_raw_parts(set, size), &mut out);
            }
        }
        let start = out.len();
        out.resize(start + len, 0);
        check(
            block.copy_data_bytes(
                0,
                len,
                NonNull::new_unchecked(out[start..].as_mut_ptr().cast()),
            ),
            "reading an encoded frame",
        )?;
        if nal_len == 4 {
            h264::replace_avcc_lengths(&mut out[start..]).context("malformed encoded frame")?;
        } else {
            let avcc = out.split_off(start);
            h264::avcc_to_annex_b(&avcc, nal_len as usize, &mut out)
                .context("malformed encoded frame")?;
        }
        let pts = sample.presentation_time_stamp();
        // Exact for the microsecond timestamps `encode` is given.
        let pts = if pts.timescale > 0 && pts.value >= 0 {
            Duration::from_micros((pts.value as i128 * 1_000_000 / pts.timescale as i128) as u64)
        } else {
            Duration::ZERO
        };
        Ok(EncodedFrame {
            data: out,
            keyframe,
            pts,
            shown_at: None,
            track: 0,
        })
    }
}

/// Whether the sample is marked as depending on earlier ones.
unsafe fn not_sync(sample: &CMSampleBuffer) -> bool {
    // SAFETY: attachments of a valid sample buffer; the dictionary lives as long as it.
    unsafe {
        let Some(attachments) = sample.sample_attachments_array(false) else {
            return false;
        };
        if attachments.count() == 0 {
            return false;
        }
        let dict = attachments.value_at_index(0) as *const CFDictionary;
        let Some(dict) = dict.as_ref() else {
            return false;
        };
        let key: *const CFString = kCMSampleAttachmentKey_NotSync;
        let value = dict.value(key.cast()) as *const CFBoolean;
        value.as_ref().is_some_and(CFBoolean::as_bool)
    }
}

#[cfg(test)]
mod tests {
    use super::peak_bytes_per_second;

    #[test]
    fn peak_data_rate_limit_gives_headroom_and_clamps_bounds() {
        assert_eq!(peak_bytes_per_second(40_000_000), 7_500_000);
        assert_eq!(peak_bytes_per_second(12_000_000), 2_250_000);
        assert_eq!(peak_bytes_per_second(0), 187_500);
        assert_eq!(peak_bytes_per_second(u32::MAX), 37_500_000);
    }
}
