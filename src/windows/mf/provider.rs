use std::future::ready;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::discovery::{DiscoveredMfDevice, discover_mf_devices};
use super::hotplug::HotplugWatcher;
use super::privacy::query_camera_privacy;
use super::stream::MfStream;
use crate::backend::{BackendFuture, BackendSubscription, DevicesObserver};
use crate::error::{CameraError, CameraErrorKind};
use crate::types::{Authorization, CameraDevice};
use crate::windows::provider::{
    WindowsCaptureProvider, WindowsCaptureStream, WindowsStreamCallbacks, WindowsStreamRequest,
};

static NEXT_OBSERVER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct MfProviderState {
    discovered: Vec<DiscoveredMfDevice>,
    observers: Vec<(u64, DevicesObserver)>,
}

pub(crate) struct MfCaptureProvider {
    state: Mutex<MfProviderState>,
    hotplug: OnceLock<Option<HotplugWatcher>>,
}

impl MfCaptureProvider {
    pub(crate) fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<MfCaptureProvider>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                let provider = Arc::new(Self {
                    state: Mutex::new(MfProviderState::default()),
                    hotplug: OnceLock::new(),
                });
                let _ = provider.refresh();
                provider.ensure_hotplug();
                provider
            })
            .clone()
    }

    fn lock(&self) -> MutexGuard<'_, MfProviderState> {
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
                    log::warn!(
                        "nsh-camera-kit: Windows camera hotplug watcher did not start: {error}"
                    );
                    None
                }
            }
        });
    }

    pub(crate) fn refresh(&self) -> Vec<CameraDevice> {
        let cached = self.lock().discovered.clone();
        let next_entries = discover_mf_devices(&cached);
        let next_devices: Vec<CameraDevice> = next_entries
            .iter()
            .map(|entry| entry.device.clone())
            .collect();
        let notified = {
            let mut state = self.lock();
            let prev_devices: Vec<&CameraDevice> =
                state.discovered.iter().map(|entry| &entry.device).collect();
            let changed = prev_devices.len() != next_devices.len()
                || prev_devices
                    .iter()
                    .zip(&next_devices)
                    .any(|(prev, next)| *prev != next);
            state.discovered = next_entries;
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
            observer(next_devices.clone());
        }
        next_devices
    }

    fn find_device(&self, device_id: &str) -> Option<DiscoveredMfDevice> {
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

impl WindowsCaptureProvider for MfCaptureProvider {
    fn available(&self) -> bool {
        if matches!(
            query_camera_privacy(),
            Authorization::Denied | Authorization::Restricted
        ) {
            return true;
        }
        !self.refresh().is_empty()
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
        query_camera_privacy()
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(query_camera_privacy()))
    }

    fn open_stream(
        &self,
        request: WindowsStreamRequest,
        callbacks: WindowsStreamCallbacks,
    ) -> Result<Box<dyn WindowsCaptureStream>, CameraError> {
        match query_camera_privacy() {
            Authorization::Denied => {
                return Err(CameraError::new(
                    CameraErrorKind::Denied,
                    "Windows camera privacy settings deny camera access for desktop apps",
                ));
            }
            Authorization::Restricted => {
                return Err(CameraError::new(
                    CameraErrorKind::Denied,
                    "Windows camera access is restricted by system policy",
                ));
            }
            _ => {}
        }

        let discovered = self.find_device(&request.device_id).ok_or_else(|| {
            CameraError::new(
                CameraErrorKind::DeviceNotFound,
                format!(
                    "Media Foundation camera device `{}` was not found",
                    request.device_id
                ),
            )
        })?;
        let refresher = Self::shared();
        let on_unplugged: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = refresher.refresh();
        });
        let stream = MfStream::open(&discovered, request, callbacks, on_unplugged)?;
        Ok(Box::new(stream))
    }
}
