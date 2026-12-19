use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Poll, Waker};

use nsh_core::element::{
    Arg, CallCx, Callback, Class, EngineId, Instance, JsError, JsHost, JsIn, JsOwned, JsValue,
    Local, Owner, PropEnum, PropError, Ret, Stop, System, TsTypes, class, create_root, engine_id,
};
use nsh_core::platform::Lifecycle;
use nsh_core::prelude::{effect, lifecycle, spawn, untracked};

use crate::backend::{
    BackendSessionEvent, BackendSubscription, CameraBackend, CaptureHandle, CaptureStartRequest,
    active_backend, is_surface_supported,
};
use crate::camera::CameraSubscription;
use crate::error::{CameraError, CameraErrorKind};
use crate::format::{CameraSessionConfig, ResolvedCaptureConfig, select_camera_format};
use crate::types::{
    Authorization, CameraDevice, CameraErrorEvent, CameraFormat, CameraInterruptedEvent,
    CameraSessionEvent, CameraSessionState, CameraStateEvent, ExposureMode, FocusMode,
    InterruptionReason, TorchMode,
};

type SessionObserver = Arc<dyn Fn(CameraSessionEvent) + Send + Sync>;
type DirectSessionListener = Rc<dyn Fn(CameraSessionEvent)>;

thread_local! {
    static DIRECT_SESSION_LISTENERS: RefCell<HashMap<u64, DirectSessionListener>> =
        RefCell::new(HashMap::new());
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_LEASE_TOKEN: AtomicU64 = AtomicU64::new(1);
static NEXT_DIRECT_SESSION_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

type DeviceLeaseMap = HashMap<(usize, String), (u64, u64)>;

static DEVICE_LEASES: OnceLock<Mutex<DeviceLeaseMap>> = OnceLock::new();

fn device_leases() -> &'static Mutex<DeviceLeaseMap> {
    DEVICE_LEASES.get_or_init(|| Mutex::new(HashMap::new()))
}

struct DeviceLease {
    backend_id: usize,
    device_id: String,
    token: u64,
}

impl DeviceLease {
    fn acquire(backend_id: usize, device_id: &str, session_id: u64) -> Result<Self, CameraError> {
        let mut map = device_leases()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (backend_id, device_id.to_owned());
        if let Some(&(owner_session, _)) = map.get(&key)
            && owner_session != session_id
        {
            return Err(CameraError::new(
                CameraErrorKind::Busy,
                format!("camera device `{device_id}` is already in use by another session"),
            ));
        }
        let token = NEXT_LEASE_TOKEN.fetch_add(1, Ordering::Relaxed);
        map.insert(key, (session_id, token));
        Ok(Self {
            backend_id,
            device_id: device_id.to_owned(),
            token,
        })
    }
}

impl Drop for DeviceLease {
    fn drop(&mut self) {
        let mut map = device_leases()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (self.backend_id, self.device_id.clone());
        if let Some(&(_, current_token)) = map.get(&key)
            && current_token == self.token
        {
            map.remove(&key);
        }
    }
}

struct SessionEventChannel {
    state: Mutex<SessionEventChannelState>,
}

struct SessionEventChannelState {
    queue: VecDeque<CameraSessionEvent>,
    closed: bool,
    waker: Option<Waker>,
}

impl SessionEventChannel {
    fn new() -> Self {
        Self {
            state: Mutex::new(SessionEventChannelState {
                queue: VecDeque::new(),
                closed: false,
                waker: None,
            }),
        }
    }

