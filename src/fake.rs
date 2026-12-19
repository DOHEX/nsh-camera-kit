use std::collections::VecDeque;
use std::fmt;
use std::future::{poll_fn, ready};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Poll, Waker};

use nsh_core::JsonValue;
use nsh_core::element::{EngineContext, EngineContextGuard, JsObject, from_json, to_json};
use nsh_core::fake::Fake;

use crate::backend::{
    BackendFuture, BackendId, BackendSessionEvent, BackendSubscription, CameraBackend,
    CaptureHandle, CaptureStartRequest, DevicesObserver, ScopedBackend, SessionEventObserver,
    install_global_backend,
};
use crate::error::{CameraError, CameraErrorKind};
use crate::types::{
    Authorization, CameraDevice, CameraFacing, CameraFormat, ExposureBiasRange, ExposureMode,
    FocusMode, InterruptionReason, Lens, NormalizedPoint, StabilizationMode, TorchMode,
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

/// Snapshot of an active hardware capture currently open on a [`FakeCamera`].
#[derive(Debug, Clone, PartialEq, JsObject)]
#[non_exhaustive]
pub struct FakeActiveCapture {
    /// Identifier of the bound [`CameraDevice`].
    pub device_id: String,
    /// Active hardware [`CameraFormat`].
    pub format: CameraFormat,
    /// Active capture frame rate in frames per second.
    pub fps: f64,
    /// Whether capture is currently in the warm paused state.
    pub paused: bool,
    /// Active hardware zoom factor applied to this capture.
    pub zoom: f64,
    /// Active hardware [`TorchMode`] applied to this capture.
    pub torch: TorchMode,
    /// Active normalized torch intensity level applied to this capture.
    pub torch_level: f64,
    /// Active exposure bias (EV) applied to this capture.
    pub exposure_bias: f64,
    /// Active [`FocusMode`] applied to this capture.
    pub focus_mode: FocusMode,
    /// Active [`ExposureMode`] applied to this capture.
    pub exposure_mode: ExposureMode,
    /// Active normalized focus point-of-interest applied to this capture.
    pub focus_point: Option<NormalizedPoint>,
    /// Active normalized exposure point-of-interest applied to this capture.
    pub exposure_point: Option<NormalizedPoint>,
    /// Effective [`StabilizationMode`] applied to this capture.
    pub stabilization: StabilizationMode,
}

struct ActiveCaptureEntry {
    id: u64,
    device_id: String,
    format: CameraFormat,
    fps: f64,
    paused: bool,
    zoom: f64,
    torch: TorchMode,
    torch_level: f64,
    exposure_bias: f64,
    focus_mode: FocusMode,
    exposure_mode: ExposureMode,
    focus_point: Option<NormalizedPoint>,
    exposure_point: Option<NormalizedPoint>,
    stabilization: StabilizationMode,
    observer: SessionEventObserver,
}

struct DeferredStartSlot {
    result: Option<Result<Arc<dyn CaptureHandle>, CameraError>>,
    waker: Option<Waker>,
}

struct DeferredStartEntry {
    request: CaptureStartRequest,
    observer: SessionEventObserver,
    slot: Arc<Mutex<DeferredStartSlot>>,
}

struct FakeCaptureHandle {
    id: u64,
    state: Arc<Mutex<FakeCameraState>>,
}

impl CaptureHandle for FakeCaptureHandle {
    fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.paused = paused;
        }
        Box::pin(ready(Ok(())))
    }

    fn reconfigure(
        &self,
        format: CameraFormat,
        fps: f64,
        stabilization: StabilizationMode,
    ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let supports_stab = state
            .active_captures
            .iter()
            .find(|entry| entry.id == self.id)
            .and_then(|entry| {
                state
                    .devices
                    .iter()
                    .find(|device| device.id == entry.device_id)
            })
            .is_some_and(|device| device.supports_stabilization);
        let effective = if supports_stab {
            stabilization
        } else {
            StabilizationMode::Off
        };
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.format = format;
            entry.fps = fps;
            entry.stabilization = effective;
        }
        Box::pin(ready(Ok(effective)))
    }

    fn effective_stabilization(&self) -> StabilizationMode {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .active_captures
            .iter()
            .find(|entry| entry.id == self.id)
            .map_or(StabilizationMode::Off, |entry| entry.stabilization)
    }

    fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.zoom = zoom;
        }
        Box::pin(ready(Ok(zoom)))
    }

    fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.torch = mode;
            entry.torch_level = match mode {
                TorchMode::Off => 0.0,
                TorchMode::On => 1.0,
            };
        }
        Box::pin(ready(Ok(())))
    }

    fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.torch_level = level;
            entry.torch = if level > 0.0 {
                TorchMode::On
            } else {
                TorchMode::Off
            };
        }
        Box::pin(ready(Ok(level)))
    }

    fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.exposure_bias = ev;
        }
        Box::pin(ready(Ok(ev)))
    }

    fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.focus_mode = mode;
            if mode == FocusMode::ContinuousAuto {
                entry.focus_point = None;
            }
        }
        Box::pin(ready(Ok(())))
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.exposure_mode = mode;
            if mode == ExposureMode::ContinuousAuto {
                entry.exposure_point = None;
            }
        }
        Box::pin(ready(Ok(())))
    }

    fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.focus_point = Some(point);
        }
        Box::pin(ready(Ok(())))
    }

    fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.exposure_point = Some(point);
        }
        Box::pin(ready(Ok(())))
    }

    fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
        self.stop_sync();
        Box::pin(ready(Ok(())))
    }

    fn stop_sync(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_captures.retain(|entry| entry.id != self.id);
    }
}

