use std::sync::OnceLock;

use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaSource, MF_VERSION, MFSTARTUP_LITE, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

use crate::error::CameraError;
use crate::windows::mapping::map_mf_hresult;

pub(crate) struct ShutdownSourceGuard<'a> {
    source: &'a IMFMediaSource,
    armed: bool,
}

impl<'a> ShutdownSourceGuard<'a> {
    pub(crate) const fn new(source: &'a IMFMediaSource) -> Self {
        Self {
            source,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ShutdownSourceGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: Shuts down the `IMFMediaSource` when the guard leaves scope armed.
            unsafe {
                let _ = self.source.Shutdown();
            }
        }
    }
}

pub(crate) struct ComGuard {
    should_uninitialize: bool,
}

impl ComGuard {
    pub(crate) fn enter() -> Result<Self, CameraError> {
        // SAFETY: Initializes COM on the current thread as multithreaded; handles `RPC_E_CHANGED_MODE` without uninitializing foreign apartments.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninitialize: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninitialize: false,
            })
        } else {
            Err(CameraError::new(
                map_mf_hresult(hr.0),
                format!("COM initialization failed: 0x{:08x}", hr.0 as u32),
            ))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninitialize {
            // SAFETY: Balances the matching `CoInitializeEx` call that returned `S_OK` or `S_FALSE` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub(crate) fn ensure_mf_started() -> Result<(), CameraError> {
    static STARTED: OnceLock<Result<(), i32>> = OnceLock::new();
    let result = *STARTED.get_or_init(|| {
        // SAFETY: Starts the Media Foundation platform once for the process lifetime.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|err| err.code().0)
    });
    result.map_err(|hr| {
        CameraError::new(
            map_mf_hresult(hr),
            format!("Media Foundation startup failed: 0x{:08x}", hr as u32),
        )
    })
}

pub(crate) fn hresult_to_camera_error(err: &windows_core::Error, action: &str) -> CameraError {
    let hr = err.code().0;
    CameraError::new(
        map_mf_hresult(hr),
        format!("{action} failed (0x{:08x}): {err}", hr as u32),
    )
}