    fn push(&self, event: CameraSessionEvent) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return;
            }
            state.queue.push_back(event);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn close(&self) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            state.queue.clear();
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    async fn next(&self) -> Option<CameraSessionEvent> {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(event) = state.queue.pop_front() {
                return Poll::Ready(Some(event));
            }
            if state.closed {
                return Poll::Ready(None);
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveInterruption {
    reason: InterruptionReason,
    resume_state: CameraSessionState,
    from_background: bool,
}

struct StopFlag {
    state: Mutex<(bool, Option<Waker>)>,
}

impl StopFlag {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, None)),
        }
    }

    fn notify(&self) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.0 = true;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    async fn wait(&self) {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.0 {
                return Poll::Ready(());
            }
            state.1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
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
    backend: Option<Arc<dyn CameraBackend>>,
    device: Option<CameraDevice>,
    format: Option<CameraFormat>,
    fps: Option<f64>,
    zoom: f64,
    torch: TorchMode,
    exposure_bias: f64,
    focus_mode: FocusMode,
    exposure_mode: ExposureMode,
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
            backend: None,
            device: None,
            format: None,
            fps: None,
            zoom: 1.0,
            torch: TorchMode::Off,
            exposure_bias: 0.0,
            focus_mode: FocusMode::ContinuousAuto,
            exposure_mode: ExposureMode::ContinuousAuto,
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

    fn reset_controls_to_defaults(&mut self) {
        self.zoom = 1.0;
        self.torch = TorchMode::Off;
        self.exposure_bias = 0.0;
        self.focus_mode = FocusMode::ContinuousAuto;
        self.exposure_mode = ExposureMode::ContinuousAuto;
    }

    fn clamp_controls_for_device(&mut self, device: &CameraDevice) {
        let min_zoom = device.min_zoom.min(device.max_zoom);
        let max_zoom = device.min_zoom.max(device.max_zoom);
        if min_zoom.is_finite() && max_zoom.is_finite() {
            self.zoom = self.zoom.clamp(min_zoom, max_zoom);
        }
        if !device.has_torch {
            self.torch = TorchMode::Off;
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
    }

    fn clear_active_hardware(&mut self) -> ReleasedHardware {
        self.device = None;
        self.format = None;
        self.fps = None;
        self.interruption = None;
        self.reset_controls_to_defaults();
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

struct SessionInner {
    session_id: u64,
    data: Mutex<SessionData>,
}

impl SessionInner {
    fn lock_data(&self) -> std::sync::MutexGuard<'_, SessionData> {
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

    fn close_sync(&self) {
        let (transition, released, watcher, observers) = {
            let mut data = self.lock_data();
            if data.state == CameraSessionState::Closed {
                return;
            }
            let previous = data.state;
            data.generation = data.generation.wrapping_add(1);
            data.state = CameraSessionState::Closed;
            let released = data.clear_active_hardware();
            let watcher = data.lifecycle_watcher.take().map(|(_, flag)| flag);
            let observers = data.snapshot_observers();
            (
                CameraStateEvent::new(previous, CameraSessionState::Closed),
                released,
                watcher,
                observers,
            )
        };
        if let Some(flag) = watcher {
            flag.notify();
        }
        released.release_sync();
        emit_to(&observers, CameraSessionEvent::State(transition));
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
            .field("device", &data.device.as_ref().map(|d| d.id.as_str()))
            .field("format", &data.format)
            .field("fps", &data.fps)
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

    /// Returns the current lifecycle state snapshot without accessing NSH's reactive graph.
    pub fn state(&self) -> CameraSessionState {
        self.inner.lock_data().state
    }

    /// Returns a snapshot of the active [`CameraDevice`], or `None` when idle or closed.
    pub fn device(&self) -> Option<CameraDevice> {
        self.inner.lock_data().device.clone()
    }

    /// Returns a snapshot of the active [`CameraFormat`], or `None` when idle or closed.
    pub fn format(&self) -> Option<CameraFormat> {
        self.inner.lock_data().format
    }

    /// Returns the active capture frame rate in frames per second, or `None` when idle or closed.
    pub fn fps(&self) -> Option<f64> {
        self.inner.lock_data().fps
    }

    /// Returns the current zoom factor snapshot.
    pub fn zoom(&self) -> f64 {
        self.inner.lock_data().zoom
    }

    /// Returns the current [`TorchMode`] snapshot.
    pub fn torch(&self) -> TorchMode {
        self.inner.lock_data().torch
    }

    /// Returns the current exposure bias snapshot in EV stops.
    pub fn exposure_bias(&self) -> f64 {
        self.inner.lock_data().exposure_bias
    }

    /// Returns the current [`FocusMode`] snapshot.
    pub fn focus_mode(&self) -> FocusMode {
        self.inner.lock_data().focus_mode
    }

    /// Returns the current [`ExposureMode`] snapshot.
    pub fn exposure_mode(&self) -> ExposureMode {
        self.inner.lock_data().exposure_mode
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
        let (my_gen, capture) = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Paused => return Ok(()),
                CameraSessionState::Running => {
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
                        format!("cannot pause camera session while {state:?}"),
                    ));
                }
            }
        };

        if let Err(error) = capture.set_paused(true).await {
            self.emit_error_if_current(my_gen, &error);
            return Err(error);
        }

        let (transition, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state != CameraSessionState::Running {
                return Err(superseded_error());
            }
            data.state = CameraSessionState::Paused;
            (
                CameraStateEvent::new(CameraSessionState::Running, CameraSessionState::Paused),
                data.snapshot_observers(),
            )
        };
        emit_to(&observers, CameraSessionEvent::State(transition));
        Ok(())
    }

    /// Resumes capture from [`CameraSessionState::Paused`] back to [`CameraSessionState::Running`].
    pub async fn resume(&self) -> Result<(), CameraError> {
        let (my_gen, capture) = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Running => return Ok(()),
                CameraSessionState::Paused => {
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
                        format!("cannot resume camera session while {state:?}"),
                    ));
                }
            }
        };

        if let Err(error) = capture.set_paused(false).await {
            self.emit_error_if_current(my_gen, &error);
            return Err(error);
        }

        let (transition, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state != CameraSessionState::Paused {
                return Err(superseded_error());
            }
            data.state = CameraSessionState::Running;
            (
                CameraStateEvent::new(CameraSessionState::Paused, CameraSessionState::Running),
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
                        active_device_id: data.device.as_ref().map(|d| d.id.clone()),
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
            if let Some(capture) = capture
                && let Err(error) = capture.reconfigure(resolved.format, resolved.fps).await
            {
                self.emit_error_if_current(my_gen, &error);
                return Err(error);
            }
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                return Err(superseded_error());
            }
            data.config = config;
            data.device = Some(resolved.device.clone());
            data.format = Some(resolved.format);
            data.fps = Some(resolved.fps);
            data.clamp_controls_for_device(&resolved.device);
            return Ok(());
        }

        self.replace_active_device(backend, config, resolved, current_state, current_gen)
            .await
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
                data.device.as_ref().map(|d| d.id.clone()),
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
        let (transition, released, watcher, observers) = {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return;
            }
            let previous = data.state;
            data.generation = data.generation.wrapping_add(1);
            data.state = CameraSessionState::Closed;
            let released = data.clear_active_hardware();
            let watcher = data.lifecycle_watcher.take().map(|(_, flag)| flag);
            let observers = data.snapshot_observers();
            (
                CameraStateEvent::new(previous, CameraSessionState::Closed),
                released,
                watcher,
                observers,
            )
        };
        if let Some(flag) = watcher {
            flag.notify();
        }
        released.release_async().await;
        emit_to(&observers, CameraSessionEvent::State(transition));
    }

    /// Subscribes `listener` to all [`CameraSessionEvent`] notifications on this session.
    pub fn on_event(&self, listener: impl Fn(CameraSessionEvent) + 'static) -> CameraSubscription {
        if engine_id().is_some() {
            let cancelled = Arc::new(AtomicBool::new(false));
            let channel = Arc::new(SessionEventChannel::new());
            let observer_channel = channel.clone();
            let observer_id = self.inner.add_observer(Arc::new(move |event| {
                observer_channel.push(event);
            }));

            let inner_weak = Arc::downgrade(&self.inner);
            let task_cancelled = cancelled.clone();
            let task_channel = channel.clone();
            spawn(async move {
                while let Some(event) = task_channel.next().await {
                    if task_cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    listener(event);
                }
                if let Some(inner) = inner_weak.upgrade() {
                    inner.remove_observer(observer_id);
                }
            });

            let cancel_weak = Arc::downgrade(&self.inner);
            return CameraSubscription::new(move || {
                cancelled.store(true, Ordering::Release);
                channel.close();
                if let Some(inner) = cancel_weak.upgrade() {
                    inner.remove_observer(observer_id);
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
        let observer_id = self.inner.add_observer(Arc::new(move |event| {
            if std::thread::current().id() != owner_thread {
                return;
            }
            let callback = DIRECT_SESSION_LISTENERS
                .with(|listeners| listeners.borrow().get(&listener_id).cloned());
            if let Some(callback) = callback {
                callback(event);
            }
        }));
        let inner_weak = Arc::downgrade(&self.inner);
        CameraSubscription::new(move || {
            if let Some(inner) = inner_weak.upgrade() {
                inner.remove_observer(observer_id);
            }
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
            spawn(async move {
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
                                reason: InterruptionReason::Background,
                                resume_state: previous,
                                from_background: true,
                            });
                            let capture = data.capture.take();
                            let lease = data.lease.take();
                            let observers = data.snapshot_observers();
                            Some((previous, capture, lease, observers))
                        }
                        CameraSessionState::Starting => {
                            data.generation = data.generation.wrapping_add(1);
                            data.state = CameraSessionState::Interrupted;
                            data.interruption = Some(ActiveInterruption {
                                reason: InterruptionReason::Background,
                                resume_state: CameraSessionState::Running,
                                from_background: true,
                            });
                            let capture = data.capture.take();
                            let lease = data.lease.take();
                            let observers = data.snapshot_observers();
                            Some((CameraSessionState::Starting, capture, lease, observers))
                        }
                        _ => None,
                    }
                };
                if let Some((previous, capture, lease, observers)) = suspension {
                    if let Some(capture) = capture {
                        let _ = capture.stop().await;
                    }
                    drop(lease);
                    emit_to(
                        &observers,
                        CameraSessionEvent::State(CameraStateEvent::new(
                            previous,
                            CameraSessionState::Interrupted,
                        )),
                    );
                    emit_to(
                        &observers,
                        CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
                            true,
                            InterruptionReason::Background,
                        )),
                    );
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

        let in_background = config.pause_in_background
            && engine_id().is_some()
            && untracked(lifecycle) == Lifecycle::Background;
        if in_background {
            let device_sub = self.subscribe_active_device(&backend, resolved.device.id.clone());
            let (transition, observers) = {
                let mut data = self.inner.lock_data();
                if data.generation != my_gen || data.state == CameraSessionState::Closed {
                    drop(data);
                    device_sub.cancel();
                    return Err(superseded_error());
                }
                let previous = data.state;
                data.state = CameraSessionState::Interrupted;
                data.backend = Some(backend);
                data.device = Some(resolved.device.clone());
                data.format = Some(resolved.format);
                data.fps = Some(resolved.fps);
                data.device_subscription = Some(device_sub);
                data.interruption = Some(ActiveInterruption {
                    reason: InterruptionReason::Background,
                    resume_state: target_state,
                    from_background: true,
                });
                data.clamp_controls_for_device(&resolved.device);
                (
                    CameraStateEvent::new(previous, CameraSessionState::Interrupted),
                    data.snapshot_observers(),
                )
            };
            emit_to(&observers, CameraSessionEvent::State(transition));
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
                    true,
                    InterruptionReason::Background,
                )),
            );
            return Ok(());
        }

        let lease = match DeviceLease::acquire(
            backend.backend_id(),
            &resolved.device.id,
            self.inner.session_id,
        ) {
            Ok(lease) => lease,
            Err(error) => return self.fail_start_if_current(my_gen, error),
        };

        {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                drop(lease);
                return Err(superseded_error());
            }
            data.lease = Some(lease);
            data.backend = Some(backend.clone());
        }

        let observer = self.make_backend_event_observer(my_gen);
        let start_result = backend
            .start_capture(
                CaptureStartRequest {
                    device_id: resolved.device.id.clone(),
                    format: resolved.format,
                    fps: resolved.fps,
                },
                observer,
            )
            .await;

        let capture = match start_result {
            Ok(capture) => capture,
            Err(error) => return self.fail_start_if_current(my_gen, error),
        };

        if !self.is_current_generation(my_gen) {
            capture.stop_sync();
            return Err(superseded_error());
        }

        if target_state == CameraSessionState::Paused {
            if let Err(error) = capture.set_paused(true).await {
                capture.stop_sync();
                return self.fail_start_if_current(my_gen, error);
            }
            if !self.is_current_generation(my_gen) {
                capture.stop_sync();
                return Err(superseded_error());
            }
        }

        let device_sub = self.subscribe_active_device(&backend, resolved.device.id.clone());

        let (transition, old_sub, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                device_sub.cancel();
                capture.stop_sync();
                return Err(superseded_error());
            }
            let previous = data.state;
            data.state = target_state;
            data.device = Some(resolved.device.clone());
            data.format = Some(resolved.format);
            data.fps = Some(resolved.fps);
            data.capture = Some(capture);
            let old_sub = data.device_subscription.replace(device_sub);
            data.interruption = None;
            data.clamp_controls_for_device(&resolved.device);
            (
                CameraStateEvent::new(previous, target_state),
                old_sub,
                data.snapshot_observers(),
            )
        };

        if let Some(old_sub) = old_sub {
            old_sub.cancel();
        }
        emit_to(&observers, CameraSessionEvent::State(transition));
        if let Some(reason) = ended_interruption {
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(false, reason)),
            );
        }
        Ok(())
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

        let (my_gen, old_released) = {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                drop(data);
                drop(new_lease);
                return Err(closed_error());
            }
            if data.generation != expected_gen {
                drop(data);
                drop(new_lease);
                return Err(superseded_error());
            }
            data.generation = data.generation.wrapping_add(1);
            let my_gen = data.generation;
            let old_released = ReleasedHardware {
                capture: data.capture.take(),
                lease: data.lease.replace(new_lease),
                device_subscription: data.device_subscription.take(),
            };
            data.backend = Some(backend.clone());
            (my_gen, old_released)
        };

        old_released.release_async().await;

        let observer = self.make_backend_event_observer(my_gen);
        let capture = match backend
            .start_capture(
                CaptureStartRequest {
                    device_id: resolved.device.id.clone(),
                    format: resolved.format,
                    fps: resolved.fps,
                },
                observer,
            )
            .await
        {
            Ok(capture) => capture,
            Err(error) => return self.fail_start_if_current(my_gen, error),
        };

        if !self.is_current_generation(my_gen) {
            capture.stop_sync();
            return Err(superseded_error());
        }

        if target_state == CameraSessionState::Paused {
            if let Err(error) = capture.set_paused(true).await {
                capture.stop_sync();
                return self.fail_start_if_current(my_gen, error);
            }
            if !self.is_current_generation(my_gen) {
                capture.stop_sync();
                return Err(superseded_error());
            }
        }

        let device_sub = self.subscribe_active_device(&backend, resolved.device.id.clone());

        {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                device_sub.cancel();
                capture.stop_sync();
                return Err(superseded_error());
            }
            data.config = next_config;
            data.device = Some(resolved.device.clone());
            data.format = Some(resolved.format);
            data.fps = Some(resolved.fps);
            data.capture = Some(capture);
            data.device_subscription = Some(device_sub);
            data.clamp_controls_for_device(&resolved.device);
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

    fn make_backend_event_observer(
        &self,
        expected_gen: u64,
    ) -> crate::backend::SessionEventObserver {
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
            CameraSessionState::Running
                | CameraSessionState::Paused
                | CameraSessionState::Interrupted
        ) {
            return;
        }
        let active_matches = data
            .device
            .as_ref()
            .is_some_and(|device| device.id == watched_id);
        if !active_matches {
            return;
        }
        if let Some(updated) = devices.iter().find(|device| device.id == watched_id) {
            data.device = Some(updated.clone());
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
            let outcome = {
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
                    reason,
                    resume_state: previous,
                    from_background: false,
                });
                (previous, data.snapshot_observers())
            };
            emit_to(
                &outcome.1,
                CameraSessionEvent::State(CameraStateEvent::new(
                    outcome.0,
                    CameraSessionState::Interrupted,
                )),
            );
            emit_to(
                &outcome.1,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(true, reason)),
            );
        }
        BackendSessionEvent::InterruptionEnded { reason } => {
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
                let target = active.resume_state;
                data.interruption = None;
                data.state = target;
                (target, data.snapshot_observers())
            };
            emit_to(
                &outcome.1,
                CameraSessionEvent::State(CameraStateEvent::new(
                    CameraSessionState::Interrupted,
                    outcome.0,
                )),
            );
            emit_to(
                &outcome.1,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(false, reason)),
            );
        }
        BackendSessionEvent::Error(error) => {
            let outcome = {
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
            outcome.1.release_sync();
            if outcome.0 != CameraSessionState::Idle {
                emit_to(
                    &outcome.2,
                    CameraSessionEvent::State(CameraStateEvent::new(
                        outcome.0,
                        CameraSessionState::Idle,
                    )),
                );
            }
            emit_to(
                &outcome.2,
                CameraSessionEvent::Error(CameraErrorEvent::from_error(&error)),
            );
        }
    }
}

