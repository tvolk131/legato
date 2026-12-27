//! HAL property reads. None of these start I/O or set a device property.

use crate::Output;
use anyhow::{Context, Result, ensure};
use objc2_core_audio::*;
use objc2_core_audio_types::AudioStreamBasicDescription;
use objc2_core_foundation::{CFRetained, CFString};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

pub(super) fn status(operation: &str, code: i32) -> Result<()> {
    ensure!(
        code == 0,
        "{operation} failed (OSStatus {code}, {code:#010x})"
    );
    Ok(())
}

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

// The caller must select a fixed-size global property returning a T and
// supply a PID only for the PID-to-process translation.
unsafe fn read<T: Copy>(id: AudioObjectID, selector: u32, pid: Option<i32>) -> Result<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let mut size = size_of::<T>() as u32;
    let (len, qualifier) = match &pid {
        Some(pid) => (size_of::<i32>() as u32, ptr::from_ref(pid).cast()),
        None => (0, ptr::null()),
    };
    // SAFETY: the address, qualifier and storage are valid for the synchronous call.
    let code = unsafe {
        AudioObjectGetPropertyData(
            id,
            NonNull::from(&mut address(selector, kAudioObjectPropertyScopeGlobal)),
            len,
            qualifier,
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    status("Read Core Audio property", code)
        .with_context(|| format!("object {id}, selector {selector:#x}"))?;
    ensure!(
        size as usize == size_of::<T>(),
        "Unexpected Core Audio property size {size}"
    );
    // SAFETY: Core Audio wrote the complete requested property.
    Ok(unsafe { value.assume_init() })
}

// Both list selectors return AudioObjectIDs. A device can disappear between
// the size and data queries, so use only the number of IDs actually written.
fn ids(id: AudioObjectID, selector: u32, scope: u32) -> Result<Vec<AudioObjectID>> {
    let mut address = address(selector, scope);
    let mut bytes = 0;
    // SAFETY: these lists take no qualifier, and all storage lives through the calls.
    unsafe {
        status(
            "Get Core Audio list size",
            AudioObjectGetPropertyDataSize(
                id,
                NonNull::from(&mut address),
                0,
                ptr::null(),
                NonNull::from(&mut bytes),
            ),
        )?;
        let width = size_of::<AudioObjectID>();
        ensure!(
            (bytes as usize).is_multiple_of(width),
            "Invalid Core Audio ID list"
        );
        let mut ids = vec![0; bytes as usize / width];
        if !ids.is_empty() {
            status(
                "Read Core Audio list",
                AudioObjectGetPropertyData(
                    id,
                    NonNull::from(&mut address),
                    0,
                    ptr::null(),
                    NonNull::from(&mut bytes),
                    NonNull::from(ids.as_mut_slice()).cast(),
                ),
            )?;
            ensure!(
                (bytes as usize).is_multiple_of(width) && bytes as usize / width <= ids.len(),
                "Invalid Core Audio list size"
            );
            ids.truncate(bytes as usize / width);
        }
        Ok(ids)
    }
}

pub(super) fn process() -> Result<AudioObjectID> {
    // SAFETY: this selector maps a pid_t qualifier to one AudioObjectID.
    let id = unsafe {
        read(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyTranslatePIDToProcessObject,
            Some(std::process::id() as i32),
        )?
    };
    ensure!(
        id != kAudioObjectUnknown,
        "Cannot exclude this process from the audio tap"
    );
    Ok(id)
}

pub(super) fn live(device: AudioObjectID) -> Result<()> {
    // SAFETY: DeviceIsAlive returns a UInt32.
    let alive: u32 = unsafe { read(device, kAudioDevicePropertyDeviceIsAlive, None)? };
    ensure!(alive != 0, "Audio device {device} disconnected");
    Ok(())
}

pub(super) fn rate(hz: f64) -> Result<u32> {
    ensure!(
        hz >= 1.0 && hz <= u32::MAX as f64 && hz.fract() == 0.0,
        "Unsupported Core Audio sample rate {hz}"
    );
    Ok(hz as u32)
}

pub(super) fn nominal_rate(device: AudioObjectID) -> Result<u32> {
    // SAFETY: NominalSampleRate returns a Float64.
    rate(unsafe { read(device, kAudioDevicePropertyNominalSampleRate, None)? })
}

pub(super) fn input_format(device: AudioObjectID) -> Result<AudioStreamBasicDescription> {
    let streams = ids(
        device,
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyScopeInput,
    )?;
    ensure!(
        streams.len() == 1,
        "Expected one stereo tap stream, got {}",
        streams.len()
    );
    // SAFETY: the virtual format describes the PCM the device supplies to its IOProc.
    unsafe { read(streams[0], kAudioStreamPropertyVirtualFormat, None) }
}

fn string(id: AudioObjectID, selector: u32) -> Result<CFRetained<CFString>> {
    // SAFETY: these three properties transfer a +1 CFString to their caller.
    assert!(
        [
            kAudioObjectPropertyName,
            kAudioDevicePropertyDeviceUID,
            kAudioTapPropertyUID
        ]
        .contains(&selector)
    );
    unsafe {
        let value: *mut CFString = read(id, selector, None)?;
        Ok(CFRetained::from_raw(
            NonNull::new(value).context("Missing Core Audio string")?,
        ))
    }
}

pub(super) fn tap_uid(id: AudioObjectID) -> Result<CFRetained<CFString>> {
    string(id, kAudioTapPropertyUID)
}

pub(super) fn device_uid(id: AudioObjectID) -> Result<String> {
    let uid = string(id, kAudioDevicePropertyDeviceUID)?.to_string();
    ensure!(!uid.is_empty(), "Empty Core Audio device UID");
    Ok(uid)
}

fn individual_output(class: AudioClassID, transport: u32) -> bool {
    class != kAudioAggregateDeviceClassID
        && transport != kAudioDeviceTransportTypeAggregate
        && transport != kAudioDeviceTransportTypeVirtual
}

#[test]
fn exclude_aggregate_multi_output_and_virtual_devices() {
    assert!(!individual_output(
        kAudioAggregateDeviceClassID,
        kAudioDeviceTransportTypeUSB
    ));
    assert!(!individual_output(
        kAudioDeviceClassID,
        kAudioDeviceTransportTypeAggregate
    ));
    assert!(!individual_output(
        kAudioDeviceClassID,
        kAudioDeviceTransportTypeVirtual
    ));
    assert!(individual_output(
        kAudioDeviceClassID,
        kAudioDeviceTransportTypeBuiltIn
    ));
    assert!(individual_output(
        kAudioDeviceClassID,
        kAudioDeviceTransportTypeBluetooth
    ));
}

fn output(device: AudioObjectID, default: AudioObjectID) -> Result<Option<Output>> {
    live(device)?;
    if ids(
        device,
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyScopeOutput,
    )?
    .is_empty()
    {
        return Ok(None);
    }
    // Multi-output devices can also play through an unintended speaker.
    // SAFETY: Class and TransportType are global UInt32 properties.
    let (class, transport) = unsafe {
        (
            read(device, kAudioObjectPropertyClass, None)?,
            read(device, kAudioDevicePropertyTransportType, None)?,
        )
    };
    if !individual_output(class, transport) {
        return Ok(None);
    }
    Ok(Some(Output {
        id: device_uid(device)?,
        name: string(device, kAudioObjectPropertyName)?.to_string(),
        is_default: device == default,
    }))
}

pub(super) fn outputs() -> Result<Vec<(AudioObjectID, Output)>> {
    let system = kAudioObjectSystemObject as AudioObjectID;
    // SAFETY: DefaultOutputDevice returns one AudioObjectID, possibly unknown.
    let default = unsafe { read(system, kAudioHardwarePropertyDefaultOutputDevice, None)? };
    let devices = ids(
        system,
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    )?;
    // A stale or inaccessible device mustn't hide the rest of the list.
    let mut outputs = Vec::new();
    for device in devices {
        match output(device, default) {
            Ok(Some(output)) => outputs.push((device, output)),
            Ok(None) => {}
            Err(error) => tracing::debug!(device, %error, "skipping unavailable audio device"),
        }
    }
    Ok(outputs)
}

#[test]
#[ignore = "queries HAL process metadata without registering a tap or starting I/O"]
fn resolves_own_process_before_opening_a_stream() -> Result<()> {
    let id = process()?;
    // SAFETY: the process object's PID property returns a pid_t.
    let pid: i32 = unsafe { read(id, kAudioProcessPropertyPID, None)? };
    assert_eq!(pid as u32, std::process::id());
    Ok(())
}
