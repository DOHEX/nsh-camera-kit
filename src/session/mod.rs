pub(crate) mod js;
mod lease;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use nsh_core::element::{EngineId, Owner, create_root, engine_id};
use nsh_core::platform::Lifecycle;
use nsh_core::prelude::{effect, lifecycle, spawn, untracked};

use self::lease::DeviceLease;
use crate::backend::{
    BackendSessionEvent, BackendSubscription, CameraBackend, CaptureHandle, CaptureStartRequest,
    SessionEventObserver, active_backend, is_surface_supported,
};
use crate::camera::CameraSubscription;
use crate::channel::{EventChannel, StopFlag};
use crate::error::{CameraError, CameraErrorKind};
use crate::format::{CameraSessionConfig, ResolvedCaptureConfig, select_camera_format};
use crate::types::{
    Authorization, CameraControlsEvent, CameraDevice, CameraErrorEvent, CameraFormat,
    CameraInterruptedEvent, CameraSessionEvent, CameraSessionState, CameraStateEvent, ExposureMode,
    FocusMode, InterruptionReason, NormalizedPoint, StabilizationMode, TorchMode,
};

pub(crate) type SessionObserver = Arc<dyn Fn(CameraSessionEvent) + Send + Sync>;
type DirectSessionListener = Rc<dyn Fn(CameraSessionEvent)>;

thread_local! {
    static DIRECT_SESSION_LISTENERS: RefCell<HashMap<u64, DirectSessionListener>> =
        RefCell::new(HashMap::new());
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_DIRECT_SESSION_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveInterruption {
    resume_state: CameraSessionState,
    from_background: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ControlSnapshot {
    zoom: f64,
    torch: TorchMode,
    torch_level: f64,
    exposure_bias: f64,
    focus_mode: FocusMode,
    exposure_mode: ExposureMode,
    focus_point: Option<NormalizedPoint>,
    exposure_point: Option<NormalizedPoint>,
    stabilization: StabilizationMode,
}

impl Default for ControlSnapshot {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            torch: TorchMode::Off,
            torch_level: 0.0,
            exposure_bias: 0.0,
            focus_mode: FocusMode::ContinuousAuto,
            exposure_mode: ExposureMode::ContinuousAuto,
            focus_point: None,
            exposure_point: None,
            stabilization: StabilizationMode::Off,
        }
    }
}

impl ControlSnapshot {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn to_event(self) -> CameraControlsEvent {
        CameraControlsEvent {
            zoom: self.zoom,
            torch: self.torch,
            torch_level: self.torch_level,
            exposure_bias: self.exposure_bias,
            focus_mode: self.focus_mode,
            exposure_mode: self.exposure_mode,
            focus_point: self.focus_point,
            exposure_point: self.exposure_point,
            stabilization: self.stabilization,
        }
    }

    fn clamp_for_device(&mut self, device: &CameraDevice) {
        let min_zoom = device.min_zoom.min(device.max_zoom);
        let max_zoom = device.min_zoom.max(device.max_zoom);
        if min_zoom.is_finite() && max_zoom.is_finite() {
            self.zoom = self.zoom.clamp(min_zoom, max_zoom);
        }
        if !device.has_torch {
            self.torch = TorchMode::Off;
            self.torch_level = 0.0;
        } else if !device.supports_torch_level {
            self.torch_level = match self.torch {
                TorchMode::Off => 0.0,
                TorchMode::On => 1.0,
            };
        }
        if !device.supports_focus_point {
            self.focus_point = None;
        }
        if !device.supports_exposure_point {
            self.exposure_point = None;
        }
        self.exposure_bias = match device.exposure_bias_range {
            Some(range) => {
                let low = range.min.min(range.max);
                let high = range.min.max(range.max);
                if low.is_finite() && high.is_finite() {
                    self.exposure_bias.clamp(low, high)
                } else {
                    0.0
                }
            }
            None => 0.0,
        };
        if !device.supports_stabilization {
            self.stabilization = StabilizationMode::Off;
        }
    }
}

struct DisposeOwnerGuard {
    owner: Owner,
    engine: EngineId,
}

impl Drop for DisposeOwnerGuard {
    fn drop(&mut self) {
        if engine_id() == Some(self.engine) {
            self.owner.dispose();
        }
    }
}

struct SessionData {
    config: CameraSessionConfig,
    state: CameraSessionState,
    generation: u64,
    active: Option<ResolvedCaptureConfig>,
    watched_device_id: Option<String>,
    controls: ControlSnapshot,
    capture: Option<Arc<dyn CaptureHandle>>,
    lease: Option<DeviceLease>,
    device_subscription: Option<BackendSubscription>,
    interruption: Option<ActiveInterruption>,
    lifecycle_watcher: Option<(EngineId, Arc<StopFlag>)>,
    next_observer_id: u64,
    observers: Vec<(u64, SessionObserver)>,
}

impl SessionData {
    fn new(config: CameraSessionConfig) -> Self {
        Self {
            config,
            state: CameraSessionState::Idle,
            generation: 0,
            active: None,
            watched_device_id: None,
            controls: ControlSnapshot::default(),
            capture: None,
            lease: None,
            device_subscription: None,
            interruption: None,
            lifecycle_watcher: None,
            next_observer_id: 1,
            observers: Vec::new(),
        }
    }

    fn snapshot_observers(&self) -> Vec<SessionObserver> {
        self.observers
            .iter()
            .map(|(_, observer)| observer.clone())
            .collect()
    }

    fn clear_active_hardware(&mut self) -> ReleasedHardware {
        self.active = None;
        self.watched_device_id = None;
        self.interruption = None;
        self.controls.reset();
        ReleasedHardware {
            capture: self.capture.take(),
            lease: self.lease.take(),
            device_subscription: self.device_subscription.take(),
        }
    }
}

struct ReleasedHardware {
    capture: Option<Arc<dyn CaptureHandle>>,
    lease: Option<DeviceLease>,
    device_subscription: Option<BackendSubscription>,
}

impl ReleasedHardware {
    fn release_sync(self) {
        if let Some(sub) = self.device_subscription {
            sub.cancel();
        }
        if let Some(capture) = self.capture {
            capture.stop_sync();
        }
        drop(self.lease);
    }

    async fn release_async(self) {
        if let Some(sub) = self.device_subscription {
            sub.cancel();
        }
        if let Some(capture) = self.capture {
            let _ = capture.stop().await;
        }
        drop(self.lease);
    }
}

struct CloseTransition {
    state_event: CameraStateEvent,
    released: ReleasedHardware,
    watcher: Option<Arc<StopFlag>>,
    observers: Vec<SessionObserver>,
}

pub(crate) struct SessionInner {
    session_id: u64,
    data: Mutex<SessionData>,
}

impl SessionInner {
    fn lock_data(&self) -> MutexGuard<'_, SessionData> {
        self.data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn add_observer(&self, observer: SessionObserver) -> u64 {
        let mut data = self.lock_data();
        let id = data.next_observer_id;
        data.next_observer_id = id.wrapping_add(1);
        data.observers.push((id, observer));
        id
    }

    fn remove_observer(&self, id: u64) {
        let mut data = self.lock_data();
        data.observers.retain(|(entry_id, _)| *entry_id != id);
    }

    fn begin_close(&self) -> Option<CloseTransition> {
        let mut data = self.lock_data();
        if data.state == CameraSessionState::Closed {
            return None;
        }
        let previous = data.state;
        data.generation = data.generation.wrapping_add(1);
        data.state = CameraSessionState::Closed;
        let released = data.clear_active_hardware();
        let watcher = data.lifecycle_watcher.take().map(|(_, flag)| flag);
        let observers = data.snapshot_observers();
        Some(CloseTransition {
            state_event: CameraStateEvent::new(previous, CameraSessionState::Closed),
            released,
            watcher,
            observers,
        })
    }