impl JsValue for CameraSession {
    fn ts_type(types: &mut TsTypes) -> String {
        types.class(<js::CameraSession as Class>::DEF)
    }

    fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
        let instance = <Instance<js::CameraSession> as Arg>::from_js(value)?;
        if instance.is_disposed() {
            return Err(PropError("CameraSession is disposed".to_owned()));
        }
        Ok(instance.with(|session| session.handle().clone()))
    }

    fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
        Ret::into_js(
            Instance::new(js::CameraSession::from_handle(self.clone())),
            host,
        )
    }
}

pub(crate) mod js {
    use super::*;

    type CancelFn = Rc<dyn Fn()>;

    #[derive(Default)]
    struct JsCameraSessions {
        next_id: Cell<u64>,
        sessions: RefCell<Vec<(u64, Weak<SessionInner>)>>,
        subscriptions: RefCell<Vec<(u64, CancelFn)>>,
    }

    impl Local for JsCameraSessions {
        fn close(&self) {
            let subscriptions = std::mem::take(&mut *self.subscriptions.borrow_mut());
            for (_, cancel) in subscriptions {
                cancel();
            }
            let sessions = std::mem::take(&mut *self.sessions.borrow_mut());
            for (_, weak) in sessions {
                if let Some(inner) = weak.upgrade() {
                    inner.close_sync();
                }
            }
        }
    }

