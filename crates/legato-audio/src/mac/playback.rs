//! AUHAL can convert a stereo client stream to the selected device's format.
//! Its output-only mode avoids starting input on duplex devices.

use super::callback::{Callback, State};
use super::hal::{self, status};
use crate::{AudioStream, Frame, Output};
use anyhow::{Context, Result, ensure};
use objc2_audio_toolbox::*;
use objc2_core_audio::AudioObjectID;
use objc2_core_audio_types::*;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::slice;

type Render = Box<dyn FnMut(&mut [Frame], u32) + Send>;

fn select(outputs: Vec<(AudioObjectID, Output)>, uid: &str) -> Result<AudioObjectID> {
    let mut matches = outputs.into_iter().filter(|(_, output)| output.id == uid);
    let (device, _) = matches
        .next()
        .context("The selected audio output is no longer available")?;
    ensure!(matches.next().is_none(), "Ambiguous Core Audio device UID");
    Ok(device)
}

fn stereo(rate: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: rate.into(),
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagsNativeFloatPacked,
        mBytesPerPacket: size_of::<Frame>() as u32,
        mFramesPerPacket: 1,
        mBytesPerFrame: size_of::<Frame>() as u32,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

pub struct Playback {
    unit: AudioUnit,
    device: AudioObjectID,
    uid: String,
    callback: Callback<Render>,
    initialized: bool,
}

impl Playback {
    pub(super) fn start(uid: &str, render: Render) -> Result<Self> {
        let device = select(hal::outputs()?, uid)?;
        let rate = hal::nominal_rate(device)?;
        let callback = Callback::new(rate, render);
        let mut description = AudioComponentDescription {
            componentType: kAudioUnitType_Output,
            componentSubType: kAudioUnitSubType_HALOutput,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0,
        };
        let mut unit = ptr::null_mut();
        // SAFETY: the component search starts at the beginning of the list.
        // The resulting instance is owned by Playback, including on startup errors.
        unsafe {
            let component =
                AudioComponentFindNext(ptr::null_mut(), NonNull::from(&mut description));
            ensure!(!component.is_null(), "HAL audio output is unavailable");
            status(
                "Create HAL output",
                AudioComponentInstanceNew(component, NonNull::from(&mut unit)),
            )?;
        }
        ensure!(!unit.is_null(), "Core Audio returned no HAL output");
        let mut stream = Self {
            unit,
            device,
            uid: uid.to_owned(),
            callback,
            initialized: false,
        };
        // SAFETY: enable flags and current device are UInt32. The input scope
        // of bus 0 is the *client* side of playback. Its render refcon remains
        // valid until the unit has been stopped, uninitialized and disposed.
        unsafe {
            stream.set(
                kAudioOutputUnitProperty_EnableIO,
                kAudioUnitScope_Input,
                1,
                &0u32,
            )?;
            stream.set(
                kAudioOutputUnitProperty_EnableIO,
                kAudioUnitScope_Output,
                0,
                &1u32,
            )?;
            stream.set(
                kAudioOutputUnitProperty_CurrentDevice,
                kAudioUnitScope_Global,
                0,
                &device,
            )?;
            stream.set(
                kAudioUnitProperty_StreamFormat,
                kAudioUnitScope_Input,
                0,
                &stereo(rate),
            )?;
            let callback = AURenderCallbackStruct {
                inputProc: Some(output),
                inputProcRefCon: stream.callback.context(),
            };
            stream.set(
                kAudioUnitProperty_SetRenderCallback,
                kAudioUnitScope_Input,
                0,
                &callback,
            )?;
            status("Initialize HAL output", AudioUnitInitialize(unit))?;
            stream.initialized = true;
            stream.verify_device(rate)?;
            status("Start HAL output", AudioOutputUnitStart(unit))?;
        }
        stream.callback.started();
        Ok(stream)
    }

    // The caller supplies the property-specific type, scope and element.
    unsafe fn set<T>(&self, property: u32, scope: u32, element: u32, value: &T) -> Result<()> {
        // SAFETY: the unit is live and Core Audio copies the supplied value.
        let code = unsafe {
            AudioUnitSetProperty(
                self.unit,
                property,
                scope,
                element,
                ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        };
        status("Configure HAL output", code)
            .with_context(|| format!("property {property}, bus {element}"))
    }

    fn get(&self, property: u32) -> Result<u32> {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: CurrentDevice and IsRunning are global UInt32 properties.
        status("Read HAL output state", unsafe {
            AudioUnitGetProperty(
                self.unit,
                property,
                kAudioUnitScope_Global,
                0,
                NonNull::from(&mut value).cast(),
                NonNull::from(&mut size),
            )
        })?;
        ensure!(
            size as usize == size_of::<u32>(),
            "Invalid HAL output property size"
        );
        Ok(value)
    }

    fn verify_device(&self, rate: u32) -> Result<()> {
        hal::live(self.device)?;
        ensure!(
            self.get(kAudioOutputUnitProperty_CurrentDevice)? == self.device
                && hal::device_uid(self.device)? == self.uid,
            "Selected audio device changed"
        );
        ensure!(
            hal::nominal_rate(self.device)? == rate,
            "Audio output sample rate changed"
        );
        Ok(())
    }
}

impl AudioStream for Playback {
    fn check(&self) -> Result<()> {
        self.callback.check(|rate| {
            self.verify_device(rate)?;
            ensure!(
                self.get(kAudioOutputUnitProperty_IsRunning)? != 0,
                "HAL output stopped"
            );
            Ok(())
        })
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // SAFETY: the unit is uniquely owned, and the callback outlives disposal.
        unsafe {
            if self.initialized {
                if let Err(error) = status("Stop HAL output", AudioOutputUnitStop(self.unit)) {
                    tracing::warn!(%error);
                }
                if let Err(error) =
                    status("Uninitialize HAL output", AudioUnitUninitialize(self.unit))
                {
                    tracing::warn!(%error);
                }
            }
            self.callback.unregistered(status(
                "Dispose HAL output",
                AudioComponentInstanceDispose(self.unit),
            ));
        }
    }
}

unsafe extern "C-unwind" fn output(
    context: NonNull<c_void>,
    _: NonNull<AudioUnitRenderActionFlags>,
    _: NonNull<AudioTimeStamp>,
    _: u32,
    count: u32,
    list: *mut AudioBufferList,
) -> i32 {
    // SAFETY: the render registration borrows this State<Render>. AUHAL
    // provides writable, exclusive buffers for this render cycle.
    unsafe {
        let state = context.cast::<State<Render>>().as_ref();
        render(state, count, list)
    }
}

unsafe fn render(state: &State<Render>, count: u32, list: *mut AudioBufferList) -> i32 {
    if count == 0 {
        return 0;
    }
    // SAFETY: AUHAL provides the list and mDataByteSize bytes of storage.
    let buffer = NonNull::new(list)
        .filter(|list| unsafe { (*list.as_ptr()).mNumberBuffers == 1 })
        .map(|list| unsafe { (*list.as_ptr()).mBuffers[0] })
        .filter(|b| {
            b.mNumberChannels == 2
                && !b.mData.is_null()
                && b.mData.cast::<Frame>().is_aligned()
                && b.mDataByteSize as usize >= count as usize * size_of::<Frame>()
        });
    let Some(buffer) = buffer else {
        state.invoke(|_| false);
        return kAudioUnitErr_InvalidParameter;
    };
    // SAFETY: the negotiated interleaved layout and storage have been checked.
    // Initialize even if no samples are rendered or the previous call failed.
    let frames = unsafe {
        let data = buffer.mData.cast::<Frame>();
        data.write_bytes(0, count as usize);
        slice::from_raw_parts_mut(data, count as usize)
    };
    if !state.invoke(|render| {
        render(frames, state.rate);
        crate::normalize(frames);
        true
    }) {
        frames.fill([0.0; 2]);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_uid_wins_over_default_or_duplicate_names() {
        let device = |uid: &str, is_default| Output {
            id: uid.to_owned(),
            name: "Headphones".into(),
            is_default,
        };
        let devices = vec![(3, device("a", true)), (9, device("b", false))];
        assert_eq!(select(devices.clone(), "b").unwrap(), 9);
        assert!(select(devices.clone(), "Headphones").is_err());
        assert!(select(devices, "gone").is_err());
        assert!(select(vec![(3, device("a", true)), (9, device("a", false))], "a").is_err());
    }

    fn cycle(callback: &Callback<Render>, data: &mut [Frame], count: u32) -> i32 {
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 2,
                mDataByteSize: size_of_val(data) as u32,
                mData: data.as_mut_ptr().cast(),
            }],
        };
        // SAFETY: live callback, single writable interleaved buffer.
        unsafe {
            render(
                &*callback.context().cast::<State<Render>>(),
                count,
                &mut list,
            )
        }
    }

    #[test]
    fn each_render_starts_silent_and_underruns_stay_silent() {
        let mut first = true;
        let render: Render = Box::new(move |frames, rate| {
            assert_eq!(rate, 44_100);
            assert_eq!(frames, [[0.0; 2]; 2]);
            if first {
                frames[0] = [0.25, -0.5];
                first = false;
            }
        });
        let callback = Callback::new(44_100, render);
        let mut data = [[1.0; 2]; 2];
        assert_eq!(cycle(&callback, &mut data, 2), 0);
        assert_eq!(data, [[0.25, -0.5], [0.0; 2]]);
        assert_eq!(cycle(&callback, &mut data, 2), 0);
        assert_eq!(data, [[0.0; 2]; 2]);
        callback.check(|_| Ok(())).unwrap();
    }

    #[test]
    fn non_finite_and_out_of_range_samples_do_not_reach_the_device() {
        let render: Render = Box::new(|frames, _| {
            frames[0] = [f32::NAN, f32::INFINITY];
            frames[1] = [-1.2, 1.2];
        });
        let callback = Callback::new(48_000, render);
        let mut data = [[0.0; 2]; 2];
        assert_eq!(cycle(&callback, &mut data, 2), 0);
        assert_eq!(data, [[0.0; 2], [-1.0, 1.0]]);
    }

    #[test]
    fn callback_panic_discards_partial_render_and_is_terminal() {
        let render: Render = Box::new(|data, _| {
            data[0] = [1.0; 2];
            panic!("test callback");
        });
        let callback = Callback::new(48_000, render);
        let mut data = [[1.0; 2]];
        assert_eq!(cycle(&callback, &mut data, 1), 0);
        assert_eq!(data, [[0.0; 2]]);
        assert!(
            callback
                .check(|_| Ok(()))
                .unwrap_err()
                .to_string()
                .contains("panicked")
        );
    }

    #[test]
    fn undersized_output_is_rejected_before_writing() {
        let render: Render = Box::new(|_, _| panic!("invalid render"));
        let callback = Callback::new(48_000, render);
        let mut data = [[0.5; 2]];
        assert_ne!(cycle(&callback, &mut data, 2), 0);
        assert_eq!(data, [[0.5; 2]]);
        assert!(callback.check(|_| Ok(())).is_err());
    }
}
