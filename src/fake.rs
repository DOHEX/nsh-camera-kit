use std::fmt;
use std::future::ready;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use nsh_core::JsonValue;
use nsh_core::element::{EngineContext, EngineContextGuard, from_json};
use nsh_core::fake::Fake;

use crate::backend::{
    BackendFuture, BackendSubscription, CameraBackend, DevicesObserver, ScopedBackend,
    install_global_backend,
};
use crate::types::{
    Authorization, CameraDevice, CameraFacing, CameraFormat, ExposureBiasRange, Lens,
};

/// NSH fake name registered by `nsh-camera-kit` for headless `nsh test` runs.
pub const FAKE_NAME: &str = "nsh-camera-kit/camera";

static INSTALL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn install_lock() -> &'static Mutex<()> {
    INSTALL_LOCK.get_or_init(|| Mutex::new(()))
}

/// Process-wide installation guard returned by [`FakeCamera::install`].
///
/// Restores the previously installed global camera backend when dropped.
#[must_use = "dropping a FakeCameraGuard uninstalls the global FakeCamera"]
pub struct FakeCameraGuard {
    previous: Option<Arc<dyn CameraBackend>>,
    _lock: MutexGuard<'static, ()>,
}

impl Drop for FakeCameraGuard {
    fn drop(&mut self) {
        install_global_backend(self.previous.take());
    }
}

impl fmt::Debug for FakeCameraGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeCameraGuard").finish_non_exhaustive()
    }
}

struct FakeCameraState {
    available: bool,
    devices: Vec<CameraDevice>,
    authorization: Authorization,
    request_authorization_outcome: Authorization,
    authorization_request_count: usize,
    next_observer_id: u64,
    observers: Vec<(u64, DevicesObserver)>,
}

impl Default for FakeCameraState {
    fn default() -> Self {
        Self {
            available: true,
            devices: FakeCamera::default_devices(),
            authorization: Authorization::NotDetermined,
            request_authorization_outcome: Authorization::Granted,
            authorization_request_count: 0,
            next_observer_id: 1,
            observers: Vec::new(),
        }
    }
}

/// Test-controlled stand-in that drives [`crate::Camera`] discovery, hotplug, and authorization
/// in headless tests without camera hardware.
#[derive(Clone)]
pub struct FakeCamera {
    state: Arc<Mutex<FakeCameraState>>,
}