    pub struct StateEventTag;

    impl JsValue for StateEventTag {
        fn ts_type(_types: &mut TsTypes) -> String {
            "\"state\"".to_owned()
        }

        fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
            if value.as_string().as_deref() == Some("state") {
                Ok(Self)
            } else {
                Err(value.expected("\"state\""))
            }
        }

        fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
            "state".to_owned().to_js(host)
        }
    }

    pub struct ErrorEventTag;

    impl JsValue for ErrorEventTag {
        fn ts_type(_types: &mut TsTypes) -> String {
            "\"error\"".to_owned()
        }

        fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
            if value.as_string().as_deref() == Some("error") {
                Ok(Self)
            } else {
                Err(value.expected("\"error\""))
            }
        }

        fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
            "error".to_owned().to_js(host)
        }
    }

    pub struct InterruptedEventTag;

    impl JsValue for InterruptedEventTag {
        fn ts_type(_types: &mut TsTypes) -> String {
            "\"interrupted\"".to_owned()
        }

        fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
            if value.as_string().as_deref() == Some("interrupted") {
                Ok(Self)
            } else {
                Err(value.expected("\"interrupted\""))
            }
        }

        fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
            "interrupted".to_owned().to_js(host)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PropEnum)]
    pub enum SessionEventKind {
        State,
        Error,
        Interrupted,
    }

    #[derive(Debug, Clone)]
    pub enum JsEventPayload {
        State(CameraStateEvent),
        Error(CameraErrorEvent),
        Interrupted(CameraInterruptedEvent),
    }

    impl JsValue for JsEventPayload {
        fn ts_type(types: &mut TsTypes) -> String {
            format!(
                "{} | {} | {}",
                <CameraStateEvent as JsValue>::ts_type(types),
                <CameraErrorEvent as JsValue>::ts_type(types),
                <CameraInterruptedEvent as JsValue>::ts_type(types),
            )
        }

        fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
            Err(value.expected("a camera session event payload"))
        }

        fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
            match self {
                Self::State(event) => event.to_js(host),
                Self::Error(event) => event.to_js(host),
                Self::Interrupted(event) => event.to_js(host),
            }
        }
    }

    /// Stateful owner of a configured or running camera capture pipeline.
    ///
    /// Owns hardware capture, format selection, lifecycle state, snapshots, and events
    /// independently of any mounted preview view. Call `close()` or `dispose()` to release
    /// camera hardware immediately.
    #[class]
    pub struct CameraSession {
        session: super::CameraSession,
        owns_close_on_drop: bool,
        local_id: Option<(u64, std::rc::Weak<JsCameraSessions>)>,
        next_sub_id: Cell<u64>,
        subscriptions: Rc<RefCell<Vec<(u64, CancelFn)>>>,
    }

    impl CameraSession {
        pub(super) fn from_handle(session: super::CameraSession) -> Self {
            Self {
                session,
                owns_close_on_drop: false,
                local_id: None,
                next_sub_id: Cell::new(1),
                subscriptions: Rc::new(RefCell::new(Vec::new())),
            }
        }

        pub(super) fn handle(&self) -> &super::CameraSession {
            &self.session
        }

        fn clone_handle(this: &Instance<Self>) -> Result<super::CameraSession, JsError> {
            if this.is_disposed() {
                return Err(JsError::Type("CameraSession is disposed".to_owned()));
            }
            Ok(this.with(|session| session.session.clone()))
        }
    }

    impl Drop for CameraSession {
        fn drop(&mut self) {
            let active = std::mem::take(&mut *self.subscriptions.borrow_mut());
            for (_, cancel) in active {
                cancel();
            }
            if let Some((id, locals)) = self.local_id.take()
                && let Some(locals) = locals.upgrade()
            {
                locals
                    .sessions
                    .borrow_mut()
                    .retain(|(entry_id, _)| *entry_id != id);
            }
            if self.owns_close_on_drop {
                self.session.inner.close_sync();
            }
        }
    }

    #[class]
    impl CameraSession {
        /// Creates a new `CameraSession` with optional `config`.
        pub fn new(config: Option<CameraSessionConfig>, sys: System) -> Self {
            let session = super::CameraSession::new(config.unwrap_or_default());
            let locals = sys.locals.get::<JsCameraSessions>();
            let id = locals.next_id.get();
            locals.next_id.set(id.wrapping_add(1));
            locals
                .sessions
                .borrow_mut()
                .push((id, Arc::downgrade(&session.inner)));
            Self {
                session,
                owns_close_on_drop: true,
                local_id: Some((id, Rc::downgrade(&locals))),
                next_sub_id: Cell::new(1),
                subscriptions: Rc::new(RefCell::new(Vec::new())),
            }
        }

        /// Current lifecycle state snapshot.
        #[getter]
        pub fn state(&self) -> CameraSessionState {
            self.session.state()
        }

        /// Active `CameraDevice` snapshot, or `null` when idle or closed.
        #[getter]
        pub fn device(&self) -> Option<CameraDevice> {
            self.session.device()
        }

        /// Active `CameraFormat` snapshot, or `null` when idle or closed.
        #[getter]
        pub fn format(&self) -> Option<CameraFormat> {
            self.session.format()
        }

        /// Active capture frame rate in frames per second, or `null` when idle or closed.
        #[getter]
        pub fn fps(&self) -> Option<f64> {
            self.session.fps()
        }

        /// Current zoom factor snapshot.
        #[getter]
        pub fn zoom(&self) -> f64 {
            self.session.zoom()
        }

        /// Current torch mode snapshot.
        #[getter]
        pub fn torch(&self) -> TorchMode {
            self.session.torch()
        }

        /// Current exposure bias snapshot in EV stops.
        #[getter]
        pub fn exposure_bias(&self) -> f64 {
            self.session.exposure_bias()
        }

        /// Current focus mode snapshot.
        #[getter]
        pub fn focus_mode(&self) -> FocusMode {
            self.session.focus_mode()
        }

        /// Current exposure mode snapshot.
        #[getter]
        pub fn exposure_mode(&self) -> ExposureMode {
            self.session.exposure_mode()
        }

        /// Starts capture asynchronously without implicitly prompting for camera authorization.
        pub async fn start(this: Instance<Self>) -> Result<(), JsError> {
            let session = Self::clone_handle(&this)?;
            session.start().await.map_err(JsError::from)
        }

        /// Stops capture asynchronously and releases the active device back to `idle`.
        pub async fn stop(this: Instance<Self>) -> Result<(), JsError> {
            let session = Self::clone_handle(&this)?;
            session.stop().await.map_err(JsError::from)
        }

        /// Transitions capture to `paused` while keeping hardware warm.
        pub async fn pause(this: Instance<Self>) -> Result<(), JsError> {
            let session = Self::clone_handle(&this)?;
            session.pause().await.map_err(JsError::from)
        }

        /// Resumes capture from `paused` back to `running`.
        pub async fn resume(this: Instance<Self>) -> Result<(), JsError> {
            let session = Self::clone_handle(&this)?;
            session.resume().await.map_err(JsError::from)
        }

        /// Updates session configuration and applies it immediately when capturing.
        pub async fn configure(
            this: Instance<Self>,
            config: CameraSessionConfig,
        ) -> Result<(), JsError> {
            let session = Self::clone_handle(&this)?;
            session.configure(config).await.map_err(JsError::from)
        }

        /// Switches capture to the explicit `CameraDevice` identified by `deviceId`.
        pub async fn switch_device(this: Instance<Self>, device_id: String) -> Result<(), JsError> {
            let session = Self::clone_handle(&this)?;
            session
                .switch_device(device_id)
                .await
                .map_err(JsError::from)
        }

        /// Permanently closes the session and releases hardware immediately (idempotent).
        pub async fn close(this: Instance<Self>) {
            if this.is_disposed() {
                return;
            }
            let session = this.with(|session| session.session.clone());
            session.close().await;
        }

        /// Subscribes `listener` to `state`, `error`, or `interrupted` session events and returns an unsubscribe function.
        #[overload(fn(event: StateEventTag, #[args(event)] listener: Callback<CameraStateEvent>) -> Stop)]
        #[overload(fn(event: ErrorEventTag, #[args(event)] listener: Callback<CameraErrorEvent>) -> Stop)]
        #[overload(fn(event: InterruptedEventTag, #[args(event)] listener: Callback<CameraInterruptedEvent>) -> Stop)]
        pub fn on(
            &self,
            event: SessionEventKind,
            #[args(event)] listener: Callback<JsEventPayload>,
            sys: System,
            cx: CallCx<'_>,
        ) -> Stop {
            let cancelled = Arc::new(AtomicBool::new(false));
            let channel = Arc::new(SessionEventChannel::new());
            let observer_channel = channel.clone();
            let observer_id = self.session.inner.add_observer(Arc::new(move |ev| {
                let matches = matches!(
                    (event, &ev),
                    (SessionEventKind::State, CameraSessionEvent::State(_))
                        | (SessionEventKind::Error, CameraSessionEvent::Error(_))
                        | (
                            SessionEventKind::Interrupted,
                            CameraSessionEvent::Interrupted(_)
                        )
                );
                if matches {
                    observer_channel.push(ev);
                }
            }));

            let inner_weak = Arc::downgrade(&self.session.inner);
            let cancel_core: CancelFn = Rc::new({
                let cancelled = cancelled.clone();
                let channel = channel.clone();
                let inner_weak = inner_weak.clone();
                move || {
                    cancelled.store(true, Ordering::Release);
                    channel.close();
                    if let Some(inner) = inner_weak.upgrade() {
                        inner.remove_observer(observer_id);
                    }
                }
            });

            let sub_id = self.next_sub_id.get();
            self.next_sub_id.set(sub_id.wrapping_add(1));
            self.subscriptions
                .borrow_mut()
                .push((sub_id, cancel_core.clone()));

            let locals = sys.locals.get::<JsCameraSessions>();
            let local_sub_id = locals.next_id.get();
            locals.next_id.set(local_sub_id.wrapping_add(1));
            locals
                .subscriptions
                .borrow_mut()
                .push((local_sub_id, cancel_core.clone()));

            cx.start(async move {
                spawn(async move {
                    while let Some(ev) = channel.next().await {
                        if cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        let payload = match ev {
                            CameraSessionEvent::State(state) => JsEventPayload::State(state),
                            CameraSessionEvent::Error(error) => JsEventPayload::Error(error),
                            CameraSessionEvent::Interrupted(interrupted) => {
                                JsEventPayload::Interrupted(interrupted)
                            }
                        };
                        listener.post(payload);
                    }
                    if let Some(inner) = inner_weak.upgrade() {
                        inner.remove_observer(observer_id);
                    }
                });
            });

            let weak_subs = Rc::downgrade(&self.subscriptions);
            let weak_locals = Rc::downgrade(&locals);
            Stop::new(move || {
                cancel_core();
                if let Some(subs) = weak_subs.upgrade() {
                    subs.borrow_mut()
                        .retain(|(entry_id, _)| *entry_id != sub_id);
                }
                if let Some(locals) = weak_locals.upgrade() {
                    locals
                        .subscriptions
                        .borrow_mut()
                        .retain(|(entry_id, _)| *entry_id != local_sub_id);
                }
            })
        }
    }
}