    pub(crate) fn close_sync(&self) {
        let Some(transition) = self.begin_close() else {
            return;
        };
        if let Some(flag) = transition.watcher {
            flag.notify();
        }
        transition.released.release_sync();
        emit_to(
            &transition.observers,
            CameraSessionEvent::State(transition.state_event),
        );
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        let (released, watcher) = {
            let mut data = self.lock_data();
            data.generation = data.generation.wrapping_add(1);
            data.state = CameraSessionState::Closed;
            data.observers.clear();
            let watcher = data.lifecycle_watcher.take().map(|(_, flag)| flag);
            (data.clear_active_hardware(), watcher)
        };
        if let Some(flag) = watcher {
            flag.notify();
        }
        released.release_sync();
    }
}

fn emit_to(observers: &[SessionObserver], event: CameraSessionEvent) {
    for observer in observers {
        observer(event.clone());
    }
}

fn closed_error() -> CameraError {
    CameraError::new(CameraErrorKind::Io, "camera session is closed")
}

fn superseded_error() -> CameraError {
    CameraError::new(CameraErrorKind::Io, "camera session transition superseded")
}

fn is_backgrounded() -> bool {
    engine_id().is_some() && untracked(lifecycle) == Lifecycle::Background
}

fn clamp_ordered(value: f64, a: f64, b: f64) -> f64 {
    let low = a.min(b);
    let high = a.max(b);
    if low.is_finite() && high.is_finite() {
        value.clamp(low, high)
    } else {
        value
    }
}

fn validate_normalized_point(x: f64, y: f64) -> Result<NormalizedPoint, CameraError> {
    if !x.is_finite() || !y.is_finite() || !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
        return Err(CameraError::new(
            CameraErrorKind::InvalidArgument,
            format!("normalized coordinates ({x}, {y}) must be finite and within [0.0, 1.0]"),
        ));
    }
    Ok(NormalizedPoint::new(x, y))
}

fn requested_stabilization(
    device: &CameraDevice,
    config: &CameraSessionConfig,
) -> StabilizationMode {
    if device.supports_stabilization {
        config.stabilization.unwrap_or(StabilizationMode::Off)
    } else {
        StabilizationMode::Off
    }
}

async fn apply_controls_to_capture(
    capture: &Arc<dyn CaptureHandle>,
    device: &CameraDevice,
    mut controls: ControlSnapshot,
) -> Result<ControlSnapshot, CameraError> {
    controls.clamp_for_device(device);
    controls.stabilization = if device.supports_stabilization {
        capture.effective_stabilization()
    } else {
        StabilizationMode::Off
    };

    if (controls.zoom - 1.0).abs() > f64::EPSILON {
        let applied = capture.set_zoom(controls.zoom).await?;
        controls.zoom = clamp_ordered(applied, device.min_zoom, device.max_zoom);
    }

    if device.has_torch && controls.torch == TorchMode::On {
        if device.supports_torch_level && (controls.torch_level - 1.0).abs() > f64::EPSILON {
            let applied = capture
                .set_torch_level(controls.torch_level)
                .await?
                .clamp(0.0, 1.0);
            controls.torch_level = applied;
            controls.torch = if applied > 0.0 {
                TorchMode::On
            } else {
                TorchMode::Off
            };
        } else {
            capture.set_torch(TorchMode::On).await?;
            controls.torch_level = 1.0;
        }
    }

    if let Some(range) = device.exposure_bias_range
        && controls.exposure_bias != 0.0
    {
        let applied = capture.set_exposure_bias(controls.exposure_bias).await?;
        controls.exposure_bias = clamp_ordered(applied, range.min, range.max);
    }

    if device.supports_focus_point
        && let Some(point) = controls.focus_point
    {
        capture.focus_at(point).await?;
    }
    if controls.focus_mode == FocusMode::Locked {
        capture.set_focus_mode(FocusMode::Locked).await?;
    }

    if device.supports_exposure_point
        && let Some(point) = controls.exposure_point
    {
        capture.expose_at(point).await?;
    }
    if controls.exposure_mode == ExposureMode::Locked {
        capture.set_exposure_mode(ExposureMode::Locked).await?;
    }

    Ok(controls)
}

/// Stateful owner of a configured or running camera capture pipeline.
///
/// `CameraSession` owns the selected [`CameraDevice`], [`CameraFormat`], lifecycle transitions,
/// runtime hardware controls, and event subscriptions independently of any mounted preview view.
/// Dropping the last handle to a session immediately releases its hardware resources.
#[derive(Clone)]
pub struct CameraSession {
    inner: Arc<SessionInner>,
}

impl Default for CameraSession {
    fn default() -> Self {
        Self::new(CameraSessionConfig::default())
    }
}

impl PartialEq for CameraSession {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for CameraSession {}

impl fmt::Debug for CameraSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let data = self.inner.lock_data();
        f.debug_struct("CameraSession")
            .field("id", &self.inner.session_id)
            .field("state", &data.state)
            .field(
                "device",
                &data.active.as_ref().map(|active| active.device.id.as_str()),
            )
            .field("format", &data.active.as_ref().map(|active| active.format))
            .finish()
    }
}