impl Drop for FakeCaptureHandle {
    fn drop(&mut self) {
        self.stop_sync();
    }
}

struct FakeCameraState {
    available: bool,
    devices: Vec<CameraDevice>,
    authorization: Authorization,
    request_authorization_outcome: Authorization,
    authorization_request_count: usize,
    start_error: Option<CameraError>,
    defer_starts: bool,
    next_observer_id: u64,
    observers: Vec<(u64, DevicesObserver)>,
    next_capture_id: u64,
    active_captures: Vec<ActiveCaptureEntry>,
    deferred_starts: VecDeque<DeferredStartEntry>,
}

impl Default for FakeCameraState {
    fn default() -> Self {
        Self {
            available: true,
            devices: FakeCamera::default_devices(),
            authorization: Authorization::NotDetermined,
            request_authorization_outcome: Authorization::Granted,
            authorization_request_count: 0,
            start_error: None,
            defer_starts: false,
            next_observer_id: 1,
            observers: Vec::new(),
            next_capture_id: 1,
            active_captures: Vec::new(),
            deferred_starts: VecDeque::new(),
        }
    }
}

impl FakeCameraState {
    fn snapshot_observers(&self) -> Vec<DevicesObserver> {
        self.observers
            .iter()
            .map(|(_, observer)| observer.clone())
            .collect()
    }

    fn open_capture_locked(
        &mut self,
        state_arc: &Arc<Mutex<FakeCameraState>>,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
    ) -> Result<Arc<dyn CaptureHandle>, CameraError> {
        if let Some(error) = self.start_error.clone() {
            return Err(error);
        }
        let supports_stab = self
            .devices
            .iter()
            .find(|device| device.id == request.device_id)
            .is_some_and(|device| device.supports_stabilization);
        let effective_stabilization = if supports_stab {
            request.stabilization
        } else {
            StabilizationMode::Off
        };
        let id = self.next_capture_id;
        self.next_capture_id = id.wrapping_add(1);
        self.active_captures.push(ActiveCaptureEntry {
            id,
            device_id: request.device_id,
            format: request.format,
            fps: request.fps,
            paused: false,
            zoom: 1.0,
            torch: TorchMode::Off,
            torch_level: 0.0,
            exposure_bias: 0.0,
            focus_mode: FocusMode::ContinuousAuto,
            exposure_mode: ExposureMode::ContinuousAuto,
            focus_point: None,
            exposure_point: None,
            stabilization: effective_stabilization,
            observer,
        });
        Ok(Arc::new(FakeCaptureHandle {
            id,
            state: state_arc.clone(),
        }))
    }
}

