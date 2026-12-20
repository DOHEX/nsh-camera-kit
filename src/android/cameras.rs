use std::collections::HashSet;
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use ndk_sys as sys;

use super::device::{DeviceProfile, Discovered, discover};
use super::ndk::{CameraManager, camera_status};
use crate::backend::{BackendSubscription, DevicesObserver};
use crate::error::CameraError;
use crate::types::CameraDevice;

type AvailableCallback = Arc<dyn Fn() + Send + Sync>;

static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);

struct Waiter {
    id: u64,
    camera_id: String,
    callback: AvailableCallback,
}

#[derive(Default)]
struct CamerasState {
    devices: Vec<Discovered>,
    observers: Vec<(u64, DevicesObserver)>,
    unavailable: HashSet<String>,
    waiters: Vec<Waiter>,
}

pub(crate) struct Cameras {
    manager: CameraManager,
    state: Mutex<CamerasState>,
}

impl Cameras {
    pub(crate) fn shared() -> Result<&'static Cameras, CameraError> {
        static SHARED: OnceLock<Result<&'static Cameras, CameraError>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                let cameras: &'static Cameras = Box::leak(Box::new(Cameras {
                    manager: CameraManager::new()?,
                    state: Mutex::new(CamerasState::default()),
                }));
                cameras.refresh();
                if let Err(error) = cameras.listen() {
                    log::warn!("nsh-camera-kit: camera hotplug is not observed: {error}");
                }
                Ok(cameras)
            })
            .clone()
    }

    fn lock(&self) -> MutexGuard<'_, CamerasState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn listen(&'static self) -> Result<(), CameraError> {
        let callbacks = Box::leak(Box::new(sys::ACameraManager_AvailabilityCallbacks {
            context: ptr::from_ref(self).cast_mut().cast::<c_void>(),
            onCameraAvailable: Some(camera_available),
            onCameraUnavailable: Some(camera_unavailable),
        }));
        // SAFETY: the manager and the leaked callbacks, whose context is this leaked `Cameras`,
        // live for the process.
        camera_status(
            unsafe {
                sys::ACameraManager_registerAvailabilityCallback(self.manager.as_ptr(), callbacks)
            },
            "ACameraManager_registerAvailabilityCallback",
        )
    }

    pub(crate) fn manager(&self) -> &CameraManager {
        &self.manager
    }

    pub(crate) fn refresh(&self) -> Vec<CameraDevice> {
        let discovered = match discover(&self.manager) {
            Ok(discovered) => discovered,
            Err(error) => {
                log::warn!("nsh-camera-kit: the camera list was not read: {error}");
                return self.devices();
            }
        };
        let devices: Vec<CameraDevice> = discovered
            .iter()
            .map(|found| found.device.clone())
            .collect();
        let notified = {
            let mut state = self.lock();
            let changed = state.devices.len() != discovered.len()
                || state
                    .devices
                    .iter()
                    .zip(&discovered)
                    .any(|(known, found)| known.device != found.device);
            state.devices = discovered;
            if changed {
                state
                    .observers
                    .iter()
                    .map(|(_, observer)| observer.clone())
                    .collect()
            } else {
                Vec::new()
            }
        };
        for observer in notified {
            observer(devices.clone());
        }
        devices
    }

    pub(crate) fn devices(&self) -> Vec<CameraDevice> {
        self.lock()
            .devices
            .iter()
            .map(|found| found.device.clone())
            .collect()
    }

    pub(crate) fn profile(&self, camera_id: &str) -> Option<Arc<DeviceProfile>> {
        let known = |state: &CamerasState| {
            state
                .devices
                .iter()
                .find(|found| found.device.id == camera_id)
                .map(|found| found.profile.clone())
        };
        if let Some(profile) = known(&self.lock()) {
            return Some(profile);
        }
        self.refresh();
        known(&self.lock())
    }

    pub(crate) fn is_available(&self, camera_id: &str) -> bool {
        !self.lock().unavailable.contains(camera_id)
    }

    pub(crate) fn subscribe(&'static self, observer: DevicesObserver) -> BackendSubscription {
        let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
        self.lock().observers.push((id, observer));
        BackendSubscription::new(move || self.lock().observers.retain(|(entry, _)| *entry != id))
    }

    pub(crate) fn when_available(
        &'static self,
        camera_id: &str,
        callback: impl Fn() + Send + Sync + 'static,
    ) -> BackendSubscription {
        let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
        self.lock().waiters.push(Waiter {
            id,
            camera_id: camera_id.to_owned(),
            callback: Arc::new(callback),
        });
        BackendSubscription::new(move || self.lock().waiters.retain(|waiter| waiter.id != id))
    }

    fn availability_changed(&self, camera_id: String, available: bool) {
        let waiting: Vec<AvailableCallback> = {
            let mut state = self.lock();
            if available {
                state.unavailable.remove(&camera_id);
                state
                    .waiters
                    .iter()
                    .filter(|waiter| waiter.camera_id == camera_id)
                    .map(|waiter| waiter.callback.clone())
                    .collect()
            } else {
                state.unavailable.insert(camera_id);
                Vec::new()
            }
        };
        self.refresh();
        for callback in waiting {
            callback();
        }
    }
}

/// # Safety
///
/// `context` is the leaked `Cameras` that `Cameras::listen` registered, and `camera_id` is
/// null or a NUL-terminated string that lives for the callback.
unsafe fn availability(context: *mut c_void, camera_id: *const c_char, available: bool) {
    if context.is_null() || camera_id.is_null() {
        return;
    }
    // SAFETY: guaranteed by the caller.
    let cameras = unsafe { &*context.cast::<Cameras>() };
    // SAFETY: guaranteed by the caller.
    let camera_id = unsafe { CStr::from_ptr(camera_id) }
        .to_string_lossy()
        .into_owned();
    let delivered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cameras.availability_changed(camera_id, available);
    }));
    if delivered.is_err() {
        log::error!("nsh-camera-kit: the camera availability listener panicked");
    }
}

unsafe extern "C" fn camera_available(context: *mut c_void, camera_id: *const c_char) {
    // SAFETY: the NDK passes back the context `Cameras::listen` registered and a camera id
    // that lives for the callback.
    unsafe { availability(context, camera_id, true) };
}

unsafe extern "C" fn camera_unavailable(context: *mut c_void, camera_id: *const c_char) {
    // SAFETY: as above.
    unsafe { availability(context, camera_id, false) };
}
