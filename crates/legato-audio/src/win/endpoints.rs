//! Only active render endpoints ever enter the selection set. In particular,
//! an arbitrary supplied ID cannot open a capture endpoint or a default alias.

use anyhow::{Context, Result, ensure};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};

use crate::Output;

fn id(device: &IMMDevice) -> Result<String> {
    // SAFETY: GetId returns a NUL-terminated COM allocation. Free it even
    // on conversion failure. A lossy conversion could alias a different ID.
    unsafe {
        let text = device.GetId()?;
        ensure!(!text.is_null(), "missing Windows audio endpoint ID");
        let result = text.to_string();
        CoTaskMemFree(Some(text.as_ptr().cast()));
        Ok(result?)
    }
}

fn name(device: &IMMDevice) -> windows_core::Result<String> {
    // SAFETY: the property store is read-only. The owning PROPVARIANT
    // clears its contents after the display name has been copied.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ)?;
        Ok(store.GetValue(&PKEY_Device_FriendlyName)?.to_string())
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: all endpoint operations run in the worker's COM apartment.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .context("creating Windows audio endpoint enumerator")
}

fn active(devices: &IMMDeviceEnumerator) -> Result<Vec<(String, IMMDevice)>> {
    // SAFETY: the collection owns the enumerated devices and Item returns
    // individual references that stay on this thread.
    unsafe {
        let collection = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        (0..collection.GetCount()?)
            .map(|index| {
                let device = collection.Item(index)?;
                Ok((id(&device)?, device))
            })
            .collect()
    }
}

pub(super) fn list() -> Result<Vec<Output>> {
    let devices = enumerator()?;
    // SAFETY: query only the multimedia render role. A machine can have
    // no default output (for example after unplugging the last headset).
    let default = match unsafe { devices.GetDefaultAudioEndpoint(eRender, eMultimedia) } {
        Ok(device) => Some(id(&device)?),
        Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => None,
        Err(e) => return Err(e).context("looking up the Windows default audio output"),
    };
    Ok(active(&devices)?
        .into_iter()
        .map(|(id, device)| {
            let name = name(&device)
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.clone());
            Output {
                is_default: default.as_ref() == Some(&id),
                id,
                name,
            }
        })
        .collect())
}

pub(super) fn open(requested: &str) -> Result<IAudioClient> {
    let (_, device) = active(&enumerator()?)?
        .into_iter()
        .find(|(id, _)| id == requested)
        .with_context(|| format!("Windows audio output {requested:?} is not active"))?;
    // SAFETY: activate only the exact render device selected above.
    unsafe { device.Activate(CLSCTX_ALL, None) }
        .with_context(|| format!("opening Windows audio output {requested:?}"))
}