impl Default for FakeCamera {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeCamera {
    /// Creates a [`FakeCamera`] initialized as available with realistic default back and front devices.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeCameraState::default())),
        }
    }

    /// Creates a [`FakeCamera`] initialized as available with an empty device list.
    pub fn empty() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeCameraState {
                devices: Vec::new(),
                ..FakeCameraState::default()
            })),
        }
    }

    /// Returns the default pair of fake back and front camera devices used by [`FakeCamera::new`].
    pub fn default_devices() -> Vec<CameraDevice> {
        vec![
            CameraDevice::new(
                "fake-back",
                "Fake Back Camera",
                CameraFacing::Back,
                Lens::Wide,
            )
            .with_default(true)
            .with_torch(true)
            .with_torch_level(true)
            .with_zoom_range(1.0, 8.0)
            .with_focus_point(true)
            .with_exposure_point(true)
            .with_exposure_bias_range(Some(ExposureBiasRange::new(-2.0, 2.0)))
            .with_stabilization(true)
            .with_formats(vec![
                CameraFormat::new(1920, 1080, 15.0, 30.0),
                CameraFormat::new(1280, 720, 15.0, 60.0),
            ]),
            CameraDevice::new(
                "fake-front",
                "Fake Front Camera",
                CameraFacing::Front,
                Lens::Wide,
            )
            .with_zoom_range(1.0, 2.0)
            .with_focus_point(false)
            .with_exposure_point(true)
            .with_exposure_bias_range(Some(ExposureBiasRange::new(-2.0, 2.0)))
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
        ]
    }

    /// Returns an [`EngineContext`] wired to this [`FakeCamera`] for isolated headless tests.
    pub fn engine_context(&self) -> EngineContext {
        self.attach_to(EngineContext::default())
    }

    /// Attaches this [`FakeCamera`] to an existing [`EngineContext`].
    pub fn attach_to(&self, context: EngineContext) -> EngineContext {
        let backend: Arc<dyn CameraBackend> = Arc::new(self.clone());
        context.with(ScopedBackend::new(backend))
    }

    /// Makes this [`FakeCamera`] active on the current thread until the returned guard drops.
    pub fn enter(&self) -> EngineContextGuard {
        self.engine_context().enter()
    }

    /// Installs this [`FakeCamera`] as the process-wide backend until the returned guard drops.
    pub fn install(&self) -> FakeCameraGuard {
        let lock = install_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = install_global_backend(Some(Arc::new(self.clone())));
        FakeCameraGuard {
            previous,
            _lock: lock,
        }
    }

    /// Sets whether [`crate::Camera::available`] resolves `true` on supported surfaces.
    pub fn set_available(&self, available: bool) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .available = available;
    }

    /// Returns whether this [`FakeCamera`] currently reports availability.
    pub fn is_available(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .available
    }

    /// Replaces the exposed [`CameraDevice`] list and notifies all active device-change subscribers.
    pub fn set_devices(&self, devices: Vec<CameraDevice>) {
        let (snapshot, observers) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.devices = devices;
            (
                state.devices.clone(),
                state
                    .observers
                    .iter()
                    .map(|(_, observer)| observer.clone())
                    .collect::<Vec<_>>(),
            )
        };
        notify_observers(&observers, &snapshot);
    }

    /// Connects `device` (or updates an existing device with the same ID) and notifies active subscribers.
    pub fn plug_device(&self, device: CameraDevice) {
        let (snapshot, observers) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = state
                .devices
                .iter_mut()
                .find(|existing| existing.id == device.id)
            {
                *existing = device;
            } else {
                state.devices.push(device);
            }
            (
                state.devices.clone(),
                state
                    .observers
                    .iter()
                    .map(|(_, observer)| observer.clone())
                    .collect::<Vec<_>>(),
            )
        };
        notify_observers(&observers, &snapshot);
    }

    /// Disconnects the device with the given `id`, notifying active subscribers if one was removed.
    pub fn unplug_device(&self, id: &str) -> bool {
        let removed = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before = state.devices.len();
            state.devices.retain(|device| device.id != id);
            if state.devices.len() == before {
                None
            } else {
                Some((
                    state.devices.clone(),
                    state
                        .observers
                        .iter()
                        .map(|(_, observer)| observer.clone())
                        .collect::<Vec<_>>(),
                ))
            }
        };
        if let Some((snapshot, observers)) = removed {
            notify_observers(&observers, &snapshot);
            true
        } else {
            false
        }
    }

    /// Returns a snapshot of the currently configured [`CameraDevice`] list.
    pub fn devices(&self) -> Vec<CameraDevice> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .devices
            .clone()
    }

    /// Sets the current camera [`Authorization`] state without incrementing request counts.
    pub fn set_authorization(&self, authorization: Authorization) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .authorization = authorization;
    }

    /// Returns the current camera [`Authorization`] state.
    pub fn authorization(&self) -> Authorization {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .authorization
    }

    /// Sets the [`Authorization`] state returned when requesting permission from [`Authorization::NotDetermined`].
    pub fn set_request_authorization_outcome(&self, outcome: Authorization) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .request_authorization_outcome = outcome;
    }

    /// Returns how many times [`crate::Camera::request_authorization`] has been invoked on this fake.
    pub fn authorization_request_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .authorization_request_count
    }

    /// Resets availability, devices, authorization state, and request counters to their defaults.
    pub fn reset(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.available = true;
        state.devices = Self::default_devices();
        state.authorization = Authorization::NotDetermined;
        state.request_authorization_outcome = Authorization::Granted;
        state.authorization_request_count = 0;
        state.observers.clear();
    }
}

