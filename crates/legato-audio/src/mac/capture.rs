//! A private global tap is the aggregate's only input. In particular, never
//! add the default device as a subdevice: it could have microphone channels.

use super::callback::{Callback, State};
use super::hal::{self, status};
use crate::{AudioStream, CaptureMode, Frame};
use anyhow::{Result, ensure};
use objc2::AnyThread;
use objc2_core_audio::*;
use objc2_core_audio_types::*;
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_foundation::{NSArray, NSNumber, NSString, NSUUID};
use std::ffi::{CStr, c_void};
use std::ptr::NonNull;
use std::slice;

type Receive = Box<dyn FnMut(&[Frame], u32) + Send>;

fn behavior(mode: CaptureMode) -> CATapMuteBehavior {
    match mode {
        CaptureMode::Mirror => CATapMuteBehavior::Unmuted,
        CaptureMode::Redirect => CATapMuteBehavior::MutedWhenTapped,
    }
}

struct Tap(AudioObjectID);

impl Tap {
    fn new(mode: CaptureMode) -> Result<Self> {
        let own_process = NSNumber::new_u32(hal::process()?);
        let exclude = NSArray::from_slice(&[&*own_process]);
        let mut id = kAudioObjectUnknown;
        // SAFETY: the initializer takes HAL process object IDs as NSNumbers.
        // The description and its exclusion list stay alive through creation.
        unsafe {
            let desc = CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &exclude,
            );
            desc.setName(&NSString::from_str("Legato system audio"));
            desc.setPrivate(true);
            desc.setMuteBehavior(behavior(mode));
            ensure!(
                desc.isPrivate()
                    && desc.isExclusive()
                    && desc.processes().containsObject(&own_process)
                    && desc.isMuted() == behavior(mode),
                "Core Audio rejected the requested tap configuration"
            );
            status(
                "Create system audio tap",
                AudioHardwareCreateProcessTap(Some(&desc), &mut id),
            )?;
        }
        ensure!(
            id != kAudioObjectUnknown,
            "Core Audio returned no process tap"
        );
        Ok(Self(id))
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // SAFETY: we own this tap and the aggregate has been destroyed first.
        if let Err(error) = status("Destroy audio tap", unsafe {
            AudioHardwareDestroyProcessTap(self.0)
        }) {
            tracing::warn!(%error);
        }
    }
}

fn key(value: &'static CStr) -> CFRetained<CFString> {
    CFString::from_static_str(value.to_str().expect("Core Audio keys are ASCII"))
}

struct Aggregate {
    id: AudioObjectID,
    tap: Tap,
}

impl Aggregate {
    fn new(tap: Tap) -> Result<Self> {
        let uid = hal::tap_uid(tap.0)?;
        let sub_tap =
            CFDictionary::<CFString, CFString>::from_slices(&[&key(kAudioSubTapUIDKey)], &[&uid]);
        let taps = CFArray::from_objects(&[sub_tap.as_opaque()]);
        let unique = NSUUID::new().UUIDString();
        let description = CFDictionary::<CFString, CFType>::from_slices(
            &[
                &key(kAudioAggregateDeviceNameKey),
                &key(kAudioAggregateDeviceUIDKey),
                &key(kAudioAggregateDeviceIsPrivateKey),
                &key(kAudioAggregateDeviceTapListKey),
                &key(kAudioAggregateDeviceTapAutoStartKey),
            ],
            &[
                &CFString::from_static_str("Legato system audio"),
                &CFString::from_str(&unique.to_string()),
                &CFNumber::new_i32(1),
                taps.as_opaque(),
                // Don't wait for some other app to play audio before starting.
                &CFNumber::new_i32(0),
            ],
        );
        let mut id = kAudioObjectUnknown;
        // SAFETY: the aggregate description contains one sub-tap dictionary,
        // no subdevices, and uses the documented CF types for the other keys.
        status("Create private audio aggregate", unsafe {
            AudioHardwareCreateAggregateDevice(description.as_opaque(), NonNull::from(&mut id))
        })?;
        ensure!(
            id != kAudioObjectUnknown,
            "Core Audio returned no aggregate device"
        );
        Ok(Self { id, tap })
    }
}

impl Drop for Aggregate {
    fn drop(&mut self) {
        // SAFETY: our IOProc is removed before releasing the private aggregate.
        if let Err(error) = status("Destroy audio aggregate", unsafe {
            AudioHardwareDestroyAggregateDevice(self.id)
        }) {
            tracing::warn!(%error);
        }
    }
}