impl CameraSession {
    /// Creates a new [`CameraSession`] in [`CameraSessionState::Idle`] with the given `config`.
    pub fn new(config: CameraSessionConfig) -> Self {
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            inner: Arc::new(SessionInner {
                session_id,
                data: Mutex::new(SessionData::new(config)),
            }),
        }
    }

    pub(crate) fn downgrade_inner(&self) -> Weak<SessionInner> {
        Arc::downgrade(&self.inner)
    }

    pub(crate) fn register_observer(&self, observer: SessionObserver) -> Box<dyn FnOnce() + Send> {
        let observer_id = self.inner.add_observer(observer);
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.remove_observer(observer_id);
            }
        })
    }

    pub(crate) fn close_sync(&self) {
        self.inner.close_sync();
    }

    /// Returns the current lifecycle state snapshot without accessing NSH's reactive graph.
    pub fn state(&self) -> CameraSessionState {
        self.inner.lock_data().state
    }

    /// Returns a snapshot of the active [`CameraDevice`], or `None` when idle or closed.
    pub fn device(&self) -> Option<CameraDevice> {
        self.inner
            .lock_data()
            .active
            .as_ref()
            .map(|active| active.device.clone())
    }

    /// Returns a snapshot of the active [`CameraFormat`], or `None` when idle or closed.
    pub fn format(&self) -> Option<CameraFormat> {
        self.inner
            .lock_data()
            .active
            .as_ref()
            .map(|active| active.format)
    }

    /// Returns the current zoom factor snapshot.
    pub fn zoom(&self) -> f64 {
        self.inner.lock_data().controls.zoom
    }

    /// Returns the current [`TorchMode`] snapshot.
    pub fn torch(&self) -> TorchMode {
        self.inner.lock_data().controls.torch
    }

    /// Returns the current normalized torch intensity level snapshot in `[0.0, 1.0]`.
    pub fn torch_level(&self) -> f64 {
        self.inner.lock_data().controls.torch_level
    }

    /// Returns the current exposure bias snapshot in EV stops.
    pub fn exposure_bias(&self) -> f64 {
        self.inner.lock_data().controls.exposure_bias
    }

    /// Returns the current [`FocusMode`] snapshot.
    pub fn focus_mode(&self) -> FocusMode {
        self.inner.lock_data().controls.focus_mode
    }

    /// Returns the current [`ExposureMode`] snapshot.
    pub fn exposure_mode(&self) -> ExposureMode {
        self.inner.lock_data().controls.exposure_mode
    }

    /// Returns the current normalized focus point-of-interest snapshot, if set.
    pub fn focus_point(&self) -> Option<NormalizedPoint> {
        self.inner.lock_data().controls.focus_point
    }

    /// Returns the current normalized exposure point-of-interest snapshot, if set.
    pub fn exposure_point(&self) -> Option<NormalizedPoint> {
        self.inner.lock_data().controls.exposure_point
    }

    /// Returns the effective [`StabilizationMode`] snapshot.
    pub fn stabilization(&self) -> StabilizationMode {
        self.inner.lock_data().controls.stabilization
    }

    /// Clamps `zoom` to the active [`CameraDevice`]'s `[min_zoom, max_zoom]` bounds, applies it
    /// to capture hardware, and returns the applied zoom factor.
    pub async fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError> {
        if !zoom.is_finite() {
            return Err(CameraError::new(
                CameraErrorKind::InvalidArgument,
                "zoom factor must be a finite number",
            ));
        }
        let (my_gen, capture, device) = self.active_control_target("set zoom")?;
        let clamped = clamp_ordered(zoom, device.min_zoom, device.max_zoom);
        let applied = capture.set_zoom(clamped).await?;
        let applied = clamp_ordered(applied, device.min_zoom, device.max_zoom);
        self.commit_control_update(my_gen, |controls| {
            controls.zoom = applied;
        })?;
        Ok(applied)
    }

    /// Sets the active [`CameraDevice`]'s torch mode.
    ///
    /// Fails with [`crate::ERR_UNSUPPORTED`] when the active device reports `has_torch == false`.
    pub async fn set_torch(&self, mode: TorchMode) -> Result<(), CameraError> {
        let (my_gen, capture, device) = self.active_control_target("set torch")?;
        if !device.has_torch {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!("camera device `{}` does not have a torch", device.id),
            ));
        }
        capture.set_torch(mode).await?;
        let level = match mode {
            TorchMode::Off => 0.0,
            TorchMode::On => 1.0,
        };
        self.commit_control_update(my_gen, |controls| {
            controls.torch = mode;
            controls.torch_level = level;
        })
    }

    /// Clamps `level` to `[0.0, 1.0]`, applies the variable torch intensity level, and returns the
    /// applied level.
    ///
    /// A clamped level of `0.0` turns the torch [`TorchMode::Off`]; any positive level enables
    /// [`TorchMode::On`]. Fails with [`crate::ERR_UNSUPPORTED`] when `has_torch` or
    /// `supports_torch_level` is `false`.
    pub async fn set_torch_level(&self, level: f64) -> Result<f64, CameraError> {
        if !level.is_finite() {
            return Err(CameraError::new(
                CameraErrorKind::InvalidArgument,
                "torch level must be a finite number",
            ));
        }
        let (my_gen, capture, device) = self.active_control_target("set torch level")?;
        if !device.has_torch || !device.supports_torch_level {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!(
                    "camera device `{}` does not support variable torch level",
                    device.id
                ),
            ));
        }
        let clamped = level.clamp(0.0, 1.0);
        let applied = capture.set_torch_level(clamped).await?.clamp(0.0, 1.0);
        self.commit_control_update(my_gen, |controls| {
            controls.torch_level = applied;
            controls.torch = if applied > 0.0 {
                TorchMode::On
            } else {
                TorchMode::Off
            };
        })?;
        Ok(applied)
    }

    /// Sets the active [`CameraDevice`]'s focus mode (`continuousAuto` or `locked`).
    pub async fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
        let (my_gen, capture, _) = self.active_control_target("set focus mode")?;
        capture.set_focus_mode(mode).await?;
        self.commit_control_update(my_gen, |controls| {
            controls.focus_mode = mode;
            if mode == FocusMode::ContinuousAuto {
                controls.focus_point = None;
            }
        })
    }

    /// Sets the active [`CameraDevice`]'s exposure mode (`continuousAuto` or `locked`).
    pub async fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
        let (my_gen, capture, _) = self.active_control_target("set exposure mode")?;
        capture.set_exposure_mode(mode).await?;
        self.commit_control_update(my_gen, |controls| {
            controls.exposure_mode = mode;
            if mode == ExposureMode::ContinuousAuto {
                controls.exposure_point = None;
            }
        })
    }

    /// Sets a normalized point-of-interest for focus with `x` and `y` in `[0.0, 1.0]`.
    ///
    /// Fails with [`crate::EINVAL`] when coordinates are outside `[0.0, 1.0]` or non-finite, and
    /// fails with [`crate::ERR_UNSUPPORTED`] when the active device reports
    /// `supports_focus_point == false`. Never starts an automatic focus reset timer.
    pub async fn focus_at(&self, x: f64, y: f64) -> Result<(), CameraError> {
        let point = validate_normalized_point(x, y)?;
        let (my_gen, capture, device) = self.active_control_target("set focus point")?;
        if !device.supports_focus_point {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!(
                    "camera device `{}` does not support point-of-interest focus",
                    device.id
                ),
            ));
        }
        capture.focus_at(point).await?;
        self.commit_control_update(my_gen, |controls| {
            controls.focus_point = Some(point);
        })
    }

    /// Sets a normalized point-of-interest for exposure with `x` and `y` in `[0.0, 1.0]`.
    ///
    /// Fails with [`crate::EINVAL`] when coordinates are outside `[0.0, 1.0]` or non-finite, and
    /// fails with [`crate::ERR_UNSUPPORTED`] when the active device reports
    /// `supports_exposure_point == false`. Never starts an automatic exposure reset timer.
    pub async fn expose_at(&self, x: f64, y: f64) -> Result<(), CameraError> {
        let point = validate_normalized_point(x, y)?;
        let (my_gen, capture, device) = self.active_control_target("set exposure point")?;
        if !device.supports_exposure_point {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!(
                    "camera device `{}` does not support point-of-interest exposure",
                    device.id
                ),
            ));
        }
        capture.expose_at(point).await?;
        self.commit_control_update(my_gen, |controls| {
            controls.exposure_point = Some(point);
        })
    }

    /// Clamps `ev` to the active [`CameraDevice`]'s `exposure_bias_range`, applies it to capture
    /// hardware, and returns the applied exposure bias in EV stops.
    ///
    /// Fails with [`crate::ERR_UNSUPPORTED`] when the active device exposes no `exposure_bias_range`.
    pub async fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError> {
        if !ev.is_finite() {
            return Err(CameraError::new(
                CameraErrorKind::InvalidArgument,
                "exposure bias must be a finite number",
            ));
        }
        let (my_gen, capture, device) = self.active_control_target("set exposure bias")?;
        let Some(range) = device.exposure_bias_range else {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!(
                    "camera device `{}` does not support exposure bias",
                    device.id
                ),
            ));
        };
        let clamped = clamp_ordered(ev, range.min, range.max);
        let applied = capture.set_exposure_bias(clamped).await?;
        let applied = clamp_ordered(applied, range.min, range.max);
        self.commit_control_update(my_gen, |controls| {
            controls.exposure_bias = applied;
        })?;
        Ok(applied)
    }

    fn active_control_target(
        &self,
        action: &str,
    ) -> Result<(u64, Arc<dyn CaptureHandle>, CameraDevice), CameraError> {
        let data = self.inner.lock_data();
        match data.state {
            CameraSessionState::Closed => Err(closed_error()),
            CameraSessionState::Running | CameraSessionState::Paused => {
                let (Some(capture), Some(active)) = (data.capture.clone(), data.active.as_ref())
                else {
                    return Err(CameraError::new(
                        CameraErrorKind::Io,
                        "camera session has no active capture handle",
                    ));
                };
                Ok((data.generation, capture, active.device.clone()))
            }
            state => Err(CameraError::new(
                CameraErrorKind::Io,
                format!("cannot {action} while camera session is {state:?}"),
            )),
        }
    }

    fn commit_control_update(
        &self,
        expected_gen: u64,
        update: impl FnOnce(&mut ControlSnapshot),
    ) -> Result<(), CameraError> {
        let (event, observers) = {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return Err(closed_error());
            }
            if data.generation != expected_gen {
                return Err(superseded_error());
            }
            update(&mut data.controls);
            (data.controls.to_event(), data.snapshot_observers())
        };
        emit_to(&observers, CameraSessionEvent::Controls(event));
        Ok(())
    }

    /// Starts hardware capture asynchronously without ever prompting for camera authorization.
    ///
    /// Resolves immediately if already running, resumes if paused, or transitions from
    /// [`CameraSessionState::Idle`] through [`CameraSessionState::Starting`] to
    /// [`CameraSessionState::Running`].
    pub async fn start(&self) -> Result<(), CameraError> {
        struct StartProceed {
            my_gen: u64,
            config: CameraSessionConfig,
            previous: CameraSessionState,
            released: ReleasedHardware,
            observers: Vec<SessionObserver>,
        }

        enum StartPlan {
            AlreadyRunning,
            ResumePaused,
            Proceed(Box<StartProceed>),
        }

        let plan = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Running => StartPlan::AlreadyRunning,
                CameraSessionState::Paused => StartPlan::ResumePaused,
                CameraSessionState::Idle
                | CameraSessionState::Starting
                | CameraSessionState::Interrupted => {
                    let previous = data.state;
                    data.generation = data.generation.wrapping_add(1);
                    let my_gen = data.generation;
                    data.state = CameraSessionState::Starting;
                    let released = data.clear_active_hardware();
                    let config = data.config.clone();
                    let observers = data.snapshot_observers();
                    StartPlan::Proceed(Box::new(StartProceed {
                        my_gen,
                        config,
                        previous,
                        released,
                        observers,
                    }))
                }
            }
        };

        let StartPlan::Proceed(proceed) = plan else {
            return match plan {
                StartPlan::AlreadyRunning => Ok(()),
                StartPlan::ResumePaused => self.resume().await,
                StartPlan::Proceed(_) => unreachable!(),
            };
        };
        let StartProceed {
            my_gen,
            config,
            previous,
            released,
            observers,
        } = *proceed;

        released.release_async().await;
        if previous != CameraSessionState::Starting {
            emit_to(
                &observers,
                CameraSessionEvent::State(CameraStateEvent::new(
                    previous,
                    CameraSessionState::Starting,
                )),
            );
        }

        self.ensure_lifecycle_watcher();
        self.start_for_generation(my_gen, config, CameraSessionState::Running, None)
            .await
    }

    /// Stops capture and releases the bound [`CameraDevice`] asynchronously, returning to `Idle`.
    pub async fn stop(&self) -> Result<(), CameraError> {
        let (transition, released, observers) = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Idle => return Ok(()),
                previous => {
                    data.generation = data.generation.wrapping_add(1);
                    data.state = CameraSessionState::Idle;
                    let released = data.clear_active_hardware();
                    let observers = data.snapshot_observers();
                    (
                        CameraStateEvent::new(previous, CameraSessionState::Idle),
                        released,
                        observers,
                    )
                }
            }
        };

        released.release_async().await;
        emit_to(&observers, CameraSessionEvent::State(transition));
        Ok(())
    }

    /// Transitions a running session to [`CameraSessionState::Paused`] while keeping hardware warm.
    pub async fn pause(&self) -> Result<(), CameraError> {
        self.set_paused_state(true).await
    }

    /// Resumes capture from [`CameraSessionState::Paused`] back to [`CameraSessionState::Running`].
    pub async fn resume(&self) -> Result<(), CameraError> {
        self.set_paused_state(false).await
    }

    async fn set_paused_state(&self, paused: bool) -> Result<(), CameraError> {
        let (expected_from, target_state, verb) = if paused {
            (
                CameraSessionState::Running,
                CameraSessionState::Paused,
                "pause",
            )
        } else {
            (
                CameraSessionState::Paused,
                CameraSessionState::Running,
                "resume",
            )
        };

        let (my_gen, capture) = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                state if state == target_state => return Ok(()),
                state if state == expected_from => {
                    data.generation = data.generation.wrapping_add(1);
                    let my_gen = data.generation;
                    let Some(capture) = data.capture.clone() else {
                        return Err(CameraError::new(
                            CameraErrorKind::Io,
                            "camera session has no active capture handle",
                        ));
                    };
                    (my_gen, capture)
                }
                state => {
                    return Err(CameraError::new(
                        CameraErrorKind::Io,
                        format!("cannot {verb} camera session while {state:?}"),
                    ));
                }
            }
        };

        if let Err(error) = capture.set_paused(paused).await {
            self.emit_error_if_current(my_gen, &error);
            return Err(error);
        }

        let (transition, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state != expected_from {
                return Err(superseded_error());
            }
            data.state = target_state;
            (
                CameraStateEvent::new(expected_from, target_state),
                data.snapshot_observers(),
            )
        };
        emit_to(&observers, CameraSessionEvent::State(transition));
        Ok(())
    }

    /// Updates the session configuration and applies it immediately when capturing.
    pub async fn configure(&self, config: CameraSessionConfig) -> Result<(), CameraError> {
        enum ConfigurePlan {
            Done,
            RestartStarting {
                my_gen: u64,
                config: CameraSessionConfig,
                released: ReleasedHardware,
            },
            ResumeBackground {
                my_gen: u64,
                config: CameraSessionConfig,
                resume_state: CameraSessionState,
            },
            UpdateActive {
                current_state: CameraSessionState,
                current_gen: u64,
                active_device_id: Option<String>,
                capture: Option<Arc<dyn CaptureHandle>>,
                config: CameraSessionConfig,
            },
        }

        let plan = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Idle => {
                    data.config = config;
                    ConfigurePlan::Done
                }
                CameraSessionState::Starting => {
                    data.config = config.clone();
                    data.generation = data.generation.wrapping_add(1);
                    let my_gen = data.generation;
                    let released = data.clear_active_hardware();
                    ConfigurePlan::RestartStarting {
                        my_gen,
                        config,
                        released,
                    }
                }
                CameraSessionState::Interrupted => {
                    let resume_now = !config.pause_in_background
                        && data.interruption.is_some_and(|i| i.from_background);
                    data.config = config.clone();
                    if resume_now {
                        let resume_state = data
                            .interruption
                            .map_or(CameraSessionState::Running, |i| i.resume_state);
                        data.generation = data.generation.wrapping_add(1);
                        let my_gen = data.generation;
                        ConfigurePlan::ResumeBackground {
                            my_gen,
                            config,
                            resume_state,
                        }
                    } else {
                        ConfigurePlan::Done
                    }
                }
                state @ (CameraSessionState::Running | CameraSessionState::Paused) => {
                    ConfigurePlan::UpdateActive {
                        current_state: state,
                        current_gen: data.generation,
                        active_device_id: data.active.as_ref().map(|a| a.device.id.clone()),
                        capture: data.capture.clone(),
                        config,
                    }
                }
            }
        };

        let (current_state, current_gen, active_device_id, capture, config) = match plan {
            ConfigurePlan::Done => return Ok(()),
            ConfigurePlan::RestartStarting {
                my_gen,
                config,
                released,
            } => {
                released.release_async().await;
                self.ensure_lifecycle_watcher();
                return self
                    .start_for_generation(my_gen, config, CameraSessionState::Running, None)
                    .await;
            }
            ConfigurePlan::ResumeBackground {
                my_gen,
                config,
                resume_state,
            } => {
                self.ensure_lifecycle_watcher();
                return self
                    .start_for_generation(
                        my_gen,
                        config,
                        resume_state,
                        Some(InterruptionReason::Background),
                    )
                    .await;
            }
            ConfigurePlan::UpdateActive {
                current_state,
                current_gen,
                active_device_id,
                capture,
                config,
            } => (
                current_state,
                current_gen,
                active_device_id,
                capture,
                config,
            ),
        };

        let backend = active_backend();
        self.preflight_access(&backend).await?;
        let devices = backend.devices().await;
        let resolved = select_camera_format(&devices, &config)?;

        let pause_now = config.pause_in_background && is_backgrounded();
        if active_device_id.as_deref() == Some(resolved.device.id.as_str()) {
            let my_gen = {
                let mut data = self.inner.lock_data();
                if data.state == CameraSessionState::Closed {
                    return Err(closed_error());
                }
                if data.generation != current_gen {
                    return Err(superseded_error());
                }
                data.generation = data.generation.wrapping_add(1);
                data.generation
            };
            let requested_stab = requested_stabilization(&resolved.device, &config);
            let effective_stab = if let Some(capture) = capture {
                match capture
                    .reconfigure(resolved.format, resolved.fps, requested_stab)
                    .await
                {
                    Ok(stab) => stab,
                    Err(error) => {
                        self.emit_error_if_current(my_gen, &error);
                        return Err(error);
                    }
                }
            } else {
                requested_stab
            };
            let (controls_event, observers) = {
                let mut data = self.inner.lock_data();
                if data.generation != my_gen || data.state == CameraSessionState::Closed {
                    return Err(superseded_error());
                }
                let previous_controls = data.controls;
                data.config = config;
                data.controls.clamp_for_device(&resolved.device);
                data.controls.stabilization = if resolved.device.supports_stabilization {
                    effective_stab
                } else {
                    StabilizationMode::Off
                };
                data.active = Some(resolved);
                let controls_event =
                    (data.controls != previous_controls).then(|| data.controls.to_event());
                (controls_event, data.snapshot_observers())
            };
            if let Some(event) = controls_event {
                emit_to(&observers, CameraSessionEvent::Controls(event));
            }
            if pause_now {
                self.ensure_lifecycle_watcher();
                self.handle_app_lifecycle(Lifecycle::Background).await;
            }
            return Ok(());
        }

        self.replace_active_device(backend, config, resolved, current_state, current_gen)
            .await?;
        if pause_now {
            self.ensure_lifecycle_watcher();
            self.handle_app_lifecycle(Lifecycle::Background).await;
        }
        Ok(())
    }

    /// Switches the session to the explicit [`CameraDevice`] identified by `device_id`.
    pub async fn switch_device(&self, device_id: impl Into<String>) -> Result<(), CameraError> {
        let device_id = device_id.into();
        let (current_state, current_gen, active_device_id, mut next_config) = {
            let data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return Err(closed_error());
            }
            (
                data.state,
                data.generation,
                data.active.as_ref().map(|a| a.device.id.clone()),
                data.config.clone(),
            )
        };

        next_config.device_id = Some(device_id.clone());
        next_config.format = None;
        next_config.fps = None;

        if current_state == CameraSessionState::Starting {
            let (my_gen, released) = {
                let mut data = self.inner.lock_data();
                if data.state == CameraSessionState::Closed {
                    return Err(closed_error());
                }
                data.config = next_config.clone();
                data.generation = data.generation.wrapping_add(1);
                let my_gen = data.generation;
                let released = data.clear_active_hardware();
                (my_gen, released)
            };
            released.release_async().await;
            self.ensure_lifecycle_watcher();
            return self
                .start_for_generation(my_gen, next_config, CameraSessionState::Running, None)
                .await;
        }

        let backend = active_backend();
        if !is_surface_supported() || !backend.available().await {
            return Err(CameraError::unavailable(
                "live camera capture is unavailable on this platform",
            ));
        }

        if matches!(
            current_state,
            CameraSessionState::Idle | CameraSessionState::Interrupted
        ) {
            let devices = backend.devices().await;
            let _ = select_camera_format(&devices, &next_config)?;
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return Err(closed_error());
            }
            if data.generation != current_gen {
                return Err(superseded_error());
            }
            data.config = next_config;
            return Ok(());
        }

        if active_device_id.as_deref() == Some(device_id.as_str()) {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return Err(closed_error());
            }
            if data.generation != current_gen {
                return Err(superseded_error());
            }
            data.config = next_config;
            return Ok(());
        }

        self.preflight_access(&backend).await?;
        let devices = backend.devices().await;
        let resolved = select_camera_format(&devices, &next_config)?;
        self.replace_active_device(backend, next_config, resolved, current_state, current_gen)
            .await
    }

    /// Permanently closes the session and releases capture hardware immediately.
    ///
    /// Calling `close` repeatedly is idempotent and always succeeds.
    pub async fn close(&self) {
        let Some(transition) = self.inner.begin_close() else {
            return;
        };
        if let Some(flag) = transition.watcher {
            flag.notify();
        }
        transition.released.release_async().await;
        emit_to(
            &transition.observers,
            CameraSessionEvent::State(transition.state_event),
        );
    }

    /// Subscribes `listener` to all [`CameraSessionEvent`] notifications on this session.
    pub fn on_event(&self, listener: impl Fn(CameraSessionEvent) + 'static) -> CameraSubscription {
        if engine_id().is_some() {
            let cancelled = Arc::new(AtomicBool::new(false));
            let channel = Arc::new(EventChannel::new());
            let observer_channel = channel.clone();
            let unregister = self.register_observer(Arc::new(move |event| {
                observer_channel.push(event);
            }));
            let unregister = Arc::new(Mutex::new(Some(unregister)));

            let task_cancelled = cancelled.clone();
            let task_channel = channel.clone();
            let task_unregister = unregister.clone();
            spawn(async move {
                while let Some(event) = task_channel.next().await {
                    if task_cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    listener(event);
                }
                if let Some(cancel) = task_unregister
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    cancel();
                }
            });

            return CameraSubscription::new(move || {
                cancelled.store(true, Ordering::Release);
                channel.close();
                if let Some(cancel) = unregister
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    cancel();
                }
            });
        }

        let listener_id = NEXT_DIRECT_SESSION_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
        let owner_thread = std::thread::current().id();
        DIRECT_SESSION_LISTENERS.with(|listeners| {
            listeners
                .borrow_mut()
                .insert(listener_id, Rc::new(listener));
        });
        let unregister = self.register_observer(Arc::new(move |event| {
            if std::thread::current().id() != owner_thread {
                return;
            }
            let callback = DIRECT_SESSION_LISTENERS
                .with(|listeners| listeners.borrow().get(&listener_id).cloned());
            if let Some(callback) = callback {
                callback(event);
            }
        }));
        CameraSubscription::new(move || {
            unregister();
            DIRECT_SESSION_LISTENERS.with(|listeners| {
                listeners.borrow_mut().remove(&listener_id);
            });
        })
    }

    /// Subscribes `listener` to [`CameraStateEvent`] lifecycle transitions.
    pub fn on_state(&self, listener: impl Fn(CameraStateEvent) + 'static) -> CameraSubscription {
        self.on_event(move |event| {
            if let CameraSessionEvent::State(state_event) = event {
                listener(state_event);
            }
        })
    }

    /// Subscribes `listener` to [`CameraErrorEvent`] notifications.
    pub fn on_error(&self, listener: impl Fn(CameraErrorEvent) + 'static) -> CameraSubscription {
        self.on_event(move |event| {
            if let CameraSessionEvent::Error(error_event) = event {
                listener(error_event);
            }
        })
    }

    /// Subscribes `listener` to [`CameraInterruptedEvent`] notifications.
    pub fn on_interrupted(
        &self,
        listener: impl Fn(CameraInterruptedEvent) + 'static,
    ) -> CameraSubscription {
        self.on_event(move |event| {
            if let CameraSessionEvent::Interrupted(interrupted_event) = event {
                listener(interrupted_event);
            }
        })
    }

    /// Subscribes `listener` to [`CameraControlsEvent`] notifications.
    pub fn on_controls(
        &self,
        listener: impl Fn(CameraControlsEvent) + 'static,
    ) -> CameraSubscription {
        self.on_event(move |event| {
            if let CameraSessionEvent::Controls(controls_event) = event {
                listener(controls_event);
            }
        })
    }

    async fn preflight_access(&self, backend: &Arc<dyn CameraBackend>) -> Result<(), CameraError> {
        if !is_surface_supported() || !backend.available().await {
            return Err(CameraError::unavailable(
                "live camera capture is unavailable on this platform",
            ));
        }
        match backend.authorization().await {
            Authorization::Granted => Ok(()),
            Authorization::NotDetermined => Err(CameraError::new(
                CameraErrorKind::NotDetermined,
                "camera authorization has not been determined; request authorization explicitly before starting a session",
            )),
            Authorization::Denied | Authorization::Restricted => Err(CameraError::new(
                CameraErrorKind::Denied,
                "camera authorization was denied or restricted",
            )),
            Authorization::Undeclared => Err(CameraError::new(
                CameraErrorKind::Undeclared,
                "camera permission metadata or entitlement is undeclared",
            )),
            Authorization::Unavailable => Err(CameraError::unavailable(
                "camera authorization is unavailable on this platform",
            )),
        }
    }

    fn ensure_lifecycle_watcher(&self) {
        let Some(current_engine) = engine_id() else {
            return;
        };
        let (previous_flag, flag) = {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return;
            }
            if let Some((installed_engine, _)) = &data.lifecycle_watcher
                && *installed_engine == current_engine
            {
                return;
            }
            let flag = Arc::new(StopFlag::new());
            let previous = data
                .lifecycle_watcher
                .replace((current_engine, flag.clone()))
                .map(|(_, prev)| prev);
            (previous, flag)
        };
        if let Some(previous_flag) = previous_flag {
            previous_flag.notify();
        }
        let weak = Arc::downgrade(&self.inner);
        Owner::detached().run(|| {
            let (owner, ()) = create_root(|| {
                let last = Cell::new(untracked(lifecycle));
                let flag_for_effect = flag.clone();
                effect(move || {
                    let current = lifecycle();
                    let previous = last.replace(current);
                    if previous == current {
                        return;
                    }
                    let Some(inner) = weak.upgrade() else {
                        flag_for_effect.notify();
                        return;
                    };
                    let session = CameraSession { inner };
                    spawn(async move {
                        session.handle_app_lifecycle(current).await;
                    });
                });
            });
            spawn(async move {
                let _dispose_guard = DisposeOwnerGuard {
                    owner,
                    engine: current_engine,
                };
                flag.wait().await;
            });
        });
    }

    async fn handle_app_lifecycle(&self, app_lifecycle: Lifecycle) {
        match app_lifecycle {
            Lifecycle::Background => {
                struct BackgroundSuspension {
                    state_event: Option<CameraStateEvent>,
                    emit_interrupted: bool,
                    capture: Option<Arc<dyn CaptureHandle>>,
                    lease: Option<DeviceLease>,
                    observers: Vec<SessionObserver>,
                }

                let suspension = {
                    let mut data = self.inner.lock_data();
                    if !data.config.pause_in_background {
                        return;
                    }
                    match data.state {
                        CameraSessionState::Running | CameraSessionState::Paused => {
                            let previous = data.state;
                            data.generation = data.generation.wrapping_add(1);
                            data.state = CameraSessionState::Interrupted;
                            data.interruption = Some(ActiveInterruption {
                                resume_state: previous,
                                from_background: true,
                            });
                            Some(BackgroundSuspension {
                                state_event: Some(CameraStateEvent::new(
                                    previous,
                                    CameraSessionState::Interrupted,
                                )),
                                emit_interrupted: true,
                                capture: data.capture.take(),
                                lease: data.lease.take(),
                                observers: data.snapshot_observers(),
                            })
                        }
                        CameraSessionState::Starting => {
                            data.generation = data.generation.wrapping_add(1);
                            data.state = CameraSessionState::Interrupted;
                            data.interruption = Some(ActiveInterruption {
                                resume_state: CameraSessionState::Running,
                                from_background: true,
                            });
                            Some(BackgroundSuspension {
                                state_event: Some(CameraStateEvent::new(
                                    CameraSessionState::Starting,
                                    CameraSessionState::Interrupted,
                                )),
                                emit_interrupted: true,
                                capture: data.capture.take(),
                                lease: data.lease.take(),
                                observers: data.snapshot_observers(),
                            })
                        }
                        CameraSessionState::Interrupted => {
                            let existing = data.interruption;
                            let was_background = existing.is_some_and(|i| i.from_background);
                            let resume_state =
                                existing.map_or(CameraSessionState::Running, |i| i.resume_state);
                            data.generation = data.generation.wrapping_add(1);
                            data.interruption = Some(ActiveInterruption {
                                resume_state,
                                from_background: true,
                            });
                            Some(BackgroundSuspension {
                                state_event: None,
                                emit_interrupted: !was_background,
                                capture: data.capture.take(),
                                lease: data.lease.take(),
                                observers: data.snapshot_observers(),
                            })
                        }
                        CameraSessionState::Idle | CameraSessionState::Closed => None,
                    }
                };
                if let Some(suspension) = suspension {
                    if let Some(capture) = suspension.capture {
                        let _ = capture.stop().await;
                    }
                    drop(suspension.lease);
                    if let Some(state_event) = suspension.state_event {
                        emit_to(
                            &suspension.observers,
                            CameraSessionEvent::State(state_event),
                        );
                    }
                    if suspension.emit_interrupted {
                        emit_to(
                            &suspension.observers,
                            CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
                                true,
                                InterruptionReason::Background,
                            )),
                        );
                    }
                }
            }
            Lifecycle::Active => {
                let resume = {
                    let mut data = self.inner.lock_data();
                    if data.state != CameraSessionState::Interrupted {
                        return;
                    }
                    let Some(active) = data.interruption else {
                        return;
                    };
                    if !active.from_background {
                        return;
                    }
                    data.generation = data.generation.wrapping_add(1);
                    let my_gen = data.generation;
                    let config = data.config.clone();
                    Some((my_gen, config, active.resume_state))
                };
                if let Some((my_gen, config, resume_state)) = resume {
                    let _ = self
                        .start_for_generation(
                            my_gen,
                            config,
                            resume_state,
                            Some(InterruptionReason::Background),
                        )
                        .await;
                }
            }
            Lifecycle::Inactive => {}
        }
    }

    async fn start_for_generation(
        &self,
        my_gen: u64,
        config: CameraSessionConfig,
        target_state: CameraSessionState,
        ended_interruption: Option<InterruptionReason>,
    ) -> Result<(), CameraError> {
        let backend = active_backend();

        if let Err(error) = self.preflight_access(&backend).await {
            return self.fail_start_if_current(my_gen, error);
        }
        if !self.is_current_generation(my_gen) {
            return Err(superseded_error());
        }

        let devices = backend.devices().await;
        if !self.is_current_generation(my_gen) {
            return Err(superseded_error());
        }

        let resolved = match select_camera_format(&devices, &config) {
            Ok(resolved) => resolved,
            Err(error) => return self.fail_start_if_current(my_gen, error),
        };

        let requested_stab = requested_stabilization(&resolved.device, &config);
        if config.pause_in_background && is_backgrounded() {
            return self.suspend_into_background(
                my_gen,
                &backend,
                resolved,
                target_state,
                requested_stab,
            );
        }

        let lease = match DeviceLease::acquire(
            backend.backend_id(),
            &resolved.device.id,
            self.inner.session_id,
        ) {
            Ok(lease) => lease,
            Err(error) => return self.fail_start_if_current(my_gen, error),
        };

        let device_sub = self.subscribe_active_device(&backend, resolved.device.id.clone());
        let old_sub = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                device_sub.cancel();
                drop(lease);
                return Err(superseded_error());
            }
            data.lease = Some(lease);
            data.watched_device_id = Some(resolved.device.id.clone());
            data.device_subscription.replace(device_sub)
        };
        if let Some(old_sub) = old_sub {
            old_sub.cancel();
        }

        let (capture, applied_controls) = match self
            .open_capture_for_generation(&backend, my_gen, &resolved, target_state, requested_stab)
            .await
        {
            Ok(opened) => opened,
            Err(error) => return Err(error),
        };

        if config.pause_in_background && is_backgrounded() {
            capture.stop_sync();
            return self.suspend_into_background(
                my_gen,
                &backend,
                resolved,
                target_state,
                requested_stab,
            );
        }

        let (transition, controls_event, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                capture.stop_sync();
                return Err(superseded_error());
            }
            let previous = data.state;
            let previous_controls = data.controls;
            data.state = target_state;
            data.controls = applied_controls;
            data.active = Some(resolved);
            data.capture = Some(capture);
            data.interruption = None;
            let controls_event =
                (data.controls != previous_controls).then(|| data.controls.to_event());
            (
                CameraStateEvent::new(previous, target_state),
                controls_event,
                data.snapshot_observers(),
            )
        };

        emit_to(&observers, CameraSessionEvent::State(transition));
        if let Some(reason) = ended_interruption {
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(false, reason)),
            );
        }
        if let Some(event) = controls_event {
            emit_to(&observers, CameraSessionEvent::Controls(event));
        }
        Ok(())
    }

    fn suspend_into_background(
        &self,
        my_gen: u64,
        backend: &Arc<dyn CameraBackend>,
        resolved: ResolvedCaptureConfig,
        resume_state: CameraSessionState,
        requested_stab: StabilizationMode,
    ) -> Result<(), CameraError> {
        let device_sub = self.subscribe_active_device(backend, resolved.device.id.clone());
        let (transition, emit_interrupted, controls_event, old_sub, dropped_lease, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                device_sub.cancel();
                return Err(superseded_error());
            }
            let previous = data.state;
            let previous_controls = data.controls;
            let already_bg_interrupted = previous == CameraSessionState::Interrupted
                && data.interruption.is_some_and(|i| i.from_background);
            data.state = CameraSessionState::Interrupted;
            data.controls.clamp_for_device(&resolved.device);
            data.controls.stabilization = requested_stab;
            data.watched_device_id = Some(resolved.device.id.clone());
            data.active = Some(resolved);
            let old_sub = data.device_subscription.replace(device_sub);
            let dropped_lease = data.lease.take();
            data.interruption = Some(ActiveInterruption {
                resume_state,
                from_background: true,
            });
            let controls_event =
                (data.controls != previous_controls).then(|| data.controls.to_event());
            (
                (previous != CameraSessionState::Interrupted)
                    .then(|| CameraStateEvent::new(previous, CameraSessionState::Interrupted)),
                !already_bg_interrupted,
                controls_event,
                old_sub,
                dropped_lease,
                data.snapshot_observers(),
            )
        };
        if let Some(old_sub) = old_sub {
            old_sub.cancel();
        }
        drop(dropped_lease);
        if let Some(state_event) = transition {
            emit_to(&observers, CameraSessionEvent::State(state_event));
        }
        if emit_interrupted {
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
                    true,
                    InterruptionReason::Background,
                )),
            );
        }
        if let Some(event) = controls_event {
            emit_to(&observers, CameraSessionEvent::Controls(event));
        }
        Ok(())
    }

    async fn open_capture_for_generation(
        &self,
        backend: &Arc<dyn CameraBackend>,
        my_gen: u64,
        resolved: &ResolvedCaptureConfig,
        target_state: CameraSessionState,
        stabilization: StabilizationMode,
    ) -> Result<(Arc<dyn CaptureHandle>, ControlSnapshot), CameraError> {
        let observer = self.make_backend_event_observer(my_gen);
        let capture = match backend
            .start_capture(
                CaptureStartRequest {
                    device_id: resolved.device.id.clone(),
                    format: resolved.format,
                    fps: resolved.fps,
                    stabilization,
                },
                observer,
            )
            .await
        {
            Ok(capture) => capture,
            Err(error) => {
                return self
                    .fail_start_if_current(my_gen, error)
                    .map(|()| unreachable!());
            }
        };

        if !self.is_current_generation(my_gen) {
            capture.stop_sync();
            return Err(superseded_error());
        }

        let desired_controls = {
            let data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                capture.stop_sync();
                return Err(superseded_error());
            }
            data.controls
        };

        let applied_controls =
            match apply_controls_to_capture(&capture, &resolved.device, desired_controls).await {
                Ok(controls) => controls,
                Err(error) => {
                    capture.stop_sync();
                    return self
                        .fail_start_if_current(my_gen, error)
                        .map(|()| unreachable!());
                }
            };

        if !self.is_current_generation(my_gen) {
            capture.stop_sync();
            return Err(superseded_error());
        }

        if target_state == CameraSessionState::Paused {
            if let Err(error) = capture.set_paused(true).await {
                capture.stop_sync();
                return self
                    .fail_start_if_current(my_gen, error)
                    .map(|()| unreachable!());
            }
            if !self.is_current_generation(my_gen) {
                capture.stop_sync();
                return Err(superseded_error());
            }
        }

        Ok((capture, applied_controls))
    }

    async fn replace_active_device(
        &self,
        backend: Arc<dyn CameraBackend>,
        next_config: CameraSessionConfig,
        resolved: ResolvedCaptureConfig,
        target_state: CameraSessionState,
        expected_gen: u64,
    ) -> Result<(), CameraError> {
        let new_lease = DeviceLease::acquire(
            backend.backend_id(),
            &resolved.device.id,
            self.inner.session_id,
        )?;
        let device_sub = self.subscribe_active_device(&backend, resolved.device.id.clone());

        let (my_gen, old_released) = {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                drop(data);
                device_sub.cancel();
                drop(new_lease);
                return Err(closed_error());
            }
            if data.generation != expected_gen {
                drop(data);
                device_sub.cancel();
                drop(new_lease);
                return Err(superseded_error());
            }
            data.generation = data.generation.wrapping_add(1);
            let my_gen = data.generation;
            data.watched_device_id = Some(resolved.device.id.clone());
            let old_released = ReleasedHardware {
                capture: data.capture.take(),
                lease: data.lease.replace(new_lease),
                device_subscription: data.device_subscription.replace(device_sub),
            };
            (my_gen, old_released)
        };

        old_released.release_async().await;

        let requested_stab = requested_stabilization(&resolved.device, &next_config);
        let (capture, applied_controls) = self
            .open_capture_for_generation(&backend, my_gen, &resolved, target_state, requested_stab)
            .await?;

        let (controls_event, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                capture.stop_sync();
                return Err(superseded_error());
            }
            let previous_controls = data.controls;
            data.config = next_config;
            data.controls = applied_controls;
            data.active = Some(resolved);
            data.capture = Some(capture);
            let controls_event =
                (data.controls != previous_controls).then(|| data.controls.to_event());
            (controls_event, data.snapshot_observers())
        };

        if let Some(event) = controls_event {
            emit_to(&observers, CameraSessionEvent::Controls(event));
        }

        Ok(())
    }

    fn is_current_generation(&self, expected: u64) -> bool {
        let data = self.inner.lock_data();
        data.generation == expected && data.state != CameraSessionState::Closed
    }

    fn fail_start_if_current(&self, my_gen: u64, error: CameraError) -> Result<(), CameraError> {
        let (transition, released, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                return Err(superseded_error());
            }
            let previous = data.state;
            data.state = CameraSessionState::Idle;
            let released = data.clear_active_hardware();
            let observers = data.snapshot_observers();
            (
                (previous != CameraSessionState::Idle)
                    .then(|| CameraStateEvent::new(previous, CameraSessionState::Idle)),
                released,
                observers,
            )
        };
        released.release_sync();
        if let Some(state_event) = transition {
            emit_to(&observers, CameraSessionEvent::State(state_event));
        }
        emit_to(
            &observers,
            CameraSessionEvent::Error(CameraErrorEvent::from_error(&error)),
        );
        Err(error)
    }

    fn emit_error_if_current(&self, expected_gen: u64, error: &CameraError) {
        let observers = {
            let data = self.inner.lock_data();
            if data.generation != expected_gen || data.state == CameraSessionState::Closed {
                return;
            }
            data.snapshot_observers()
        };
        emit_to(
            &observers,
            CameraSessionEvent::Error(CameraErrorEvent::from_error(error)),
        );
    }

    fn subscribe_active_device(
        &self,
        backend: &Arc<dyn CameraBackend>,
        watched_id: String,
    ) -> BackendSubscription {
        let weak = Arc::downgrade(&self.inner);
        backend.subscribe_devices(Arc::new(move |devices| {
            handle_hotplug_update(&weak, &watched_id, &devices);
        }))
    }

    fn make_backend_event_observer(&self, expected_gen: u64) -> SessionEventObserver {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |event| {
            handle_backend_event(&weak, expected_gen, event);
        })
    }
}

