use std::collections::VecDeque;
use std::fmt;
use std::future::{poll_fn, ready};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Poll, Waker};
use std::time::Duration;

use nsh_core::JsonValue;
use nsh_core::element::{EngineContext, EngineContextGuard, JsObject, from_json, to_json};
use nsh_core::fake::Fake;

use crate::backend::{
    AttachedPreviews, BackendFuture, BackendId, BackendSessionEvent, BackendSubscription,
    CameraBackend, CaptureHandle, CaptureStartRequest, DevicesObserver, FrameSink,
    PreferredPixelFormat, ScopedBackend, SessionEventObserver, install_global_backend,
};
use crate::error::{CameraError, CameraErrorKind};
use crate::frame::{ColorRange, Frame, PixelFormat, PixelFormatKind, Plane, Rotation};
use crate::geometry::CameraViewFit;
use crate::types::{
    Authorization, CameraControlsEvent, CameraDevice, CameraFacing, CameraFormat,
    ExposureBiasRange, ExposureMode, FocusMode, InterruptionReason, Lens, NormalizedPoint,
    StabilizationMode, TorchMode,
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
    #[prop(nullable)]
    pub focus_point: Option<NormalizedPoint>,
    /// Active normalized exposure point-of-interest applied to this capture.
    #[prop(nullable)]
    pub exposure_point: Option<NormalizedPoint>,
    /// Effective [`StabilizationMode`] applied to this capture.
    pub stabilization: StabilizationMode,
    /// Pixel layout the session's Frame Consumers asked this capture to deliver.
    #[prop(nullable)]
    pub pixel_format: Option<PixelFormatKind>,
}

/// Snapshot of a `CameraView` preview surface attached to an active [`FakeCamera`] capture.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
#[non_exhaustive]
pub struct FakeAttachedPreview {
    /// Stable identifier of the attached `CameraView` instance.
    pub view_id: u64,
    /// Identifier of the bound [`CameraDevice`].
    pub device_id: String,
    /// Configured [`CameraViewFit`] of this preview view.
    pub fit: CameraViewFit,
    /// Effective horizontal mirroring applied to this preview view.
    pub mirrored: bool,
    /// Whether this view currently holds active preview handoff priority on the capture.
    pub active: bool,
}

struct ActiveCaptureEntry {
    id: u64,
    device_id: String,
    format: CameraFormat,
    fps: f64,
    paused: bool,
    controls: CameraControlsEvent,
    pixel_format: Arc<PreferredPixelFormat>,
    previews: Arc<AttachedPreviews>,
    rotation: Rotation,
    observer: SessionEventObserver,
    frames: FrameSink,
}

struct DeferredSlot<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

type SharedSlot<T> = Arc<Mutex<DeferredSlot<T>>>;

fn deferred_slot<T>() -> SharedSlot<T> {
    Arc::new(Mutex::new(DeferredSlot {
        result: None,
        waker: None,
    }))
}

