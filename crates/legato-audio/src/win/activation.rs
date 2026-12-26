//! Process loopback has its own virtual device. Endpoint loopback would
//! include Legato's playback and feed the other peer its own audio.

use std::mem::ManuallyDrop;
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Media::Audio::{
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioClient, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};
use windows::Win32::System::Com::BLOB;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{ComObject, HRESULT, Interface, Ref, implement};

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Completion {
    done: SyncSender<()>,
    params: AUDIOCLIENT_ACTIVATION_PARAMS,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        // The initiating MTA thread retrieves and owns the COM interface.
        // Completion after a timeout is harmless.
        let _ = self.done.try_send(());
        Ok(())
    }
}

fn exclusion() -> AUDIOCLIENT_ACTIVATION_PARAMS {
    AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    }
}

pub(super) fn loopback() -> Result<IAudioClient> {
    let (done, wait) = mpsc::sync_channel(1);
    let completion = ComObject::new(Completion {
        done,
        params: exclusion(),
    });
    // VT_BLOB borrows the parameters stored in the reference-counted handler.
    // PropVariantClear must never attempt to free that borrowed memory.
    let params = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&raw const completion.params).cast_mut().cast(),
                    },
                },
                ..Default::default()
            }),
        },
    });
    // SAFETY: Windows reads the blob as activation input and retains the
    // agile handler through completion. Both out parameters are initialized.
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*params),
            completion.as_interface::<IActivateAudioInterfaceCompletionHandler>(),
        )?;
        wait.recv_timeout(Duration::from_secs(10))
            .context("waiting for Windows process loopback activation")?;
        let mut result = HRESULT::default();
        let mut interface = None;
        operation.GetActivateResult(&mut result, &mut interface)?;
        result.ok()?;
        Ok(interface
            .context("Windows returned no loopback interface")?
            .cast()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_loopback_excludes_this_process_and_its_children() {
        let params = exclusion();
        assert_eq!(
            params.ActivationType,
            AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK
        );
        // SAFETY: exclusion initializes the process loopback union member.
        let target = unsafe { params.Anonymous.ProcessLoopbackParams };
        assert_eq!(target.TargetProcessId, std::process::id());
        assert_eq!(
            target.ProcessLoopbackMode,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
        );
    }
}