fn notify_observers(observers: &[DevicesObserver], devices: &[CameraDevice]) {
    for observer in observers {
        observer(devices.to_vec());
    }
}

impl CameraBackend for FakeCamera {
    fn available(&self) -> BackendFuture<bool> {
        Box::pin(ready(self.is_available()))
    }

    fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
        Box::pin(ready(self.devices()))
    }

    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
        let id = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let id = state.next_observer_id;
            state.next_observer_id = id.wrapping_add(1);
            state.observers.push((id, observer));
            id
        };
        let state = Arc::downgrade(&self.state);
        BackendSubscription::new(move || {
            if let Some(state) = state.upgrade() {
                state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .observers
                    .retain(|(observer_id, _)| *observer_id != id);
            }
        })
    }

    fn authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(self.authorization()))
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        let next = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.authorization_request_count += 1;
            if state.authorization == Authorization::NotDetermined {
                state.authorization = state.request_authorization_outcome;
            }
            state.authorization
        };
        Box::pin(ready(next))
    }
}

struct RegisteredFake {
    camera: FakeCamera,
}

impl RegisteredFake {
    fn new() -> Self {
        Self {
            camera: FakeCamera::new(),
        }
    }
}

fn expect_arg_count(method: &str, args: &[JsonValue], expected: usize) -> Result<(), String> {
    if args.len() == expected {
        Ok(())
    } else {
        Err(format!(
            "{FAKE_NAME}.{method}: expected {expected} argument(s), got {}",
            args.len()
        ))
    }
}

impl Fake for RegisteredFake {
    fn install(&self) {
        self.camera.reset();
        install_global_backend(Some(Arc::new(self.camera.clone())));
    }

    fn call(&self, method: &str, args: &[JsonValue]) -> Result<JsonValue, String> {
        match method {
            "reset" => {
                expect_arg_count(method, args, 0)?;
                self.camera.reset();
                Ok(JsonValue::Null)
            }
            "setAvailable" => {
                expect_arg_count(method, args, 1)?;
                let available = args[0]
                    .as_bool()
                    .ok_or_else(|| format!("{FAKE_NAME}.{method}: expected boolean argument"))?;
                self.camera.set_available(available);
                Ok(JsonValue::Null)
            }
            "setDevices" => {
                expect_arg_count(method, args, 1)?;
                let devices = from_json::<Vec<CameraDevice>>(&args[0])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.set_devices(devices);
                Ok(JsonValue::Null)
            }
            "plugDevice" => {
                expect_arg_count(method, args, 1)?;
                let device = from_json::<CameraDevice>(&args[0])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.plug_device(device);
                Ok(JsonValue::Null)
            }
            "unplugDevice" => {
                expect_arg_count(method, args, 1)?;
                let id = args[0]
                    .as_str()
                    .ok_or_else(|| format!("{FAKE_NAME}.{method}: expected string device id"))?;
                Ok(JsonValue::Bool(self.camera.unplug_device(id)))
            }
            "setAuthorization" => {
                expect_arg_count(method, args, 1)?;
                let authorization = from_json::<Authorization>(&args[0])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.set_authorization(authorization);
                Ok(JsonValue::Null)
            }
            "setRequestAuthorizationOutcome" => {
                expect_arg_count(method, args, 1)?;
                let outcome = from_json::<Authorization>(&args[0])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.set_request_authorization_outcome(outcome);
                Ok(JsonValue::Null)
            }
            "authorizationRequestCount" => {
                expect_arg_count(method, args, 0)?;
                Ok(JsonValue::from(
                    self.camera.authorization_request_count() as u64
                ))
            }
            _ => Err(format!("{FAKE_NAME}: unknown method `{method}`")),
        }
    }
}

pub(crate) fn registered_fake() -> Arc<dyn Fake> {
    Arc::new(RegisteredFake::new())
}