fn fulfill<T>(slot: &SharedSlot<T>, value: T) {
    let waker = {
        let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.result = Some(value);
        slot.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

async fn settle<T>(slot: SharedSlot<T>) -> T {
    poll_fn(|cx| {
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(result) = guard.result.take() {
            return Poll::Ready(result);
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    })
    .await
}

struct DeferredStartEntry {
    request: CaptureStartRequest,
    observer: SessionEventObserver,
    frames: FrameSink,
    slot: SharedSlot<Result<Arc<dyn CaptureHandle>, CameraError>>,
}

struct DeferredPauseChange {
    capture_id: u64,
    paused: bool,
    slot: SharedSlot<Result<(), CameraError>>,
}

struct PendingWork {
    starts: VecDeque<DeferredStartEntry>,
    pause_changes: VecDeque<DeferredPauseChange>,
}

impl PendingWork {
    fn take_from(state: &mut FakeCameraState) -> Self {
        Self {
            starts: std::mem::take(&mut state.deferred_starts),
            pause_changes: std::mem::take(&mut state.deferred_pause_changes),
        }
    }

    fn cancel(self) {
        for entry in self.starts {
            fulfill(
                &entry.slot,
                Err(CameraError::new(
                    CameraErrorKind::Io,
                    "fake camera reset while capture start was pending",
                )),
            );
        }
        for change in self.pause_changes {
            fulfill(
                &change.slot,
                Err(CameraError::new(
                    CameraErrorKind::Io,
                    "fake camera reset while a pause change was pending",
                )),
            );
        }
    }
}

struct FakeCaptureHandle {
    id: u64,
    state: Arc<Mutex<FakeCameraState>>,
}

impl FakeCaptureHandle {
    fn with_entry_mut(&self, update: impl FnOnce(&mut ActiveCaptureEntry)) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            update(entry);
        }
    }
}

impl CaptureHandle for FakeCaptureHandle {
    fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
        let slot = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.defer_pause_changes {
                state.apply_pause_change(self.id, paused);
                return Box::pin(ready(Ok(())));
            }
            let slot = deferred_slot();
            state.deferred_pause_changes.push_back(DeferredPauseChange {
                capture_id: self.id,
                paused,
                slot: slot.clone(),
            });
            slot
        };
        Box::pin(settle(slot))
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
        let device_id = state
            .active_captures
            .iter()
            .find(|entry| entry.id == self.id)
            .map(|entry| entry.device_id.clone());
        let effective = device_id.as_deref().map_or(StabilizationMode::Off, |id| {
            state.effective_stabilization_for(id, stabilization)
        });
        if let Some(entry) = state
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.format = format;
            entry.fps = fps;
            entry.controls.stabilization = effective;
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
            .map_or(StabilizationMode::Off, |entry| entry.controls.stabilization)
    }

    fn preview_rotation(&self) -> Rotation {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .active_captures
            .iter()
            .find(|entry| entry.id == self.id)
            .map_or(state.preview_rotation, |entry| entry.rotation)
    }

    fn on_previews_changed(&self) {}

    fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.with_entry_mut(|entry| entry.controls.zoom = zoom);
        Box::pin(ready(Ok(zoom)))
    }

    fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
        self.with_entry_mut(|entry| entry.controls.set_torch_state(mode));
        Box::pin(ready(Ok(())))
    }

    fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.with_entry_mut(|entry| entry.controls.set_torch_level_state(level));
        Box::pin(ready(Ok(level)))
    }

    fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.with_entry_mut(|entry| entry.controls.exposure_bias = ev);
        Box::pin(ready(Ok(ev)))
    }

    fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
        self.with_entry_mut(|entry| entry.controls.set_focus_mode_state(mode));
        Box::pin(ready(Ok(())))
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
        self.with_entry_mut(|entry| entry.controls.set_exposure_mode_state(mode));
        Box::pin(ready(Ok(())))
    }

    fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        self.with_entry_mut(|entry| entry.controls.focus_point = Some(point));
        Box::pin(ready(Ok(())))
    }

    fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        self.with_entry_mut(|entry| entry.controls.exposure_point = Some(point));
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
    capture_start_count: usize,
    preview_rotation: Rotation,
    start_error: Option<CameraError>,
    defer_starts: bool,
    defer_pause_changes: bool,
    next_observer_id: u64,
    observers: Vec<(u64, DevicesObserver)>,
    next_capture_id: u64,
    active_captures: Vec<ActiveCaptureEntry>,
    deferred_starts: VecDeque<DeferredStartEntry>,
    deferred_pause_changes: VecDeque<DeferredPauseChange>,
}

impl Default for FakeCameraState {
    fn default() -> Self {
        Self {
            available: true,
            devices: FakeCamera::default_devices(),
            authorization: Authorization::NotDetermined,
            request_authorization_outcome: Authorization::Granted,
            authorization_request_count: 0,
            capture_start_count: 0,
            preview_rotation: Rotation::Upright,
            start_error: None,
            defer_starts: false,
            defer_pause_changes: false,
            next_observer_id: 1,
            observers: Vec::new(),
            next_capture_id: 1,
            active_captures: Vec::new(),
            deferred_starts: VecDeque::new(),
            deferred_pause_changes: VecDeque::new(),
        }
    }
}

impl FakeCameraState {
    fn apply_pause_change(&mut self, capture_id: u64, paused: bool) {
        if let Some(entry) = self
            .active_captures
            .iter_mut()
            .find(|entry| entry.id == capture_id)
        {
            entry.paused = paused;
        }
    }

    fn snapshot_observers(&self) -> Vec<DevicesObserver> {
        self.observers
            .iter()
            .map(|(_, observer)| observer.clone())
            .collect()
    }

    fn effective_stabilization_for(
        &self,
        device_id: &str,
        requested: StabilizationMode,
    ) -> StabilizationMode {
        let supports_stab = self
            .devices
            .iter()
            .find(|device| device.id == device_id)
            .is_some_and(|device| device.supports_stabilization);
        if supports_stab {
            requested
        } else {
            StabilizationMode::Off
        }
    }