/// Test-controlled stand-in that drives [`crate::Camera`] discovery, hotplug, authorization,
/// and [`crate::CameraSession`] lifecycle in headless tests without camera hardware.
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

    fn lock_state(&self) -> MutexGuard<'_, FakeCameraState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mutate_devices(&self, mutate: impl FnOnce(&mut Vec<CameraDevice>) -> bool) -> bool {
        let notification = {
            let mut state = self.lock_state();
            if mutate(&mut state.devices) {
                Some((state.devices.clone(), state.snapshot_observers()))
            } else {
                None
            }
        };
        if let Some((snapshot, observers)) = notification {
            notify_observers(&observers, &snapshot);
            true
        } else {
            false
        }
    }

    fn reset_for_install(&self) {
        let cancelled = {
            let mut state = self.lock_state();
            let pending = std::mem::take(&mut state.deferred_starts);
            *state = FakeCameraState::default();
            pending
        };
        cancel_deferred_starts(cancelled);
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
        self.lock_state().available = available;
    }

    /// Returns whether this [`FakeCamera`] currently reports availability.
    pub fn is_available(&self) -> bool {
        self.lock_state().available
    }

    /// Replaces the exposed [`CameraDevice`] list and notifies all active device-change subscribers.
    pub fn set_devices(&self, devices: Vec<CameraDevice>) {
        self.mutate_devices(|current| {
            *current = devices;
            true
        });
    }

    /// Connects `device` (or updates an existing device with the same ID) and notifies active subscribers.
    pub fn plug_device(&self, device: CameraDevice) {
        self.mutate_devices(|current| {
            if let Some(existing) = current.iter_mut().find(|existing| existing.id == device.id) {
                *existing = device;
            } else {
                current.push(device);
            }
            true
        });
    }

    /// Disconnects the device with the given `id`, notifying active subscribers if one was removed.
    pub fn unplug_device(&self, id: &str) -> bool {
        self.mutate_devices(|current| {
            let before = current.len();
            current.retain(|device| device.id != id);
            current.len() != before
        })
    }

    /// Returns a snapshot of the currently configured [`CameraDevice`] list.
    pub fn devices(&self) -> Vec<CameraDevice> {
        self.lock_state().devices.clone()
    }

    /// Sets the current camera [`Authorization`] state without incrementing request counts.
    pub fn set_authorization(&self, authorization: Authorization) {
        self.lock_state().authorization = authorization;
    }

    /// Returns the current camera [`Authorization`] state.
    pub fn authorization(&self) -> Authorization {
        self.lock_state().authorization
    }

    /// Sets the [`Authorization`] state returned when requesting permission from [`Authorization::NotDetermined`].
    pub fn set_request_authorization_outcome(&self, outcome: Authorization) {
        self.lock_state().request_authorization_outcome = outcome;
    }

    /// Returns how many times [`crate::Camera::request_authorization`] has been invoked on this fake.
    pub fn authorization_request_count(&self) -> usize {
        self.lock_state().authorization_request_count
    }

    /// Injects or clears an error returned whenever a session attempts to start capture.
    pub fn set_start_error(&self, error: Option<CameraError>) {
        self.lock_state().start_error = error;
    }

    /// Controls whether subsequent capture starts remain pending until [`Self::complete_next_start`] is called.
    pub fn set_defer_starts(&self, defer: bool) {
        self.lock_state().defer_starts = defer;
    }

    /// Returns how many deferred capture starts are currently awaiting completion.
    pub fn pending_start_count(&self) -> usize {
        self.lock_state().deferred_starts.len()
    }

    /// Completes the oldest deferred capture start, returning `true` if one was pending.
    pub fn complete_next_start(&self) -> bool {
        let completion = {
            let mut state = self.lock_state();
            let Some(pending) = state.deferred_starts.pop_front() else {
                return false;
            };
            let result = state.open_capture_locked(&self.state, pending.request, pending.observer);
            (pending.slot, result)
        };
        let waker = {
            let mut slot = completion
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.result = Some(completion.1);
            slot.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    /// Injects an operating-system interruption event into all currently active captures.
    pub fn inject_interruption(&self, reason: InterruptionReason) {
        let observers: Vec<SessionEventObserver> = self
            .lock_state()
            .active_captures
            .iter()
            .map(|entry| entry.observer.clone())
            .collect();
        for observer in observers {
            observer(BackendSessionEvent::Interrupted { reason });
        }
    }

    /// Ends an operating-system interruption for all currently active captures.
    pub fn end_interruption(&self, reason: InterruptionReason) {
        let observers: Vec<SessionEventObserver> = self
            .lock_state()
            .active_captures
            .iter()
            .map(|entry| entry.observer.clone())
            .collect();
        for observer in observers {
            observer(BackendSessionEvent::InterruptionEnded { reason });
        }
    }

    /// Injects a runtime capture error for all active captures bound to `device_id`.
    pub fn inject_session_error(&self, device_id: &str, error: CameraError) {
        let observers: Vec<SessionEventObserver> = self
            .lock_state()
            .active_captures
            .iter()
            .filter(|entry| entry.device_id == device_id)
            .map(|entry| entry.observer.clone())
            .collect();
        for observer in observers {
            observer(BackendSessionEvent::Error(error.clone()));
        }
    }

    /// Returns snapshots of all captures currently open on this [`FakeCamera`].
    pub fn active_captures(&self) -> Vec<FakeActiveCapture> {
        self.lock_state()
            .active_captures
            .iter()
            .map(|entry| FakeActiveCapture {
                device_id: entry.device_id.clone(),
                format: entry.format,
                fps: entry.fps,
                paused: entry.paused,
                zoom: entry.zoom,
                torch: entry.torch,
                torch_level: entry.torch_level,
                exposure_bias: entry.exposure_bias,
                focus_mode: entry.focus_mode,
                exposure_mode: entry.exposure_mode,
                focus_point: entry.focus_point,
                exposure_point: entry.exposure_point,
                stabilization: entry.stabilization,
            })
            .collect()
    }

    /// Resets availability, devices, authorization state, injected errors, and capture state to defaults
    /// while keeping active hotplug subscriptions connected and notifying them if the device list changed.
    pub fn reset(&self) {
        let (notification, cancelled) = {
            let mut state = self.lock_state();
            let defaults = FakeCameraState::default();
            let devices_changed = state.devices != defaults.devices;
            let pending = std::mem::take(&mut state.deferred_starts);
            state.available = defaults.available;
            state.devices = defaults.devices;
            state.authorization = defaults.authorization;
            state.request_authorization_outcome = defaults.request_authorization_outcome;
            state.authorization_request_count = defaults.authorization_request_count;
            state.start_error = None;
            state.defer_starts = false;
            state.active_captures.clear();
            let notification =
                devices_changed.then(|| (state.devices.clone(), state.snapshot_observers()));
            (notification, pending)
        };
        cancel_deferred_starts(cancelled);
        if let Some((snapshot, observers)) = notification {
            notify_observers(&observers, &snapshot);
        }
    }
}

fn cancel_deferred_starts(pending: VecDeque<DeferredStartEntry>) {
    for entry in pending {
        let waker = {
            let mut slot = entry
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.result = Some(Err(CameraError::new(
                CameraErrorKind::Io,
                "fake camera reset while capture start was pending",
            )));
            slot.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

fn notify_observers(observers: &[DevicesObserver], devices: &[CameraDevice]) {
    for observer in observers {
        observer(devices.to_vec());
    }
}

impl CameraBackend for FakeCamera {
    fn backend_id(&self) -> BackendId {
        BackendId::new(Arc::as_ptr(&self.state) as usize)
    }

    fn available(&self) -> BackendFuture<bool> {
        Box::pin(ready(self.is_available()))
    }

    fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
        Box::pin(ready(self.devices()))
    }

    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
        let id = {
            let mut state = self.lock_state();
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
            let mut state = self.lock_state();
            state.authorization_request_count += 1;
            if state.authorization == Authorization::NotDetermined {
                state.authorization = state.request_authorization_outcome;
            }
            state.authorization
        };
        Box::pin(ready(next))
    }

    fn start_capture(
        &self,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        let deferred = {
            let mut state = self.lock_state();
            if state.defer_starts {
                let slot = Arc::new(Mutex::new(DeferredStartSlot {
                    result: None,
                    waker: None,
                }));
                state.deferred_starts.push_back(DeferredStartEntry {
                    request,
                    observer,
                    slot: slot.clone(),
                });
                Some(slot)
            } else {
                let result = state.open_capture_locked(&self.state, request, observer);
                return Box::pin(ready(result));
            }
        };
        let slot = deferred.expect("deferred start slot created");
        Box::pin(async move {
            poll_fn(|cx| {
                let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(result) = guard.result.take() {
                    return Poll::Ready(result);
                }
                guard.waker = Some(cx.waker().clone());
                Poll::Pending
            })
            .await
        })
    }
}

#[derive(Debug, Clone, JsObject)]
struct FakeErrorInput {
    kind: CameraErrorKind,
    message: String,
}

impl From<FakeErrorInput> for CameraError {
    fn from(input: FakeErrorInput) -> Self {
        CameraError::new(input.kind, input.message)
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
        let _lock = install_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.camera.reset_for_install();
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
            "setStartError" => {
                expect_arg_count(method, args, 1)?;
                let error = if args[0].is_null() {
                    None
                } else {
                    Some(
                        from_json::<FakeErrorInput>(&args[0])
                            .map(CameraError::from)
                            .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?,
                    )
                };
                self.camera.set_start_error(error);
                Ok(JsonValue::Null)
            }
            "setDeferStarts" => {
                expect_arg_count(method, args, 1)?;
                let defer = args[0]
                    .as_bool()
                    .ok_or_else(|| format!("{FAKE_NAME}.{method}: expected boolean argument"))?;
                self.camera.set_defer_starts(defer);
                Ok(JsonValue::Null)
            }
            "pendingStartCount" => {
                expect_arg_count(method, args, 0)?;
                Ok(JsonValue::from(self.camera.pending_start_count() as u64))
            }
            "completeNextStart" => {
                expect_arg_count(method, args, 0)?;
                Ok(JsonValue::Bool(self.camera.complete_next_start()))
            }
            "injectInterruption" => {
                expect_arg_count(method, args, 1)?;
                let reason = from_json::<InterruptionReason>(&args[0])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.inject_interruption(reason);
                Ok(JsonValue::Null)
            }
            "endInterruption" => {
                expect_arg_count(method, args, 1)?;
                let reason = from_json::<InterruptionReason>(&args[0])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.end_interruption(reason);
                Ok(JsonValue::Null)
            }
            "injectSessionError" => {
                expect_arg_count(method, args, 2)?;
                let device_id = args[0]
                    .as_str()
                    .ok_or_else(|| format!("{FAKE_NAME}.{method}: expected string device id"))?;
                let error = from_json::<FakeErrorInput>(&args[1])
                    .map(CameraError::from)
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.inject_session_error(device_id, error);
                Ok(JsonValue::Null)
            }
            "activeCaptures" => {
                expect_arg_count(method, args, 0)?;
                to_json(&self.camera.active_captures())
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))
            }
            _ => Err(format!("{FAKE_NAME}: unknown method `{method}`")),
        }
    }
}

pub(crate) fn registered_fake() -> Arc<dyn Fake> {
    Arc::new(RegisteredFake::new())
}