fn handle_hotplug_update(weak: &Weak<SessionInner>, watched_id: &str, devices: &[CameraDevice]) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    let disconnect = {
        let mut data = inner.lock_data();
        if !matches!(
            data.state,
            CameraSessionState::Starting
                | CameraSessionState::Running
                | CameraSessionState::Paused
                | CameraSessionState::Interrupted
        ) {
            return;
        }
        let matches_watched = data.watched_device_id.as_deref() == Some(watched_id)
            || data
                .active
                .as_ref()
                .is_some_and(|active| active.device.id == watched_id);
        if !matches_watched {
            return;
        }
        if let Some(updated) = devices.iter().find(|device| device.id == watched_id) {
            if let Some(active) = data.active.as_mut()
                && active.device.id == watched_id
            {
                active.device = updated.clone();
            }
            return;
        }
        let previous = data.state;
        data.generation = data.generation.wrapping_add(1);
        data.state = CameraSessionState::Idle;
        let released = data.clear_active_hardware();
        let observers = data.snapshot_observers();
        Some((previous, released, observers))
    };

    if let Some((previous, released, observers)) = disconnect {
        released.release_sync();
        emit_to(
            &observers,
            CameraSessionEvent::State(CameraStateEvent::new(previous, CameraSessionState::Idle)),
        );
        let error = CameraError::new(
            CameraErrorKind::DeviceNotFound,
            format!("active camera device `{watched_id}` was unplugged"),
        );
        emit_to(
            &observers,
            CameraSessionEvent::Error(CameraErrorEvent::from_error(&error)),
        );
    }
}