    fn open_capture_locked(
        &mut self,
        state_arc: &Arc<Mutex<FakeCameraState>>,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> Result<Arc<dyn CaptureHandle>, CameraError> {
        if let Some(error) = self.start_error.clone() {
            return Err(error);
        }
        let controls = CameraControlsEvent {
            stabilization: self
                .effective_stabilization_for(&request.device_id, request.stabilization),
            ..CameraControlsEvent::default()
        };
        let id = self.next_capture_id;
        self.next_capture_id = id.wrapping_add(1);
        self.capture_start_count += 1;
        let rotation = self.preview_rotation;
        self.active_captures.push(ActiveCaptureEntry {
            id,
            device_id: request.device_id,
            format: request.format,
            fps: request.fps,
            paused: request.paused,
            controls,
            pixel_format: request.pixel_format,
            previews: request.previews,
            rotation,
            observer,
            frames,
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
            let pending = PendingWork::take_from(&mut state);
            *state = FakeCameraState::default();
            pending
        };
        cancelled.cancel();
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
        let (slot, result) = {
            let mut state = self.lock_state();
            let Some(pending) = state.deferred_starts.pop_front() else {
                return false;
            };
            let result = state.open_capture_locked(
                &self.state,
                pending.request,
                pending.observer,
                pending.frames,
            );
            (pending.slot, result)
        };
        fulfill(&slot, result);
        true
    }

    /// Controls whether subsequent pause and resume requests from sessions stay pending until
    /// [`Self::complete_next_pause_change`] is called.
    pub fn set_defer_pause_changes(&self, defer: bool) {
        self.lock_state().defer_pause_changes = defer;
    }

    /// Returns how many deferred pause and resume requests are awaiting completion.
    pub fn pending_pause_change_count(&self) -> usize {
        self.lock_state().deferred_pause_changes.len()
    }

    /// Completes the oldest deferred pause or resume request with `result`, applying the change
    /// to its capture when `result` is `Ok`, and returns `true` if one was pending.
    pub fn complete_next_pause_change(&self, result: Result<(), CameraError>) -> bool {
        let slot = {
            let mut state = self.lock_state();
            let Some(change) = state.deferred_pause_changes.pop_front() else {
                return false;
            };
            if result.is_ok() {
                state.apply_pause_change(change.capture_id, change.paused);
            }
            change.slot
        };
        fulfill(&slot, result);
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

    /// Lends `frame` to every capture open on `device_id` as a platform backend does on its
    /// capture thread, invoking Frame Consumers synchronously before returning.
    ///
    /// Returns how many sessions lent the frame, which excludes sessions that are not
    /// [`crate::CameraSessionState::Running`].
    pub fn push_frame(&self, device_id: &str, frame: &Frame<'_>) -> usize {
        let sinks: Vec<FrameSink> = self
            .lock_state()
            .active_captures
            .iter()
            .filter(|entry| entry.device_id == device_id)
            .map(|entry| entry.frames.clone())
            .collect();
        sinks.iter().filter(|lend| lend(frame)).count()
    }

    /// Returns how many times hardware capture has been opened on this [`FakeCamera`].
    pub fn capture_start_count(&self) -> usize {
        self.lock_state().capture_start_count
    }

    /// Returns the preview [`Rotation`] currently reported by this [`FakeCamera`].
    pub fn preview_rotation(&self) -> Rotation {
        self.lock_state().preview_rotation
    }

    /// Updates the preview [`Rotation`] for future and currently active captures.
    pub fn set_preview_rotation(&self, rotation: Rotation) {
        let observers: Vec<SessionEventObserver> = {
            let mut state = self.lock_state();
            state.preview_rotation = rotation;
            state
                .active_captures
                .iter_mut()
                .map(|entry| {
                    entry.rotation = rotation;
                    entry.observer.clone()
                })
                .collect()
        };
        for observer in observers {
            observer(BackendSessionEvent::RotationChanged(rotation));
        }
    }

    /// Returns snapshots of all `CameraView` preview surfaces attached to currently active captures.
    pub fn attached_previews(&self) -> Vec<FakeAttachedPreview> {
        let captures: Vec<(String, Option<CameraFacing>, Arc<AttachedPreviews>)> = {
            let state = self.lock_state();
            state
                .active_captures
                .iter()
                .map(|entry| {
                    let facing = state
                        .devices
                        .iter()
                        .find(|device| device.id == entry.device_id)
                        .map(|device| device.facing);
                    (entry.device_id.clone(), facing, entry.previews.clone())
                })
                .collect()
        };
        let mut attached = Vec::new();
        for (device_id, facing, previews) in captures {
            let list = previews.snapshot();
            let active_id = list.last().map(|entry| entry.view_id);
            for entry in list {
                attached.push(FakeAttachedPreview {
                    view_id: entry.view_id.as_u64(),
                    device_id: device_id.clone(),
                    fit: entry.fit,
                    mirrored: entry.mirror.resolve(facing),
                    active: active_id == Some(entry.view_id),
                });
            }
        }
        attached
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
                zoom: entry.controls.zoom,
                torch: entry.controls.torch,
                torch_level: entry.controls.torch_level,
                exposure_bias: entry.controls.exposure_bias,
                focus_mode: entry.controls.focus_mode,
                exposure_mode: entry.controls.exposure_mode,
                focus_point: entry.controls.focus_point,
                exposure_point: entry.controls.exposure_point,
                stabilization: entry.controls.stabilization,
                pixel_format: entry.pixel_format.get(),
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
            let pending = PendingWork::take_from(&mut state);
            state.available = defaults.available;
            state.devices = defaults.devices;
            state.authorization = defaults.authorization;
            state.request_authorization_outcome = defaults.request_authorization_outcome;
            state.authorization_request_count = defaults.authorization_request_count;
            state.capture_start_count = 0;
            state.preview_rotation = Rotation::Upright;
            state.start_error = None;
            state.defer_starts = false;
            state.defer_pause_changes = false;
            state.active_captures.clear();
            let notification =
                devices_changed.then(|| (state.devices.clone(), state.snapshot_observers()));
            (notification, pending)
        };
        cancelled.cancel();
        if let Some((snapshot, observers)) = notification {
            notify_observers(&observers, &snapshot);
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
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        let slot = {
            let mut state = self.lock_state();
            if !state.defer_starts {
                let result = state.open_capture_locked(&self.state, request, observer, frames);
                return Box::pin(ready(result));
            }
            let slot = deferred_slot();
            state.deferred_starts.push_back(DeferredStartEntry {
                request,
                observer,
                frames,
                slot: slot.clone(),
            });
            slot
        };
        Box::pin(settle(slot))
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

#[derive(Debug, Clone, JsObject)]
struct FakePlaneInput {
    data: Vec<u8>,
    row_stride: usize,
    pixel_stride: usize,
}

impl FakePlaneInput {
    fn plane(&self) -> Plane<'_> {
        Plane::new(&self.data, self.row_stride, self.pixel_stride)
    }
}

#[derive(Debug, Clone, JsObject)]
struct FakeFrameInput {
    width: u32,
    height: u32,
    pixel_format: PixelFormatKind,
    planes: Vec<FakePlaneInput>,
    color_range: Option<ColorRange>,
    rotation: Option<Rotation>,
    timestamp_nanos: Option<u64>,
}

impl FakeFrameInput {
    fn frame(&self) -> Result<Frame<'_>, CameraError> {
        let pixels = match (self.pixel_format, self.planes.as_slice()) {
            (PixelFormatKind::Yuv420, [y, u, v]) => PixelFormat::Yuv420 {
                y: y.plane(),
                u: u.plane(),
                v: v.plane(),
            },
            (PixelFormatKind::Nv12, [y, uv]) => PixelFormat::Nv12 {
                y: y.plane(),
                uv: uv.plane(),
            },
            (PixelFormatKind::Bgra, [bgra]) => PixelFormat::Bgra(bgra.plane()),
            (PixelFormatKind::Yuy2, [packed]) => PixelFormat::Yuy2(packed.plane()),
            (pixel_format, planes) => {
                return Err(CameraError::new(
                    CameraErrorKind::InvalidArgument,
                    format!(
                        "{pixel_format:?} frames do not take {} plane(s)",
                        planes.len()
                    ),
                ));
            }
        };
        Ok(Frame::new(self.width, self.height, pixels)?
            .with_color_range(self.color_range.unwrap_or_default())
            .with_rotation(self.rotation.unwrap_or_default())
            .with_timestamp(Duration::from_nanos(self.timestamp_nanos.unwrap_or(0))))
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
            "pushFrame" => {
                expect_arg_count(method, args, 2)?;
                let device_id = args[0]
                    .as_str()
                    .ok_or_else(|| format!("{FAKE_NAME}.{method}: expected string device id"))?;
                let input = from_json::<FakeFrameInput>(&args[1])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                let frame = input
                    .frame()
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                Ok(JsonValue::from(
                    self.camera.push_frame(device_id, &frame) as u64
                ))
            }
            "activeCaptures" => {
                expect_arg_count(method, args, 0)?;
                to_json(&self.camera.active_captures())
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))
            }
            "captureStartCount" => {
                expect_arg_count(method, args, 0)?;
                Ok(JsonValue::from(self.camera.capture_start_count() as u64))
            }
            "attachedPreviews" => {
                expect_arg_count(method, args, 0)?;
                to_json(&self.camera.attached_previews())
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))
            }
            "setPreviewRotation" => {
                expect_arg_count(method, args, 1)?;
                let rotation = from_json::<Rotation>(&args[0])
                    .map_err(|error| format!("{FAKE_NAME}.{method}: {error}"))?;
                self.camera.set_preview_rotation(rotation);
                Ok(JsonValue::Null)
            }
            _ => Err(format!("{FAKE_NAME}: unknown method `{method}`")),
        }
    }
}

pub(crate) fn registered_fake() -> Arc<dyn Fake> {
    Arc::new(RegisteredFake::new())
}