pub struct Capture {
    device: Aggregate,
    proc_id: AudioDeviceIOProcID,
    callback: Callback<Receive>,
}

impl Capture {
    pub(super) fn start(mode: CaptureMode, receive: Receive) -> Result<Self> {
        let device = Aggregate::new(Tap::new(mode)?)?;
        let rate = stereo_rate(hal::input_format(device.id)?)?;
        let callback = Callback::new(rate, receive);
        let mut proc_id = None;
        // SAFETY: callback owns a stable State<Receive> through IOProc teardown.
        status("Register system audio callback", unsafe {
            AudioDeviceCreateIOProcID(
                device.id,
                Some(input),
                callback.context(),
                NonNull::from(&mut proc_id),
            )
        })?;
        ensure!(
            proc_id.is_some(),
            "Core Audio returned no input callback ID"
        );
        let stream = Self {
            device,
            proc_id,
            callback,
        };
        // SAFETY: the ID belongs to this device. Drop also cleans up a failed start.
        status("Start system audio capture", unsafe {
            AudioDeviceStart(stream.device.id, stream.proc_id)
        })?;
        stream.callback.started();
        Ok(stream)
    }
}

impl AudioStream for Capture {
    fn check(&self) -> Result<()> {
        self.callback.check(|rate| {
            hal::live(self.device.id)?;
            hal::tap_uid(self.device.tap.0)?;
            ensure!(
                stereo_rate(hal::input_format(self.device.id)?)? == rate,
                "Audio tap sample rate changed"
            );
            Ok(())
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: this registration owns the refcon until destroyed. Stop the
        // read first so MutedWhenTapped ends even before destroying the tap.
        unsafe {
            if let Err(error) = status(
                "Stop audio tap",
                AudioDeviceStop(self.device.id, self.proc_id),
            ) {
                tracing::warn!(%error);
            }
            self.callback.unregistered(status(
                "Remove audio IOProc",
                AudioDeviceDestroyIOProcID(self.device.id, self.proc_id),
            ));
        }
    }
}

fn stereo_rate(format: AudioStreamBasicDescription) -> Result<u32> {
    let flags = format.mFormatFlags;
    let stride = if flags & kAudioFormatFlagIsNonInterleaved != 0 {
        4
    } else {
        8
    };
    ensure!(
        format.mFormatID == kAudioFormatLinearPCM
            && format.mChannelsPerFrame == 2
            && format.mBitsPerChannel == 32
            && format.mBytesPerFrame == stride
            && flags & (kAudioFormatFlagIsFloat | kAudioFormatFlagIsBigEndian)
                == kAudioFormatFlagIsFloat,
        "Expected native stereo float PCM, got {format:?}"
    );
    hal::rate(format.mSampleRate)
}

unsafe extern "C-unwind" fn input(
    _: AudioObjectID,
    _: NonNull<AudioTimeStamp>,
    list: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    _: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    context: *mut c_void,
) -> i32 {
    // SAFETY: the IOProc registration borrows this state and Core Audio
    // supplies the variable-length list for the duration of this call.
    unsafe {
        let state = &*context.cast::<State<Receive>>();
        state.invoke(|receive| {
            let count = (*list.as_ptr()).mNumberBuffers;
            if !(1..=2).contains(&count) {
                return false;
            }
            let data = &raw const (*list.as_ptr()).mBuffers;
            let buffers = slice::from_raw_parts(data.cast::<AudioBuffer>(), count as usize);
            deliver(buffers, state.rate, receive)
        });
    }
    0 // The IOProc contract requires noErr. Failures surface through check().
}

// SAFETY: each non-null data pointer must be readable for mDataByteSize
// bytes of native Float32 PCM until receive returns.
unsafe fn deliver(buffers: &[AudioBuffer], rate: u32, receive: &mut Receive) -> bool {
    for b in buffers {
        if b.mData.is_null() || !b.mData.cast::<f32>().is_aligned() || b.mDataByteSize == 0 {
            return false;
        }
    }
    let mut scratch = [[0.0; 2]; 256];
    match buffers {
        [stereo] if stereo.mNumberChannels == 2 && stereo.mDataByteSize.is_multiple_of(8) => {
            let len = stereo.mDataByteSize as usize / size_of::<Frame>();
            // SAFETY: verified alignment, number of channels and whole frames.
            let input = unsafe { slice::from_raw_parts(stereo.mData.cast::<Frame>(), len) };
            for chunk in input.chunks(scratch.len()) {
                let frames = &mut scratch[..chunk.len()];
                frames.copy_from_slice(chunk);
                crate::normalize(frames);
                receive(frames, rate);
            }
        }
        [l, r]
            if l.mNumberChannels == 1
                && r.mNumberChannels == 1
                && l.mDataByteSize == r.mDataByteSize
                && l.mDataByteSize.is_multiple_of(4) =>
        {
            let len = l.mDataByteSize as usize / size_of::<f32>();
            // SAFETY: both mono planes are aligned and have len complete samples.
            let left = unsafe { slice::from_raw_parts(l.mData.cast::<f32>(), len) };
            let right = unsafe { slice::from_raw_parts(r.mData.cast::<f32>(), len) };
            for (l, r) in left.chunks(scratch.len()).zip(right.chunks(scratch.len())) {
                for ((frame, &l), &r) in scratch.iter_mut().zip(l).zip(r) {
                    *frame = [l, r];
                }
                crate::normalize(&mut scratch[..l.len()]);
                receive(&scratch[..l.len()], rate);
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn redirect_mutes_only_while_reading() {
        assert_eq!(behavior(CaptureMode::Mirror), CATapMuteBehavior::Unmuted);
        assert_eq!(
            behavior(CaptureMode::Redirect),
            CATapMuteBehavior::MutedWhenTapped
        );
    }

    #[test]
    fn validates_pcm_layout_and_integral_sample_rate() {
        let mut f = AudioStreamBasicDescription {
            mSampleRate: 44_100.0,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagsNativeFloatPacked,
            mBytesPerPacket: 8,
            mFramesPerPacket: 1,
            mBytesPerFrame: 8,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        assert_eq!(stereo_rate(f).unwrap(), 44_100);
        f.mFormatFlags |= kAudioFormatFlagIsNonInterleaved;
        assert!(stereo_rate(f).is_err());
        f.mBytesPerFrame = 4;
        f.mBytesPerPacket = 4;
        assert_eq!(stereo_rate(f).unwrap(), 44_100);
        f.mFormatFlags |= kAudioFormatFlagIsBigEndian;
        assert!(stereo_rate(f).is_err());
        f.mFormatFlags = kAudioFormatFlagIsSignedInteger;
        assert!(stereo_rate(f).is_err());
        for hz in [0.0, -1.0, f64::NAN, f64::INFINITY, 48_000.5] {
            assert!(hal::rate(hz).is_err());
        }
    }

    fn buffer(data: &mut [f32], channels: u32) -> AudioBuffer {
        AudioBuffer {
            mNumberChannels: channels,
            mDataByteSize: size_of_val(data) as u32,
            mData: data.as_mut_ptr().cast(),
        }
    }

    #[test]
    fn preserves_stereo_order_and_partial_last_chunk() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let copy = received.clone();
        let mut receive: Receive = Box::new(move |data, rate| {
            assert_eq!(rate, 48_000);
            copy.lock().unwrap().extend_from_slice(data);
        });
        let mut stereo = [0.25, -0.75, 1.5, f32::NAN];
        let mut left = [0.1; 513];
        let mut right = [-0.2; 513];
        // SAFETY: these buffers point at live native float arrays.
        unsafe {
            assert!(deliver(&[buffer(&mut stereo, 2)], 48_000, &mut receive));
            assert!(deliver(
                &[buffer(&mut left, 1), buffer(&mut right, 1)],
                48_000,
                &mut receive
            ));
        }
        let got = received.lock().unwrap();
        assert_eq!(&got[..2], &[[0.25, -0.75], [1.0, 0.0]]);
        assert_eq!(&got[2..], &[[0.1, -0.2]; 513]);
    }

    #[test]
    fn rejects_missing_truncated_and_mismatched_buffers() {
        let mut receive: Receive = Box::new(|_, _| panic!("malformed buffer delivered"));
        let mut data = [0.0; 3];
        let mut other = [0.0; 2];
        // SAFETY: valid backing arrays or explicitly missing input.
        unsafe {
            assert!(!deliver(&[buffer(&mut data, 2)], 48_000, &mut receive));
            assert!(!deliver(
                &[buffer(&mut data, 1), buffer(&mut other, 1)],
                48_000,
                &mut receive
            ));
            let mut missing = buffer(&mut other, 2);
            missing.mData = std::ptr::null_mut();
            assert!(!deliver(&[missing], 48_000, &mut receive));
        }
    }
}
