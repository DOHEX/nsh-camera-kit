use std::future::ready;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::discovery::{DiscoveredV4l2Device, discover_v4l2_devices};
use super::hotplug::HotplugWatcher;
use super::stream::V4l2Stream;
use crate::backend::{BackendFuture, BackendSubscription, DevicesObserver};
use crate::error::{CameraError, CameraErrorKind};
use crate::linux::provider::{
    LinuxCaptureProvider, LinuxCaptureStream, LinuxStreamCallbacks, LinuxStreamRequest,
};
use crate::types::{Authorization, CameraDevice};

static NEXT_OBSERVER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct V4l2State {
    initialized: bool,
    discovered: Vec<DiscoveredV4l2Device>,
    all_permission_denied: bool,
    observers: Vec<(u64, DevicesObserver)>,
}

pub(crate) struct V4l2CaptureProvider {
    state: Mutex<V4l2State>,
    refresh_lock: Mutex<()>,
    hotplug: OnceLock<Option<HotplugWatcher>>,
}

impl V4l2CaptureProvider {
    pub(crate) fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<V4l2CaptureProvider>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                let provider = Arc::new(Self {
                    state: Mutex::new(V4l2State::default()),
                    refresh_lock: Mutex::new(()),
                    hotplug: OnceLock::new(),
                });
                provider.ensure_hotplug();
                provider
            })
            .clone()
    }

    fn lock(&self) -> MutexGuard<'_, V4l2State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ensure_hotplug(self: &Arc<Self>) {
        let _ = self.hotplug.get_or_init(|| {
            let weak = Arc::downgrade(self);
            match HotplugWatcher::start(move || {
                if let Some(provider) = weak.upgrade() {
                    let _ = provider.refresh();
                }
            }) {
                Ok(watcher) => Some(watcher),
                Err(error) => {
                    log::warn!("nsh-camera-kit: Linux V4L2 hotplug watcher did not start: {error}");
                    None
                }
            }
        });
    }

    pub(crate) fn refresh(&self) -> Vec<CameraDevice> {
        let _refresh_guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let snapshot = discover_v4l2_devices();
        let next_devices: Vec<CameraDevice> = snapshot
            .devices
            .iter()
            .map(|entry| entry.device.clone())
            .collect();
        let notified = {
            let mut state = self.lock();
            let was_initialized = state.initialized;
            state.initialized = true;
            let prev_devices: Vec<&CameraDevice> =
                state.discovered.iter().map(|entry| &entry.device).collect();
            let changed = was_initialized
                && (prev_devices.len() != next_devices.len()
                    || prev_devices
                        .iter()
                        .zip(&next_devices)
                        .any(|(prev, next)| *prev != next));
            state.discovered = snapshot.devices;
            state.all_permission_denied = snapshot.all_permission_denied;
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
        drop(_refresh_guard);
        for observer in notified {
            observer(next_devices.clone());
        }
        next_devices
    }

    fn find_device(&self, device_id: &str) -> Option<DiscoveredV4l2Device> {
        let existing = self
            .lock()
            .discovered
            .iter()
            .find(|entry| entry.device.id == device_id)
            .cloned();
        if existing.is_some() {
            return existing;
        }
        let _ = self.refresh();
        self.lock()
            .discovered
            .iter()
            .find(|entry| entry.device.id == device_id)
            .cloned()
    }
}

impl LinuxCaptureProvider for V4l2CaptureProvider {
    fn available(&self) -> bool {
        let _ = self.refresh();
        let state = self.lock();
        !state.discovered.is_empty() || state.all_permission_denied
    }

    fn devices(&self) -> Vec<CameraDevice> {
        self.refresh()
    }

    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
        let id = NEXT_OBSERVER_ID.fetch_add(1, Ordering::Relaxed);
        self.lock().observers.push((id, observer));
        let provider = Self::shared();
        BackendSubscription::new(move || {
            provider
                .lock()
                .observers
                .retain(|(entry_id, _)| *entry_id != id);
        })
    }

    fn authorization(&self) -> Authorization {
        let _ = self.refresh();
        if self.lock().all_permission_denied {
            Authorization::Denied
        } else {
            Authorization::Granted
        }
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(self.authorization()))
    }

    fn open_stream(
        &self,
        request: LinuxStreamRequest,
        callbacks: LinuxStreamCallbacks,
    ) -> Result<Box<dyn LinuxCaptureStream>, CameraError> {
        let discovered = self.find_device(&request.device_id).ok_or_else(|| {
            CameraError::new(
                CameraErrorKind::DeviceNotFound,
                format!("V4L2 camera device `{}` was not found", request.device_id),
            )
        })?;
        let refresher = Self::shared();
        let on_unplugged: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = refresher.refresh();
        });
        let stream = V4l2Stream::open(&discovered, request, callbacks, on_unplugged)?;
        Ok(Box::new(stream))
    }
}