fn handle_backend_event(weak: &Weak<SessionInner>, expected_gen: u64, event: BackendSessionEvent) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    match event {
        BackendSessionEvent::Interrupted { reason } => {
            let (previous, observers) = {
                let mut data = inner.lock_data();
                if data.generation != expected_gen
                    || !matches!(
                        data.state,
                        CameraSessionState::Running | CameraSessionState::Paused
                    )
                {
                    return;
                }
                let previous = data.state;
                data.state = CameraSessionState::Interrupted;
                data.interruption = Some(ActiveInterruption {
                    resume_state: previous,
                    from_background: false,
                });
                (previous, data.snapshot_observers())
            };
            emit_to(
                &observers,
                CameraSessionEvent::State(CameraStateEvent::new(
                    previous,
                    CameraSessionState::Interrupted,
                )),
            );
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(true, reason)),
            );
        }
        BackendSessionEvent::InterruptionEnded { reason } => {
            enum ResumeOutcome {
                Resume(CameraSessionState, Vec<SessionObserver>),
                DeferToBackground {
                    capture: Option<Arc<dyn CaptureHandle>>,
                    lease: Option<DeviceLease>,
                    observers: Vec<SessionObserver>,
                },
            }

            let outcome = {
                let mut data = inner.lock_data();
                if data.generation != expected_gen || data.state != CameraSessionState::Interrupted
                {
                    return;
                }
                let Some(active) = data.interruption else {
                    return;
                };
                if active.from_background {
                    return;
                }
                if data.config.pause_in_background && is_backgrounded() {
                    data.generation = data.generation.wrapping_add(1);
                    data.interruption = Some(ActiveInterruption {
                        resume_state: active.resume_state,
                        from_background: true,
                    });
                    ResumeOutcome::DeferToBackground {
                        capture: data.capture.take(),
                        lease: data.lease.take(),
                        observers: data.snapshot_observers(),
                    }
                } else {
                    let target = active.resume_state;
                    data.interruption = None;
                    data.state = target;
                    ResumeOutcome::Resume(target, data.snapshot_observers())
                }
            };
            match outcome {
                ResumeOutcome::Resume(target, observers) => {
                    emit_to(
                        &observers,
                        CameraSessionEvent::State(CameraStateEvent::new(
                            CameraSessionState::Interrupted,
                            target,
                        )),
                    );
                    emit_to(
                        &observers,
                        CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(false, reason)),
                    );
                }
                ResumeOutcome::DeferToBackground {
                    capture,
                    lease,
                    observers,
                } => {
                    if let Some(capture) = capture {
                        capture.stop_sync();
                    }
                    drop(lease);
                    emit_to(
                        &observers,
                        CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
                            true,
                            InterruptionReason::Background,
                        )),
                    );
                }
            }
        }
        BackendSessionEvent::Error(error) => {
            let (previous, released, observers) = {
                let mut data = inner.lock_data();
                if data.generation != expected_gen || data.state == CameraSessionState::Closed {
                    return;
                }
                let previous = data.state;
                data.generation = data.generation.wrapping_add(1);
                data.state = CameraSessionState::Idle;
                let released = data.clear_active_hardware();
                let observers = data.snapshot_observers();
                (previous, released, observers)
            };
            released.release_sync();
            if previous != CameraSessionState::Idle {
                emit_to(
                    &observers,
                    CameraSessionEvent::State(CameraStateEvent::new(
                        previous,
                        CameraSessionState::Idle,
                    )),
                );
            }
            emit_to(
                &observers,
                CameraSessionEvent::Error(CameraErrorEvent::from_error(&error)),
            );
        }
    }
}
