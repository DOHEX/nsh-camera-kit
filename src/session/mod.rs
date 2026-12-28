mod consumers;
mod controls;
mod events;
pub(crate) mod js;
mod lease;
mod lifecycle;
mod ownership;
mod pause;
mod preview;

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use nsh_core::element::{EngineId, Owner, create_root, engine_id};
use nsh_core::platform::Lifecycle;
use nsh_core::prelude::{effect, lifecycle, spawn, untracked};

use self::consumers::FrameConsumers;
pub use self::consumers::{FrameConsumerOptions, FrameSubscription};
use self::controls::{ControlCommand, ControlState, requested_stabilization};
use self::events::{EngineEventHub, EngineEventPump, EventDispatcher, SessionEvents};
use self::lifecycle::{LifecycleState, OpenedCapture, ReleasedHardware, preflight_access};
use self::ownership::{
    CaptureAttempt, CaptureOwnership, DeviceWatch, ReleasedCapture, StagedCapture,
};
use self::pause::{HardwarePauseState, PendingPause};
pub(crate) use self::preview::{PreviewAttachmentHandle, PreviewSnapshot, PreviewUpdates};
use self::preview::{PreviewNotification, SessionPreviews, emit_preview};
use crate::backend::{
    BackendSessionEvent, BackendSubscription, CameraBackend, CaptureHandle, FrameSink,
    PreferredPixelFormat, PreviewAttachment, PreviewViewId, SessionEventObserver, active_backend,
    is_surface_supported,
};
use crate::camera::{CameraSubscription, EventReceiver};
use crate::channel::{OneShot, StopFlag};
use crate::error::{CameraError, CameraErrorKind};
use crate::format::{CameraSessionConfig, ResolvedCaptureConfig, select_camera_format};
use crate::frame::Frame;
use crate::geometry::{CameraViewFit, CameraViewMirror};
use crate::types::{
    CameraControlsEvent, CameraDevice, CameraErrorEvent, CameraFormat, CameraInterruptedEvent,
    CameraSessionEvent, CameraSessionState, CameraStateEvent, ExposureMode, FocusMode,
    InterruptionReason, NormalizedPoint, StabilizationMode, TorchMode,
};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveInterruption {
    resume_state: CameraSessionState,
    from_background: bool,
    reconfigure_on_resume: bool,
    recovering_reason: Option<InterruptionReason>,
}

impl ActiveInterruption {
    const fn new(resume_state: CameraSessionState, from_background: bool) -> Self {
        Self {
            resume_state,
            from_background,
            reconfigure_on_resume: false,
            recovering_reason: None,
        }
    }
}

struct PendingSwitchWaiter {
    target_state: CameraSessionState,
    slot: Arc<OneShot<Result<(), CameraError>>>,
}

struct PendingSwitch {
    generation: u64,
    target_state: CameraSessionState,
    waiters: Vec<PendingSwitchWaiter>,
}

impl PendingSwitch {
    fn new(generation: u64, target_state: CameraSessionState) -> Self {
        Self {
            generation,
            target_state,
            waiters: Vec::new(),
        }
    }

    fn settle_all(self, result: Result<(), CameraError>) {
        for waiter in self.waiters {
            waiter.slot.resolve(result.clone());
        }
    }

    fn update_target(
        &mut self,
        target_state: CameraSessionState,
    ) -> (
        Arc<OneShot<Result<(), CameraError>>>,
        Vec<PendingSwitchWaiter>,
    ) {
        let mut superseded = Vec::new();
        if self.target_state != target_state {
            self.target_state = target_state;
            let mut kept = Vec::new();
            for waiter in self.waiters.drain(..) {
                if waiter.target_state == target_state {
                    kept.push(waiter);
                } else {
                    superseded.push(waiter);
                }
            }
            self.waiters = kept;
        }
        let slot = Arc::new(OneShot::new());
        self.waiters.push(PendingSwitchWaiter {
            target_state,
            slot: slot.clone(),
        });
        (slot, superseded)
    }
}

fn settle_waiters(waiters: Vec<PendingSwitchWaiter>, result: Result<(), CameraError>) {
    for waiter in waiters {
        waiter.slot.resolve(result.clone());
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
    lifecycle: LifecycleState,
    active: Option<ResolvedCaptureConfig>,
    controls: ControlState,
    ownership: CaptureOwnership,
    hardware_paused: HardwarePauseState,
    pending_pause: Option<PendingPause>,
    pending_switch: Option<PendingSwitch>,
    frame_consumers: FrameConsumers,
    interruption: Option<ActiveInterruption>,
    pending_startup_interruption: Option<InterruptionReason>,
    lifecycle_watcher: Option<(EngineId, Arc<StopFlag>)>,
}

impl SessionData {
    fn new(config: CameraSessionConfig) -> Self {
        Self {
            config,
            lifecycle: LifecycleState::new(),
            active: None,
            controls: ControlState::new(),
            ownership: CaptureOwnership::new(),
            hardware_paused: HardwarePauseState::Known(false),
            pending_pause: None,
            pending_switch: None,
            frame_consumers: FrameConsumers::new(),
            interruption: None,
            pending_startup_interruption: None,
            lifecycle_watcher: None,
        }
    }

    fn update_ownership<T>(
        &mut self,
        always_reset_paused: bool,
        update: impl FnOnce(&mut CaptureOwnership) -> T,
    ) -> T {
        let previous_epoch = self.ownership.capture_epoch();
        let output = update(&mut self.ownership);
        let epoch_changed = self.ownership.capture_epoch() != previous_epoch;
        if epoch_changed {
            self.controls.reset_ordering();
        }
        if always_reset_paused || epoch_changed {
            self.hardware_paused = HardwarePauseState::Known(false);
        }
        output
    }

    fn stage_attempt(&mut self, attempt: CaptureAttempt) -> ReleasedCapture {
        self.update_ownership(false, |ownership| ownership.stage_attempt(attempt))
    }

    fn watch_only(&mut self, watch: DeviceWatch) -> ReleasedCapture {
        self.update_ownership(false, |ownership| ownership.watch_only(watch))
    }

    fn commit_capture(
        &mut self,
        staged: StagedCapture,
        applied_paused: bool,
    ) -> Result<Arc<dyn CaptureHandle>, StagedCapture> {
        let installed =
            self.update_ownership(false, |ownership| ownership.commit_capture(staged))?;
        self.hardware_paused = HardwarePauseState::Known(applied_paused);
        Ok(installed)
    }

    fn release_hardware_keep_watch(&mut self) -> ReleasedCapture {
        self.update_ownership(true, CaptureOwnership::release_hardware_keep_watch)
    }

    fn release_all_ownership(&mut self) -> ReleasedCapture {
        self.update_ownership(true, CaptureOwnership::release_all)
    }

    fn release_hardware(&mut self, capture: ReleasedCapture) -> ReleasedHardware {
        ReleasedHardware {
            capture,
            pending_switch: self.pending_switch.take(),
            pending_pause: self.pending_pause.take(),
        }
    }

    fn pending_target_state(
        &self,
        generation: u64,
        fallback: CameraSessionState,
    ) -> CameraSessionState {
        self.pending_switch
            .as_ref()
            .filter(|pending| pending.generation == generation)
            .map_or(fallback, |pending| pending.target_state)
    }

    fn clear_active_hardware(
        &mut self,
        previews: &SessionPreviews,
    ) -> (
        ReleasedHardware,
        Option<CameraControlsEvent>,
        Option<PreviewNotification>,
    ) {
        self.active = None;
        self.interruption = None;
        self.pending_startup_interruption = None;
        let controls_reset = self.controls.reset();
        let preview = previews.clear_active();
        let capture = self.release_all_ownership();
        let released = self.release_hardware(capture);
        (released, controls_reset, preview)
    }
}

struct PendingSwitchGuard<'a> {
    inner: &'a SessionInner,
    generation: u64,
    armed: bool,
}

impl<'a> PendingSwitchGuard<'a> {
    fn new(inner: &'a SessionInner, generation: u64) -> Self {
        Self {
            inner,
            generation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingSwitchGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let teardown = {
            let mut data = self.inner.lock_data();
            if !data.lifecycle.is_current(self.generation) || data.ownership.has_active_capture() {
                return;
            }
            if data
                .pending_switch
                .as_ref()
                .is_none_or(|pending| pending.generation != self.generation)
            {
                return;
            }
            data.abort_to_idle(self.inner.notifications())
        };
        let Some(teardown) = teardown else {
            return;
        };
        let previous = teardown.previous;
        teardown.finish_sync(previous);
    }
}

pub(crate) struct SessionInner {
    session_id: u64,
    preferred_pixel_format: Arc<PreferredPixelFormat>,
    previews: SessionPreviews,
    events: SessionEvents,
    data: Mutex<SessionData>,
}

impl SessionInner {
    fn lock_data(&self) -> MutexGuard<'_, SessionData> {
        self.data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn notify_previews_changed(&self) {
        let capture = self.lock_data().ownership.active_capture();
        if let Some(capture) = capture {
            capture.on_previews_changed();
        }
    }

    pub(super) fn detach_preview(&self, view_id: PreviewViewId) {
        if self.previews.detach(view_id) {
            self.notify_previews_changed();
        }
    }

    fn remove_frame_consumer(&self, id: u64) {
        let mut data = self.lock_data();
        data.frame_consumers.remove(id);
        self.preferred_pixel_format
            .set(data.frame_consumers.preferred_pixel_format());
    }

    fn lend_frame(&self, capture_token: u64, frame: &Frame<'_>) -> bool {
        let consumers = {
            let data = self.lock_data();
            if !data.lends_frames_from(capture_token) {
                return false;
            }
            data.frame_consumers.snapshot()
        };
        for consumer in consumers.iter() {
            consumer.offer(frame);
        }
        true
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        self.drop_close();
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

struct ThreadWaker(std::thread::Thread);

impl std::task::Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn drive_background_future(future: impl std::future::Future<Output = ()> + Send + 'static) {
    if engine_id().is_some() {
        spawn(future);
        return;
    }
    let mut future = Box::pin(future);
    let noop = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(noop);
    if future.as_mut().poll(&mut cx).is_ready() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("nsh-camera-kit-recovery".to_owned())
        .spawn(move || {
            let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
            let mut cx = std::task::Context::from_waker(&waker);
            while future.as_mut().poll(&mut cx).is_pending() {
                std::thread::park();
            }
        });
}

/// Stateful owner of a configured or running camera capture pipeline.
///
/// `CameraSession` owns the selected [`CameraDevice`], [`CameraFormat`], lifecycle transitions,
/// runtime hardware controls, event subscriptions, and registered Frame Consumers independently
/// of any mounted preview view. Dropping the last handle to a session immediately releases its
/// hardware resources.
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
            .field("state", &data.lifecycle.state())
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
                preferred_pixel_format: Arc::new(PreferredPixelFormat::new()),
                previews: SessionPreviews::new(),
                events: SessionEvents::new(),
                data: Mutex::new(SessionData::new(config)),
            }),
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.inner.session_id
    }

    pub(crate) fn attach_preview(
        &self,
        view_id: PreviewViewId,
        fit: CameraViewFit,
        mirror: CameraViewMirror,
    ) -> (PreviewSnapshot, PreviewUpdates, PreviewAttachmentHandle) {
        let subscription = self
            .inner
            .previews
            .subscribe_channel(view_id, Arc::downgrade(&self.inner));
        if self.inner.previews.attach(PreviewAttachment {
            view_id,
            fit,
            mirror,
        }) {
            self.inner.notify_previews_changed();
        }
        subscription
    }

    pub(crate) fn update_preview(
        &self,
        view_id: PreviewViewId,
        fit: CameraViewFit,
        mirror: CameraViewMirror,
    ) {
        if self.inner.previews.update(PreviewAttachment {
            view_id,
            fit,
            mirror,
        }) {
            self.inner.notify_previews_changed();
        }
    }

    pub(crate) fn downgrade_inner(&self) -> Weak<SessionInner> {
        Arc::downgrade(&self.inner)
    }

    pub(in crate::session) fn create_engine_event_hub(
        &self,
        on_close: impl FnOnce(u64) + 'static,
    ) -> (Rc<EngineEventHub>, EngineEventPump) {
        self.inner.events.create_engine_hub(on_close)
    }

    pub(crate) fn close_sync(&self) {
        self.inner.close_sync();
    }

    /// Returns the current lifecycle state snapshot without accessing NSH's reactive graph.
    pub fn state(&self) -> CameraSessionState {
        self.inner.lock_data().lifecycle.state()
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
        self.inner.lock_data().controls.snapshot().zoom
    }

    /// Returns the current [`TorchMode`] snapshot.
    pub fn torch(&self) -> TorchMode {
        self.inner.lock_data().controls.snapshot().torch
    }

    /// Returns the current normalized torch intensity level snapshot in `[0.0, 1.0]`.
    pub fn torch_level(&self) -> f64 {
        self.inner.lock_data().controls.snapshot().torch_level
    }

    /// Returns the current exposure bias snapshot in EV stops.
    pub fn exposure_bias(&self) -> f64 {
        self.inner.lock_data().controls.snapshot().exposure_bias
    }

    /// Returns the current [`FocusMode`] snapshot.
    pub fn focus_mode(&self) -> FocusMode {
        self.inner.lock_data().controls.snapshot().focus_mode
    }

    /// Returns the current [`ExposureMode`] snapshot.
    pub fn exposure_mode(&self) -> ExposureMode {
        self.inner.lock_data().controls.snapshot().exposure_mode
    }

    /// Returns the current normalized focus point-of-interest snapshot, if set.
    pub fn focus_point(&self) -> Option<NormalizedPoint> {
        self.inner.lock_data().controls.snapshot().focus_point
    }

    /// Returns the current normalized exposure point-of-interest snapshot, if set.
    pub fn exposure_point(&self) -> Option<NormalizedPoint> {
        self.inner.lock_data().controls.snapshot().exposure_point
    }

    /// Returns the effective [`StabilizationMode`] snapshot.
    pub fn stabilization(&self) -> StabilizationMode {
        self.inner.lock_data().controls.snapshot().stabilization
    }

    /// Clamps `zoom` to the active [`CameraDevice`]'s `[min_zoom, max_zoom]` bounds, applies it
    /// to capture hardware, and returns the applied zoom factor.
    pub async fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError> {
        self.execute_scalar_control(ControlCommand::Zoom(zoom))
            .await
    }

    /// Sets the active [`CameraDevice`]'s torch mode.
    ///
    /// Fails with [`crate::ERR_UNSUPPORTED`] when the active device reports `has_torch == false`.
    pub async fn set_torch(&self, mode: TorchMode) -> Result<(), CameraError> {
        self.execute_unit_control(ControlCommand::Torch(mode)).await
    }

    /// Clamps `level` to `[0.0, 1.0]`, applies the variable torch intensity level, and returns the
    /// applied level.
    ///
    /// A clamped level of `0.0` turns the torch [`TorchMode::Off`]; any positive level enables
    /// [`TorchMode::On`]. Fails with [`crate::ERR_UNSUPPORTED`] when `has_torch` or
    /// `supports_torch_level` is `false`.
    pub async fn set_torch_level(&self, level: f64) -> Result<f64, CameraError> {
        self.execute_scalar_control(ControlCommand::TorchLevel(level))
            .await
    }

    /// Sets the active [`CameraDevice`]'s focus mode (`continuousAuto` or `locked`).
    pub async fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
        self.execute_unit_control(ControlCommand::FocusMode(mode))
            .await
    }

    /// Sets the active [`CameraDevice`]'s exposure mode (`continuousAuto` or `locked`).
    pub async fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
        self.execute_unit_control(ControlCommand::ExposureMode(mode))
            .await
    }

    /// Sets a normalized point-of-interest for focus with `x` and `y` in `[0.0, 1.0]`.
    ///
    /// Fails with [`crate::EINVAL`] when coordinates are outside `[0.0, 1.0]` or non-finite, and
    /// fails with [`crate::ERR_UNSUPPORTED`] when the active device reports
    /// `supports_focus_point == false`. Never starts an automatic focus reset timer.
    pub async fn focus_at(&self, x: f64, y: f64) -> Result<(), CameraError> {
        self.execute_unit_control(ControlCommand::FocusPoint { x, y })
            .await
    }

    /// Sets a normalized point-of-interest for exposure with `x` and `y` in `[0.0, 1.0]`.
    ///
    /// Fails with [`crate::EINVAL`] when coordinates are outside `[0.0, 1.0]` or non-finite, and
    /// fails with [`crate::ERR_UNSUPPORTED`] when the active device reports
    /// `supports_exposure_point == false`. Never starts an automatic exposure reset timer.
    pub async fn expose_at(&self, x: f64, y: f64) -> Result<(), CameraError> {
        self.execute_unit_control(ControlCommand::ExposurePoint { x, y })
            .await
    }

    /// Clamps `ev` to the active [`CameraDevice`]'s `exposure_bias_range`, applies it to capture
    /// hardware, and returns the applied exposure bias in EV stops.
    ///
    /// Fails with [`crate::ERR_UNSUPPORTED`] when the active device exposes no `exposure_bias_range`.
    pub async fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError> {
        self.execute_scalar_control(ControlCommand::ExposureBias(ev))
            .await
    }

    async fn execute_unit_control(&self, command: ControlCommand) -> Result<(), CameraError> {
        self.execute_control_command(command).await.map(|_| ())
    }

    async fn execute_scalar_control(&self, command: ControlCommand) -> Result<f64, CameraError> {
        self.execute_control_command(command)
            .await?
            .ok_or_else(|| CameraError::new(CameraErrorKind::Io, "missing scalar control result"))
    }

    async fn execute_control_command(
        &self,
        command: ControlCommand,
    ) -> Result<Option<f64>, CameraError> {
        let validated = command.validate_input()?;
        let (ticket, capture, device, prepared) = {
            let mut data = self.inner.lock_data();
            match data.lifecycle.state() {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Running | CameraSessionState::Paused => {
                    let (Some(capture), Some(device)) = (
                        data.ownership.active_capture(),
                        data.active.as_ref().map(|active| active.device.clone()),
                    ) else {
                        return Err(CameraError::new(
                            CameraErrorKind::Io,
                            "camera session has no active capture handle",
                        ));
                    };
                    let prepared = validated.prepare(&device)?;
                    let epoch = data.ownership.capture_epoch();
                    let ticket = data.controls.issue(epoch, command.domain());
                    (ticket, capture, device, prepared)
                }
                state => {
                    return Err(CameraError::new(
                        CameraErrorKind::Io,
                        format!(
                            "cannot {} while camera session is {state:?}",
                            command.action()
                        ),
                    ));
                }
            }
        };
        let applied = prepared.execute(&capture, &device).await?;
        let (applied_value, notification) = {
            let mut data = self.inner.lock_data();
            let data = &mut *data;
            if data.lifecycle.is_closed() {
                return Err(closed_error());
            }
            let current_epoch = data.ownership.capture_epoch();
            let active_device = data.active.as_ref().map(|active| &active.device);
            let outcome =
                data.controls
                    .commit_reply(current_epoch, ticket, applied, active_device)?;
            let notification = outcome
                .event
                .map(|event| (event, self.inner.events.snapshot()));
            (outcome.applied_value, notification)
        };
        if let Some((event, events)) = notification {
            events.emit_controls(Some(event));
        }
        Ok(applied_value)
    }

    /// Updates the session configuration and applies it immediately when capturing.
    pub async fn configure(&self, config: CameraSessionConfig) -> Result<(), CameraError> {
        enum ConfigurePlan {
            Done,
            RestartStarting {
                my_gen: u64,
                config: CameraSessionConfig,
                released: ReleasedHardware,
                preview: Option<PreviewNotification>,
            },
            ResumeBackground {
                my_gen: u64,
                config: CameraSessionConfig,
                resume_state: CameraSessionState,
                reason: InterruptionReason,
                released: ReleasedHardware,
            },
            UpdateActive {
                current_gen: u64,
                active_device_id: Option<String>,
                capture: Option<Arc<dyn CaptureHandle>>,
                has_pending_switch: bool,
                config: CameraSessionConfig,
            },
        }

        let plan = {
            let mut data = self.inner.lock_data();
            match data.lifecycle.state() {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Idle => {
                    data.config = config;
                    ConfigurePlan::Done
                }
                CameraSessionState::Starting => {
                    let (my_gen, released, preview) =
                        data.begin_restart_starting(config.clone(), &self.inner.previews)?;
                    ConfigurePlan::RestartStarting {
                        my_gen,
                        config,
                        released,
                        preview,
                    }
                }
                CameraSessionState::Interrupted => {
                    let resume_bg = !config.pause_in_background
                        && data.interruption.is_some_and(|i| i.from_background);
                    let recovering_reason = data
                        .interruption
                        .and_then(|i| i.recovering_reason)
                        .or_else(|| resume_bg.then_some(InterruptionReason::Background));
                    data.config = config.clone();
                    if let Some(reason) = recovering_reason {
                        let resume_state = data
                            .interruption
                            .map_or(CameraSessionState::Running, |i| i.resume_state);
                        if let Some(interruption) = data.interruption.as_mut() {
                            interruption.recovering_reason = Some(reason);
                            interruption.reconfigure_on_resume = false;
                        }
                        let my_gen = data.lifecycle.advance_generation();
                        let capture = data.release_all_ownership();
                        let released = data.release_hardware(capture);
                        ConfigurePlan::ResumeBackground {
                            my_gen,
                            config,
                            resume_state,
                            reason,
                            released,
                        }
                    } else {
                        if let Some(interruption) = data.interruption.as_mut() {
                            interruption.reconfigure_on_resume = true;
                        }
                        ConfigurePlan::Done
                    }
                }
                CameraSessionState::Running | CameraSessionState::Paused => {
                    ConfigurePlan::UpdateActive {
                        current_gen: data.lifecycle.generation(),
                        active_device_id: data.active.as_ref().map(|a| a.device.id.clone()),
                        capture: data.ownership.active_capture(),
                        has_pending_switch: data.pending_switch.is_some(),
                        config,
                    }
                }
            }
        };

        let (current_gen, active_device_id, capture, has_pending_switch, config) = match plan {
            ConfigurePlan::Done => return Ok(()),
            ConfigurePlan::RestartStarting {
                my_gen,
                config,
                released,
                preview,
            } => {
                emit_preview(preview);
                return self.restart_starting(my_gen, config, released).await;
            }
            ConfigurePlan::ResumeBackground {
                my_gen,
                config,
                resume_state,
                reason,
                released,
            } => {
                return self
                    .recover_interrupted_start(my_gen, config, resume_state, reason, released)
                    .await;
            }
            ConfigurePlan::UpdateActive {
                current_gen,
                active_device_id,
                capture,
                has_pending_switch,
                config,
            } => (
                current_gen,
                active_device_id,
                capture,
                has_pending_switch,
                config,
            ),
        };

        let backend = active_backend();
        preflight_access(&backend).await?;
        let devices = backend.devices().await;
        let resolved = select_camera_format(&devices, &config)?;

        let pause_now = config.pause_in_background && is_backgrounded();
        if !has_pending_switch
            && capture.is_some()
            && active_device_id.as_deref() == Some(resolved.device.id.as_str())
        {
            let my_gen = self
                .inner
                .lock_data()
                .lifecycle
                .advance_generation_if_current(current_gen)?;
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
            let (controls_event, preview, events) = {
                let mut data = self.inner.lock_data();
                if !data.lifecycle.is_current(my_gen) {
                    return Err(superseded_error());
                }
                data.config = config;
                let controls_event = data
                    .controls
                    .apply_reconfigured(&resolved.device, effective_stab);
                let preview = self
                    .inner
                    .previews
                    .set_device_and_format(&resolved.device, resolved.format);
                data.active = Some(resolved);
                (controls_event, preview, self.inner.events.snapshot())
            };
            emit_preview(preview);
            events.emit_controls(controls_event);
            if pause_now {
                self.ensure_lifecycle_watcher();
                self.handle_app_lifecycle(Lifecycle::Background).await;
            }
            return Ok(());
        }

        self.replace_active_device(backend, config, resolved, current_gen)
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
        let (current_state, current_gen, active_device_id, has_live_capture, mut next_config) = {
            let data = self.inner.lock_data();
            if data.lifecycle.is_closed() {
                return Err(closed_error());
            }
            (
                data.lifecycle.state(),
                data.lifecycle.generation(),
                data.active.as_ref().map(|a| a.device.id.clone()),
                data.ownership.has_active_capture() && data.pending_switch.is_none(),
                data.config.clone(),
            )
        };

        next_config.device_id = Some(device_id.clone());
        next_config.format = None;
        next_config.fps = None;

        if current_state == CameraSessionState::Starting {
            let (my_gen, released, preview) = self
                .inner
                .lock_data()
                .begin_restart_starting(next_config.clone(), &self.inner.previews)?;
            emit_preview(preview);
            return self.restart_starting(my_gen, next_config, released).await;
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
            let restart_recovery = {
                let mut data = self.inner.lock_data();
                if data.lifecycle.is_closed() {
                    return Err(closed_error());
                }
                if data.lifecycle.generation() != current_gen {
                    return Err(superseded_error());
                }
                data.config = next_config.clone();
                if data.lifecycle.state() == CameraSessionState::Interrupted
                    && let Some(interruption) = data.interruption.as_mut()
                {
                    if let Some(reason) = interruption.recovering_reason {
                        let resume_state = interruption.resume_state;
                        interruption.reconfigure_on_resume = false;
                        let my_gen = data.lifecycle.advance_generation();
                        let capture = data.release_all_ownership();
                        let released = data.release_hardware(capture);
                        Some((my_gen, resume_state, reason, released))
                    } else {
                        interruption.reconfigure_on_resume = true;
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((my_gen, resume_state, reason, released)) = restart_recovery {
                return self
                    .recover_interrupted_start_with_backend(
                        backend,
                        my_gen,
                        next_config,
                        resume_state,
                        reason,
                        released,
                    )
                    .await;
            }
            return Ok(());
        }

        if has_live_capture && active_device_id.as_deref() == Some(device_id.as_str()) {
            let mut data = self.inner.lock_data();
            if data.lifecycle.is_closed() {
                return Err(closed_error());
            }
            if data.lifecycle.generation() != current_gen {
                return Err(superseded_error());
            }
            data.config = next_config;
            if data.lifecycle.state() == CameraSessionState::Interrupted
                && let Some(interruption) = data.interruption.as_mut()
            {
                interruption.reconfigure_on_resume = true;
            }
            return Ok(());
        }

        preflight_access(&backend).await?;
        let devices = backend.devices().await;
        let resolved = select_camera_format(&devices, &next_config)?;
        self.replace_active_device(backend, next_config, resolved, current_gen)
            .await
    }

    /// Subscribes a thread-local `listener` to all [`CameraSessionEvent`] notifications on this
    /// session.
    ///
    /// Inside an NSH engine, notifications are marshaled automatically to the engine thread so
    /// listeners can safely update `!Send` NSH signals. Outside an NSH engine, only events emitted
    /// on the subscribing thread invoke `listener`; use [`CameraSession::events`] to receive
    /// cross-thread backend notifications.
    ///
    /// Dropping the returned [`CameraSubscription`] or calling [`CameraSubscription::unsubscribe`]
    /// stops delivery immediately.
    pub fn on_event(&self, listener: impl Fn(CameraSessionEvent) + 'static) -> CameraSubscription {
        self.inner.events.on_event(listener)
    }

    /// Subscribes a thread-local `listener` to [`CameraStateEvent`] lifecycle transitions.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_state(&self, listener: impl Fn(CameraStateEvent) + 'static) -> CameraSubscription {
        self.inner.events.on_state(listener)
    }

    /// Subscribes a thread-local `listener` to [`CameraErrorEvent`] notifications.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_error(&self, listener: impl Fn(CameraErrorEvent) + 'static) -> CameraSubscription {
        self.inner.events.on_error(listener)
    }

    /// Subscribes a thread-local `listener` to [`CameraInterruptedEvent`] notifications.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_interrupted(
        &self,
        listener: impl Fn(CameraInterruptedEvent) + 'static,
    ) -> CameraSubscription {
        self.inner.events.on_interrupted(listener)
    }

    /// Subscribes a thread-local `listener` to [`CameraControlsEvent`] notifications.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_controls(
        &self,
        listener: impl Fn(CameraControlsEvent) + 'static,
    ) -> CameraSubscription {
        self.inner.events.on_controls(listener)
    }

    /// Opens a thread-safe [`EventReceiver`] stream of all [`CameraSessionEvent`] notifications on
    /// this session.
    ///
    /// Works both inside and outside an NSH engine, delivering state transitions, interruptions
    /// and recoveries, control updates, and backend errors emitted from any thread in FIFO order
    /// via [`EventReceiver::next`], [`EventReceiver::recv`], [`EventReceiver::recv_timeout`], or
    /// [`EventReceiver::try_recv`].
    ///
    /// Dropping the returned [`EventReceiver`] or calling [`EventReceiver::unsubscribe`] /
    /// [`EventReceiver::close`] stops subsequent notifications immediately.
    pub fn events(&self) -> EventReceiver<CameraSessionEvent> {
        self.inner.events.open_receiver()
    }

    /// Registers a Frame Consumer that borrows every [`Frame`] the session lends.
    ///
    /// The session lends frames only while [`CameraSessionState::Running`] and stops as soon as
    /// [`CameraSession::pause`] begins, before the backend confirms the pause. `consumer` runs
    /// synchronously on the platform capture thread with a `&Frame` borrowed from the capture
    /// buffer, which the backend reclaims when `consumer` returns; keep it short and copy only
    /// the pixels it needs. Dropping the returned [`FrameSubscription`] or calling
    /// [`FrameSubscription::unsubscribe`] stops delivery.
    pub fn on_frame(
        &self,
        consumer: impl Fn(&Frame<'_>) + Send + Sync + 'static,
    ) -> FrameSubscription {
        self.on_frame_with(FrameConsumerOptions::new(), consumer)
    }

    /// Registers a Frame Consumer like [`CameraSession::on_frame`] with delivery hints.
    ///
    /// [`FrameConsumerOptions::decimation`] thins the frames this consumer receives, and
    /// [`FrameConsumerOptions::pixel_format`] asks the capture hardware for a pixel layout,
    /// applied immediately to a running capture.
    pub fn on_frame_with(
        &self,
        options: FrameConsumerOptions,
        consumer: impl Fn(&Frame<'_>) + Send + Sync + 'static,
    ) -> FrameSubscription {
        let mut data = self.inner.lock_data();
        let consumer = data.frame_consumers.add(options, Box::new(consumer));
        self.inner
            .preferred_pixel_format
            .set(data.frame_consumers.preferred_pixel_format());
        drop(data);
        FrameSubscription::new(Arc::downgrade(&self.inner), consumer)
    }

    fn ensure_lifecycle_watcher(&self) {
        let Some(current_engine) = engine_id() else {
            return;
        };
        let (previous_flag, flag) = {
            let mut data = self.inner.lock_data();
            if data.lifecycle.is_closed() {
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
                    released: ReleasedHardware,
                    events: EventDispatcher,
                }

                let suspension = {
                    let mut data = self.inner.lock_data();
                    if !data.config.pause_in_background {
                        return;
                    }
                    match data.lifecycle.state() {
                        CameraSessionState::Running | CameraSessionState::Paused => {
                            let current_gen = data.lifecycle.generation();
                            let previous = data.lifecycle.state();
                            let resume_state = data.pending_target_state(current_gen, previous);
                            let Some((previous, _)) = data
                                .lifecycle
                                .transition_with_new_generation(CameraSessionState::Interrupted)
                            else {
                                return;
                            };
                            data.interruption = Some(ActiveInterruption::new(resume_state, true));
                            let capture = data.release_hardware_keep_watch();
                            let released = data.release_hardware(capture);
                            Some(BackgroundSuspension {
                                state_event: Some(CameraStateEvent::new(
                                    previous,
                                    CameraSessionState::Interrupted,
                                )),
                                emit_interrupted: true,
                                released,
                                events: self.inner.events.snapshot(),
                            })
                        }
                        CameraSessionState::Starting => {
                            let Some((previous, _)) = data
                                .lifecycle
                                .transition_with_new_generation(CameraSessionState::Interrupted)
                            else {
                                return;
                            };
                            data.interruption =
                                Some(ActiveInterruption::new(CameraSessionState::Running, true));
                            let capture = data.release_hardware_keep_watch();
                            let released = data.release_hardware(capture);
                            Some(BackgroundSuspension {
                                state_event: Some(CameraStateEvent::new(
                                    previous,
                                    CameraSessionState::Interrupted,
                                )),
                                emit_interrupted: true,
                                released,
                                events: self.inner.events.snapshot(),
                            })
                        }
                        CameraSessionState::Interrupted => {
                            let existing = data.interruption;
                            let was_background = existing.is_some_and(|i| i.from_background);
                            let resume_state =
                                existing.map_or(CameraSessionState::Running, |i| i.resume_state);
                            data.lifecycle.advance_generation();
                            data.interruption = Some(ActiveInterruption::new(resume_state, true));
                            let capture = data.release_hardware_keep_watch();
                            let released = data.release_hardware(capture);
                            Some(BackgroundSuspension {
                                state_event: None,
                                emit_interrupted: !was_background,
                                released,
                                events: self.inner.events.snapshot(),
                            })
                        }
                        CameraSessionState::Idle | CameraSessionState::Closed => None,
                    }
                };
                if let Some(suspension) = suspension {
                    suspension.released.release_async().await;
                    if let Some(state_event) = suspension.state_event {
                        suspension.events.emit_state(state_event);
                    }
                    if suspension.emit_interrupted {
                        suspension
                            .events
                            .emit_interrupted(true, InterruptionReason::Background);
                    }
                }
            }
            Lifecycle::Active => {
                let resume = {
                    let mut data = self.inner.lock_data();
                    if data.lifecycle.state() != CameraSessionState::Interrupted {
                        return;
                    }
                    let Some(active) = data.interruption.as_mut() else {
                        return;
                    };
                    if !active.from_background {
                        return;
                    }
                    let resume_state = active.resume_state;
                    active.recovering_reason = Some(InterruptionReason::Background);
                    active.reconfigure_on_resume = false;
                    let my_gen = data.lifecycle.advance_generation();
                    let config = data.config.clone();
                    Some((my_gen, config, resume_state))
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

    async fn replace_active_device(
        &self,
        backend: Arc<dyn CameraBackend>,
        next_config: CameraSessionConfig,
        resolved: ResolvedCaptureConfig,
        expected_gen: u64,
    ) -> Result<(), CameraError> {
        let attempt =
            self.acquire_attempt(expected_gen.wrapping_add(1), &backend, &resolved.device.id)?;
        let identity = attempt.identity();

        let (my_gen, initial_target, old_released) = {
            let mut data = self.inner.lock_data();
            let my_gen = match data.lifecycle.advance_generation_if_current(expected_gen) {
                Ok(my_gen) => my_gen,
                Err(error) => {
                    drop(data);
                    drop(attempt);
                    return Err(error);
                }
            };
            let initial_target = data.pending_target_state(expected_gen, data.lifecycle.state());
            let old_released = ReleasedHardware {
                capture: data.stage_attempt(attempt),
                pending_switch: data
                    .pending_switch
                    .replace(PendingSwitch::new(my_gen, initial_target)),
                pending_pause: data.pending_pause.take(),
            };
            (my_gen, initial_target, old_released)
        };

        let mut switch_guard = PendingSwitchGuard::new(&self.inner, my_gen);
        old_released.release_async().await;

        let requested_stab = requested_stabilization(&resolved.device, &next_config);
        let OpenedCapture {
            staged,
            controls: applied_controls,
            paused: mut applied_paused,
        } = self
            .open_capture_for_generation(
                &backend,
                identity,
                &resolved,
                initial_target,
                requested_stab,
            )
            .await?;

        let (
            state_transition,
            controls_event,
            interruption_event,
            preview,
            installed_capture,
            pending_switch,
            events,
        ) = loop {
            let desired_paused = {
                let mut data = self.inner.lock_data();
                if !data.lifecycle.is_current(my_gen) {
                    return Err(superseded_error());
                }
                let desired_state = data.pending_target_state(my_gen, initial_target);
                let desired_paused = desired_state == CameraSessionState::Paused;
                if desired_paused != applied_paused {
                    Some(desired_paused)
                } else {
                    let preview_rotation = staged.handle().preview_rotation();
                    let installed = match data.commit_capture(staged, applied_paused) {
                        Ok(installed) => installed,
                        Err(rejected) => {
                            drop(data);
                            drop(rejected);
                            return Err(superseded_error());
                        }
                    };
                    let pending_switch = data.pending_switch.take();
                    data.config = next_config;
                    let controls_event = data.controls.replace_snapshot(applied_controls);
                    let preview = self.inner.previews.set_active(
                        &resolved.device,
                        resolved.format,
                        preview_rotation,
                    );
                    data.active = Some(resolved);
                    let previous_state = data.lifecycle.state();
                    let startup_interruption = data.pending_startup_interruption.take();
                    let (state_transition, interruption_event) = if let Some(reason) =
                        startup_interruption
                    {
                        let _ = data
                            .lifecycle
                            .commit_state_for_generation(my_gen, CameraSessionState::Interrupted);
                        data.interruption = Some(ActiveInterruption::new(desired_state, false));
                        (
                            None,
                            Some((
                                CameraStateEvent::new(
                                    previous_state,
                                    CameraSessionState::Interrupted,
                                ),
                                reason,
                            )),
                        )
                    } else {
                        let state_transition = data
                            .lifecycle
                            .commit_state_for_generation(my_gen, desired_state);
                        (state_transition, None)
                    };
                    break (
                        state_transition,
                        controls_event,
                        interruption_event,
                        preview,
                        installed,
                        pending_switch,
                        self.inner.events.snapshot(),
                    );
                }
            };
            if let Some(desired_paused) = desired_paused {
                if let Err(error) = staged.handle().set_paused(desired_paused).await {
                    drop(staged);
                    return self.fail_start_if_current(my_gen, error);
                }
                applied_paused = desired_paused;
            }
        };

        switch_guard.disarm();
        installed_capture.on_previews_changed();
        emit_preview(preview);
        if let Some(transition) = state_transition {
            events.emit_state(transition);
        }
        events.emit_controls(controls_event);
        if let Some((transition, reason)) = interruption_event {
            events.emit_state(transition);
            events.emit_interrupted(true, reason);
        }
        if let Some(pending) = pending_switch {
            pending.settle_all(Ok(()));
        }

        Ok(())
    }

    async fn reconcile_interruption_pause(
        &self,
        capture: Arc<dyn CaptureHandle>,
        my_gen: u64,
        capture_epoch: u64,
        target: CameraSessionState,
        reason: InterruptionReason,
    ) {
        let target_paused = target == CameraSessionState::Paused;
        if let Err(error) = capture.set_paused(target_paused).await {
            let _ = self.fail_start_if_current(my_gen, error);
            return;
        }
        let events = {
            let mut data = self.inner.lock_data();
            if !data.lifecycle.is_current(my_gen)
                || data.lifecycle.state() != CameraSessionState::Interrupted
                || data.ownership.capture_epoch() != capture_epoch
            {
                return;
            }
            data.hardware_paused = HardwarePauseState::Known(target_paused);
            data.interruption = None;
            let _ = data.lifecycle.commit_state_for_generation(my_gen, target);
            self.inner.events.snapshot()
        };
        events.emit_state(CameraStateEvent::new(
            CameraSessionState::Interrupted,
            target,
        ));
        events.emit_interrupted(false, reason);
    }

    fn emit_error_if_current(&self, expected_gen: u64, error: &CameraError) {
        let events = {
            let data = self.inner.lock_data();
            if !data.lifecycle.is_current(expected_gen) {
                return;
            }
            self.inner.events.snapshot()
        };
        events.emit_error(error);
    }

    fn acquire_attempt(
        &self,
        generation: u64,
        backend: &Arc<dyn CameraBackend>,
        device_id: &str,
    ) -> Result<CaptureAttempt, CameraError> {
        let weak = Arc::downgrade(&self.inner);
        CaptureAttempt::acquire(
            generation,
            self.inner.session_id,
            backend.clone(),
            device_id.to_owned(),
            move |backend, subscription_id, watched_id| {
                subscribe_hotplug(weak, backend, subscription_id, watched_id)
            },
        )
    }

    fn subscribe_active_device(
        &self,
        backend: &Arc<dyn CameraBackend>,
        watched_id: String,
    ) -> DeviceWatch {
        let weak = Arc::downgrade(&self.inner);
        DeviceWatch::subscribe(
            backend.clone(),
            watched_id,
            move |backend, subscription_id, watched_id| {
                subscribe_hotplug(weak, backend, subscription_id, watched_id)
            },
        )
    }

    fn make_frame_sink(&self, capture_token: u64) -> FrameSink {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |frame| {
            weak.upgrade()
                .is_some_and(|inner| inner.lend_frame(capture_token, frame))
        })
    }

    fn make_backend_event_observer(&self, capture_token: u64) -> SessionEventObserver {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |event| {
            handle_backend_event(&weak, capture_token, event);
        })
    }
}

fn subscribe_hotplug(
    weak: Weak<SessionInner>,
    backend: &Arc<dyn CameraBackend>,
    subscription_id: u64,
    watched_id: String,
) -> BackendSubscription {
    backend.subscribe_devices(Arc::new(move |devices| {
        handle_hotplug_update(&weak, subscription_id, &watched_id, &devices);
    }))
}

fn handle_hotplug_update(
    weak: &Weak<SessionInner>,
    subscription_id: u64,
    watched_id: &str,
    devices: &[CameraDevice],
) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    enum HotplugOutcome {
        None,
        Updated {
            controls: Option<CameraControlsEvent>,
            preview: Option<PreviewNotification>,
            events: EventDispatcher,
        },
        Disconnected(Box<lifecycle::IdleTeardown>),
    }

    let outcome = {
        let mut data = inner.lock_data();
        if !data
            .ownership
            .matches_device_watch(subscription_id, watched_id)
        {
            return;
        }
        if !matches!(
            data.lifecycle.state(),
            CameraSessionState::Starting
                | CameraSessionState::Running
                | CameraSessionState::Paused
                | CameraSessionState::Interrupted
        ) {
            return;
        }
        if let Some(updated) = devices.iter().find(|device| device.id == watched_id) {
            let (controls, preview) = if let Some(active) = data.active.as_mut()
                && active.device.id == watched_id
            {
                active.device = updated.clone();
                (
                    data.controls.clamp_for_device(updated),
                    inner.previews.set_facing(updated.facing),
                )
            } else {
                (None, None)
            };
            if controls.is_some() || preview.is_some() {
                HotplugOutcome::Updated {
                    controls,
                    preview,
                    events: inner.events.snapshot(),
                }
            } else {
                HotplugOutcome::None
            }
        } else if let Some(teardown) = data.abort_to_idle(inner.notifications()) {
            HotplugOutcome::Disconnected(Box::new(teardown))
        } else {
            HotplugOutcome::None
        }
    };

    match outcome {
        HotplugOutcome::None => {}
        HotplugOutcome::Updated {
            controls,
            preview,
            events,
        } => {
            emit_preview(preview);
            events.emit_controls(controls);
        }
        HotplugOutcome::Disconnected(teardown) => {
            let error = CameraError::new(
                CameraErrorKind::DeviceNotFound,
                format!("active camera device `{watched_id}` was unplugged"),
            );
            teardown.finish_runtime_error(&error);
        }
    }
}

fn handle_backend_event(weak: &Weak<SessionInner>, capture_token: u64, event: BackendSessionEvent) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    match event {
        BackendSessionEvent::Interrupted { reason } => {
            let (previous, interrupted_pause, events) = {
                let mut data = inner.lock_data();
                if !data.ownership.matches_backend_event(capture_token)
                    || data.lifecycle.is_closed()
                {
                    return;
                }
                if !data.ownership.has_active_capture() {
                    data.pending_startup_interruption = Some(reason);
                    return;
                }
                let Some(previous) = data.lifecycle.enter_interrupted() else {
                    return;
                };
                let interrupted_pause = data.pending_pause.take();
                if interrupted_pause
                    .as_ref()
                    .is_some_and(PendingPause::has_in_flight_call)
                {
                    data.hardware_paused = HardwarePauseState::Uncertain;
                }
                data.interruption = Some(ActiveInterruption::new(previous, false));
                (previous, interrupted_pause, inner.events.snapshot())
            };
            if let Some(pending) = interrupted_pause {
                pending.settle_all(Err(superseded_error()));
            }
            events.emit_state(CameraStateEvent::new(
                previous,
                CameraSessionState::Interrupted,
            ));
            events.emit_interrupted(true, reason);
        }
        BackendSessionEvent::InterruptionEnded { reason } => {
            enum ResumeOutcome {
                Resume(CameraStateEvent, EventDispatcher),
                Reconfigure {
                    backend: Arc<dyn CameraBackend>,
                    my_gen: u64,
                    config: CameraSessionConfig,
                    resume_state: CameraSessionState,
                    released: ReleasedHardware,
                },
                ReconcilePause {
                    capture: Arc<dyn CaptureHandle>,
                    my_gen: u64,
                    capture_epoch: u64,
                    target: CameraSessionState,
                },
                DeferToBackground {
                    released: ReleasedHardware,
                    events: EventDispatcher,
                },
            }

            let outcome = {
                let mut data = inner.lock_data();
                if !data.ownership.matches_backend_event(capture_token) {
                    return;
                }
                if !data.ownership.has_active_capture() {
                    data.pending_startup_interruption = None;
                    return;
                }
                if data.lifecycle.state() != CameraSessionState::Interrupted {
                    return;
                }
                let Some(active) = data.interruption else {
                    return;
                };
                if active.from_background {
                    return;
                }
                if data.config.pause_in_background && is_backgrounded() {
                    data.lifecycle.advance_generation();
                    data.interruption = Some(ActiveInterruption::new(active.resume_state, true));
                    let capture = data.release_hardware_keep_watch();
                    let released = data.release_hardware(capture);
                    ResumeOutcome::DeferToBackground {
                        released,
                        events: inner.events.snapshot(),
                    }
                } else if active.reconfigure_on_resume {
                    if let Some(interruption) = data.interruption.as_mut() {
                        interruption.reconfigure_on_resume = false;
                        interruption.recovering_reason = Some(reason);
                    }
                    let my_gen = data.lifecycle.advance_generation();
                    let config = data.config.clone();
                    let backend = data.ownership.backend().unwrap_or_else(active_backend);
                    let capture = data.release_all_ownership();
                    let released = data.release_hardware(capture);
                    ResumeOutcome::Reconfigure {
                        backend,
                        my_gen,
                        config,
                        resume_state: active.resume_state,
                        released,
                    }
                } else {
                    let target = active.resume_state;
                    let target_paused = target == CameraSessionState::Paused;
                    if data.hardware_paused == HardwarePauseState::Known(target_paused) {
                        data.interruption = None;
                        let Some(state_event) = data.lifecycle.leave_interrupted(target) else {
                            return;
                        };
                        ResumeOutcome::Resume(state_event, inner.events.snapshot())
                    } else if let Some(capture) = data.ownership.active_capture() {
                        if let Some(interruption) = data.interruption.as_mut() {
                            interruption.recovering_reason = Some(reason);
                        }
                        let my_gen = data.lifecycle.advance_generation();
                        ResumeOutcome::ReconcilePause {
                            capture,
                            my_gen,
                            capture_epoch: data.ownership.capture_epoch(),
                            target,
                        }
                    } else {
                        data.interruption = None;
                        let Some(state_event) = data.lifecycle.leave_interrupted(target) else {
                            return;
                        };
                        ResumeOutcome::Resume(state_event, inner.events.snapshot())
                    }
                }
            };
            match outcome {
                ResumeOutcome::Resume(state_event, events) => {
                    events.emit_state(state_event);
                    events.emit_interrupted(false, reason);
                }
                ResumeOutcome::ReconcilePause {
                    capture,
                    my_gen,
                    capture_epoch,
                    target,
                } => {
                    let session = CameraSession { inner };
                    drive_background_future(async move {
                        session
                            .reconcile_interruption_pause(
                                capture,
                                my_gen,
                                capture_epoch,
                                target,
                                reason,
                            )
                            .await;
                    });
                }
                ResumeOutcome::Reconfigure {
                    backend,
                    my_gen,
                    config,
                    resume_state,
                    released,
                } => {
                    let session = CameraSession { inner };
                    drive_background_future(async move {
                        released.release_async().await;
                        let _ = session
                            .start_for_generation_with_backend(
                                backend,
                                my_gen,
                                config,
                                resume_state,
                                Some(reason),
                            )
                            .await;
                    });
                }
                ResumeOutcome::DeferToBackground { released, events } => {
                    released.release_sync();
                    events.emit_interrupted(true, InterruptionReason::Background);
                }
            }
        }
        BackendSessionEvent::RotationChanged(rotation) => {
            let preview = {
                let data = inner.lock_data();
                if !data.ownership.matches_backend_event(capture_token)
                    || data.lifecycle.is_closed()
                {
                    return;
                }
                inner.previews.set_rotation(rotation)
            };
            emit_preview(preview);
        }
        BackendSessionEvent::Error(error) => {
            let teardown = {
                let mut data = inner.lock_data();
                if !data.ownership.matches_backend_event(capture_token)
                    || data.lifecycle.is_closed()
                {
                    return;
                }
                data.abort_to_idle(inner.notifications())
            };
            if let Some(teardown) = teardown {
                teardown.finish_runtime_error(&error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, ready};
    use std::pin::Pin;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::backend::{
        BackendFuture, BackendId, BackendSessionEvent, BackendSubscription, CameraBackend,
        CaptureHandle, CaptureStartRequest, DevicesObserver, FrameSink, SessionEventObserver,
        install_global_backend, lock_global_backend_for_test,
    };
    use crate::frame::Rotation;
    use crate::types::{Authorization, CameraDevice, CameraFacing, CameraFormat, Lens};

    fn block_on_ready<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut pinned = Box::pin(future);
        match Pin::as_mut(&mut pinned).poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("expected test future to complete synchronously"),
        }
    }

    struct BackendGuard(Option<Arc<dyn CameraBackend>>);

    impl Drop for BackendGuard {
        fn drop(&mut self) {
            install_global_backend(self.0.take());
        }
    }

    enum StartupInterruptionHook {
        DuringStart(InterruptionReason),
        EndedDuringStart(InterruptionReason),
        DuringZoom(InterruptionReason),
    }

    struct StubCapture {
        observer: SessionEventObserver,
        interrupt_on_zoom: Option<InterruptionReason>,
    }

    impl CaptureHandle for StubCapture {
        fn set_paused(&self, _paused: bool) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn reconfigure(
            &self,
            _format: CameraFormat,
            _fps: f64,
            stabilization: StabilizationMode,
        ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
            Box::pin(ready(Ok(stabilization)))
        }

        fn effective_stabilization(&self) -> StabilizationMode {
            StabilizationMode::Off
        }

        fn preview_rotation(&self) -> Rotation {
            Rotation::Upright
        }

        fn on_previews_changed(&self) {}

        fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
            if let Some(reason) = self.interrupt_on_zoom {
                (self.observer)(BackendSessionEvent::Interrupted { reason });
            }
            Box::pin(ready(Ok(zoom)))
        }

        fn set_torch(&self, _mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(level)))
        }

        fn set_focus_mode(&self, _mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_exposure_mode(&self, _mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn focus_at(&self, _point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn expose_at(&self, _point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(ev)))
        }

        fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn stop_sync(&self) {}
    }

    struct StubBackend {
        device: CameraDevice,
        hook: Mutex<Option<StartupInterruptionHook>>,
        last_observer: Mutex<Option<SessionEventObserver>>,
    }

    impl StubBackend {
        fn new(hook: StartupInterruptionHook) -> Self {
            let device = CameraDevice::new(
                "ios-rear",
                "Back Triple Camera",
                CameraFacing::Back,
                Lens::MultiCam,
            )
            .with_default(true)
            .with_zoom_range(0.5, 10.0)
            .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 60.0)]);
            Self {
                device,
                hook: Mutex::new(Some(hook)),
                last_observer: Mutex::new(None),
            }
        }

        fn emit(&self, event: BackendSessionEvent) {
            let observer = self.last_observer.lock().unwrap().clone().unwrap();
            observer(event);
        }
    }

    impl CameraBackend for StubBackend {
        fn backend_id(&self) -> BackendId {
            BackendId::new(999)
        }

        fn available(&self) -> BackendFuture<bool> {
            Box::pin(ready(true))
        }

        fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
            Box::pin(ready(vec![self.device.clone()]))
        }

        fn subscribe_devices(&self, _observer: DevicesObserver) -> BackendSubscription {
            BackendSubscription::inert()
        }

        fn authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn request_authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn start_capture(
            &self,
            _request: CaptureStartRequest,
            observer: SessionEventObserver,
            _frames: FrameSink,
        ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
            *self.last_observer.lock().unwrap() = Some(observer.clone());
            let mut interrupt_on_zoom = None;
            if let Some(hook) = self.hook.lock().unwrap().take() {
                match hook {
                    StartupInterruptionHook::DuringStart(reason) => {
                        observer(BackendSessionEvent::Interrupted { reason });
                    }
                    StartupInterruptionHook::EndedDuringStart(reason) => {
                        observer(BackendSessionEvent::Interrupted { reason });
                        observer(BackendSessionEvent::InterruptionEnded { reason });
                    }
                    StartupInterruptionHook::DuringZoom(reason) => {
                        interrupt_on_zoom = Some(reason);
                    }
                }
            }
            let handle: Arc<dyn CaptureHandle> = Arc::new(StubCapture {
                observer,
                interrupt_on_zoom,
            });
            Box::pin(ready(Ok(handle)))
        }
    }

    #[test]
    fn startup_interruption_transitions_in_order_and_recovers() {
        let _serial = lock_global_backend_for_test();

        let backend = Arc::new(StubBackend::new(StartupInterruptionHook::DuringStart(
            InterruptionReason::System,
        )));
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let session =
            CameraSession::new(CameraSessionConfig::new().with_pause_in_background(false));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = events.clone();
        let _sub = session.on_event(move |event| {
            let label = match event {
                CameraSessionEvent::State(state) => {
                    format!("state:{:?}->{:?}", state.previous, state.state)
                }
                CameraSessionEvent::Interrupted(ev) => {
                    format!("interrupted:{}:{:?}", ev.interrupted, ev.reason)
                }
                CameraSessionEvent::Controls(_) => "controls".to_owned(),
                CameraSessionEvent::Error(_) => "error".to_owned(),
            };
            recorded.lock().unwrap().push(label);
        });

        block_on_ready(session.start()).expect("interrupted startup succeeds");
        assert_eq!(session.state(), CameraSessionState::Interrupted);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "state:Idle->Starting",
                "state:Starting->Interrupted",
                "interrupted:true:System",
            ]
        );

        backend.emit(BackendSessionEvent::InterruptionEnded {
            reason: InterruptionReason::System,
        });
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "state:Idle->Starting",
                "state:Starting->Interrupted",
                "interrupted:true:System",
                "state:Interrupted->Running",
                "interrupted:false:System",
            ]
        );

        block_on_ready(session.close());
    }

    #[test]
    fn startup_interruption_during_control_application_and_cancelled_interruption_behave_cleanly() {
        let _serial = lock_global_backend_for_test();

        let backend = Arc::new(StubBackend::new(StartupInterruptionHook::DuringZoom(
            InterruptionReason::InUseByAnotherClient,
        )));
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let session =
            CameraSession::new(CameraSessionConfig::new().with_pause_in_background(false));
        let _ = block_on_ready(session.set_zoom(2.0));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = events.clone();
        let _sub = session.on_event(move |event| match event {
            CameraSessionEvent::State(state) => {
                recorded
                    .lock()
                    .unwrap()
                    .push(format!("state:{:?}->{:?}", state.previous, state.state));
            }
            CameraSessionEvent::Interrupted(ev) => {
                recorded
                    .lock()
                    .unwrap()
                    .push(format!("interrupted:{}:{:?}", ev.interrupted, ev.reason));
            }
            _ => {}
        });

        block_on_ready(session.start()).expect("startup with interruption during zoom succeeds");
        assert_eq!(session.state(), CameraSessionState::Interrupted);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "state:Idle->Starting",
                "state:Starting->Interrupted",
                "interrupted:true:InUseByAnotherClient",
            ]
        );
        backend.emit(BackendSessionEvent::InterruptionEnded {
            reason: InterruptionReason::InUseByAnotherClient,
        });
        assert_eq!(session.state(), CameraSessionState::Running);
        block_on_ready(session.close());

        let cancelled_backend = Arc::new(StubBackend::new(
            StartupInterruptionHook::EndedDuringStart(InterruptionReason::System),
        ));
        install_global_backend(Some(cancelled_backend));
        let session2 =
            CameraSession::new(CameraSessionConfig::new().with_pause_in_background(false));
        let events2 = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded2 = events2.clone();
        let _sub2 = session2.on_event(move |event| match event {
            CameraSessionEvent::State(state) => {
                recorded2
                    .lock()
                    .unwrap()
                    .push(format!("state:{:?}->{:?}", state.previous, state.state));
            }
            CameraSessionEvent::Interrupted(ev) => {
                recorded2
                    .lock()
                    .unwrap()
                    .push(format!("interrupted:{}:{:?}", ev.interrupted, ev.reason));
            }
            _ => {}
        });
        block_on_ready(session2.start()).expect("startup with ended interruption succeeds");
        assert_eq!(session2.state(), CameraSessionState::Running);
        assert_eq!(
            *events2.lock().unwrap(),
            vec!["state:Idle->Starting", "state:Starting->Running"]
        );
        block_on_ready(session2.close());
    }

    struct PauseRecord {
        device_id: String,
        started_paused: bool,
        paused: AtomicBool,
        set_paused_calls: Mutex<Vec<bool>>,
    }

    struct RecordingCapture {
        record: Arc<PauseRecord>,
    }

    impl CaptureHandle for RecordingCapture {
        fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
            self.record.paused.store(paused, Ordering::Release);
            self.record.set_paused_calls.lock().unwrap().push(paused);
            Box::pin(ready(Ok(())))
        }

        fn reconfigure(
            &self,
            _format: CameraFormat,
            _fps: f64,
            stabilization: StabilizationMode,
        ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
            Box::pin(ready(Ok(stabilization)))
        }

        fn effective_stabilization(&self) -> StabilizationMode {
            StabilizationMode::Off
        }

        fn preview_rotation(&self) -> Rotation {
            Rotation::Upright
        }

        fn on_previews_changed(&self) {}

        fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(zoom)))
        }

        fn set_torch(&self, _mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(level)))
        }

        fn set_focus_mode(&self, _mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_exposure_mode(&self, _mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn focus_at(&self, _point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn expose_at(&self, _point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(ev)))
        }

        fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn stop_sync(&self) {}
    }

    struct StartGate {
        released: AtomicBool,
    }

    impl StartGate {
        fn locked() -> Arc<Self> {
            Arc::new(Self {
                released: AtomicBool::new(false),
            })
        }

        fn release(&self) {
            self.released.store(true, Ordering::Release);
        }
    }

    struct GatedStartFuture {
        gate: Arc<StartGate>,
        handle: Option<Arc<dyn CaptureHandle>>,
    }

    impl Future for GatedStartFuture {
        type Output = Result<Arc<dyn CaptureHandle>, CameraError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            if self.gate.released.load(Ordering::Acquire) {
                Poll::Ready(Ok(self.handle.take().expect("handle already resolved")))
            } else {
                Poll::Pending
            }
        }
    }

    struct PauseTrackingBackend {
        devices: Vec<CameraDevice>,
        records: Mutex<Vec<Arc<PauseRecord>>>,
        next_gate: Mutex<Option<Arc<StartGate>>>,
    }

    impl PauseTrackingBackend {
        fn new() -> Self {
            let format = CameraFormat::new(1280, 720, 15.0, 30.0);
            let rear = CameraDevice::new("rear", "Rear", CameraFacing::Back, Lens::Wide)
                .with_default(true)
                .with_formats(vec![format]);
            let front = CameraDevice::new("front", "Front", CameraFacing::Front, Lens::Wide)
                .with_formats(vec![format]);
            Self {
                devices: vec![rear, front],
                records: Mutex::new(Vec::new()),
                next_gate: Mutex::new(None),
            }
        }

        fn records(&self) -> Vec<Arc<PauseRecord>> {
            self.records.lock().unwrap().clone()
        }

        fn gate_next_start(&self, gate: Arc<StartGate>) {
            *self.next_gate.lock().unwrap() = Some(gate);
        }
    }

    impl CameraBackend for PauseTrackingBackend {
        fn backend_id(&self) -> BackendId {
            BackendId::new(998)
        }

        fn available(&self) -> BackendFuture<bool> {
            Box::pin(ready(true))
        }

        fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
            Box::pin(ready(self.devices.clone()))
        }

        fn subscribe_devices(&self, _observer: DevicesObserver) -> BackendSubscription {
            BackendSubscription::inert()
        }

        fn authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn request_authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn start_capture(
            &self,
            request: CaptureStartRequest,
            _observer: SessionEventObserver,
            _frames: FrameSink,
        ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
            let record = Arc::new(PauseRecord {
                device_id: request.device_id,
                started_paused: request.paused,
                paused: AtomicBool::new(request.paused),
                set_paused_calls: Mutex::new(Vec::new()),
            });
            self.records.lock().unwrap().push(record.clone());
            let handle: Arc<dyn CaptureHandle> = Arc::new(RecordingCapture { record });
            if let Some(gate) = self.next_gate.lock().unwrap().take() {
                return Box::pin(GatedStartFuture {
                    gate,
                    handle: Some(handle),
                });
            }
            Box::pin(ready(Ok(handle)))
        }
    }

    #[test]
    fn paused_session_reopens_paused_after_background_interruption() {
        let _serial = lock_global_backend_for_test();

        let backend = Arc::new(PauseTrackingBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let session = CameraSession::new(CameraSessionConfig::new().with_pause_in_background(true));
        block_on_ready(session.start()).expect("initial start succeeds");
        block_on_ready(session.pause()).expect("pause succeeds");
        assert_eq!(session.state(), CameraSessionState::Paused);

        block_on_ready(session.handle_app_lifecycle(Lifecycle::Background));
        assert_eq!(session.state(), CameraSessionState::Interrupted);

        block_on_ready(session.handle_app_lifecycle(Lifecycle::Active));
        assert_eq!(session.state(), CameraSessionState::Paused);

        let records = backend.records();
        assert_eq!(records.len(), 2);
        assert!(!records[0].started_paused);
        assert!(records[1].started_paused);
        assert!(records[1].paused.load(Ordering::Acquire));
        assert!(records[1].set_paused_calls.lock().unwrap().is_empty());

        block_on_ready(session.resume()).expect("resume after background succeeds");
        assert_eq!(session.state(), CameraSessionState::Running);
        assert!(!records[1].paused.load(Ordering::Acquire));
        assert_eq!(*records[1].set_paused_calls.lock().unwrap(), vec![false]);

        block_on_ready(session.close());
    }

    #[test]
    fn paused_device_switch_opens_paused_and_reconciles_concurrent_resume() {
        let _serial = lock_global_backend_for_test();

        let backend = Arc::new(PauseTrackingBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("rear")
                .with_pause_in_background(false),
        );
        block_on_ready(session.start()).expect("initial start succeeds");
        block_on_ready(session.pause()).expect("pause succeeds");

        block_on_ready(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("front")
                    .with_pause_in_background(false),
            ),
        )
        .expect("switch while paused succeeds");
        assert_eq!(session.state(), CameraSessionState::Paused);
        let after_first_switch = backend.records();
        assert_eq!(after_first_switch.len(), 2);
        assert_eq!(after_first_switch[1].device_id, "front");
        assert!(after_first_switch[1].started_paused);
        assert!(after_first_switch[1].paused.load(Ordering::Acquire));
        assert!(
            after_first_switch[1]
                .set_paused_calls
                .lock()
                .unwrap()
                .is_empty()
        );

        let gate = StartGate::locked();
        backend.gate_next_start(gate.clone());
        let mut switch_fut = Box::pin(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("rear")
                    .with_pause_in_background(false),
            ),
        );
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(
            Pin::as_mut(&mut switch_fut).poll(&mut cx),
            Poll::Pending
        ));

        let mid_switch = backend.records();
        assert_eq!(mid_switch.len(), 3);
        assert_eq!(mid_switch[2].device_id, "rear");
        assert!(mid_switch[2].started_paused);

        let mut resume_fut = Box::pin(session.resume());
        assert!(matches!(
            Pin::as_mut(&mut resume_fut).poll(&mut cx),
            Poll::Pending
        ));

        gate.release();
        match Pin::as_mut(&mut switch_fut).poll(&mut cx) {
            Poll::Ready(Ok(())) => {}
            other => panic!("expected switch to complete cleanly, got {other:?}"),
        }
        match Pin::as_mut(&mut resume_fut).poll(&mut cx) {
            Poll::Ready(Ok(())) => {}
            other => panic!("expected concurrent resume to succeed, got {other:?}"),
        }

        assert_eq!(session.state(), CameraSessionState::Running);
        assert!(!mid_switch[2].paused.load(Ordering::Acquire));
        assert_eq!(*mid_switch[2].set_paused_calls.lock().unwrap(), vec![false]);

        block_on_ready(session.close());
    }

    struct DeferredStartBackend {
        device: CameraDevice,
        defer_next: Mutex<bool>,
        device_observers: Mutex<Vec<DevicesObserver>>,
        cancelled_device_subscriptions: Arc<std::sync::atomic::AtomicUsize>,
        session_observers: Mutex<Vec<SessionEventObserver>>,
    }

    impl DeferredStartBackend {
        fn new() -> Self {
            let device = CameraDevice::new(
                "stub-back",
                "Stub Back Camera",
                CameraFacing::Back,
                Lens::Wide,
            )
            .with_default(true)
            .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)]);
            Self {
                device,
                defer_next: Mutex::new(true),
                device_observers: Mutex::new(Vec::new()),
                cancelled_device_subscriptions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                session_observers: Mutex::new(Vec::new()),
            }
        }

        fn cancelled_device_subscriptions(&self) -> usize {
            self.cancelled_device_subscriptions.load(Ordering::Acquire)
        }
    }

    impl CameraBackend for DeferredStartBackend {
        fn backend_id(&self) -> BackendId {
            BackendId::new(1001)
        }

        fn available(&self) -> BackendFuture<bool> {
            Box::pin(ready(true))
        }

        fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
            Box::pin(ready(vec![self.device.clone()]))
        }

        fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
            self.device_observers.lock().unwrap().push(observer);
            let cancelled = self.cancelled_device_subscriptions.clone();
            BackendSubscription::new(move || {
                cancelled.fetch_add(1, Ordering::Release);
            })
        }

        fn authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn request_authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn start_capture(
            &self,
            _request: CaptureStartRequest,
            observer: SessionEventObserver,
            _frames: FrameSink,
        ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
            self.session_observers
                .lock()
                .unwrap()
                .push(observer.clone());
            let mut defer = self.defer_next.lock().unwrap();
            if *defer {
                *defer = false;
                return Box::pin(std::future::pending());
            }
            let handle: Arc<dyn CaptureHandle> = Arc::new(StubCapture {
                observer,
                interrupt_on_zoom: None,
            });
            Box::pin(ready(Ok(handle)))
        }
    }

    #[test]
    fn stale_hotplug_and_backend_notifications_from_cancelled_start_cannot_disrupt_newer_capture() {
        let _serial = lock_global_backend_for_test();

        let backend = Arc::new(DeferredStartBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let session =
            CameraSession::new(CameraSessionConfig::new().with_pause_in_background(false));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = events.clone();
        let _sub = session.on_event(move |event| {
            let label = match event {
                CameraSessionEvent::State(state) => {
                    format!("state:{:?}->{:?}", state.previous, state.state)
                }
                CameraSessionEvent::Interrupted(ev) => {
                    format!("interrupted:{}:{:?}", ev.interrupted, ev.reason)
                }
                CameraSessionEvent::Controls(_) => "controls".to_owned(),
                CameraSessionEvent::Error(_) => "error".to_owned(),
            };
            recorded.lock().unwrap().push(label);
        });

        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut start_fut = Box::pin(session.start());
        assert!(matches!(start_fut.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(session.state(), CameraSessionState::Starting);
        assert_eq!(backend.cancelled_device_subscriptions(), 0);
        drop(start_fut);
        assert_eq!(session.state(), CameraSessionState::Idle);
        assert_eq!(backend.cancelled_device_subscriptions(), 1);

        let stale_device_observer = backend.device_observers.lock().unwrap()[0].clone();
        let stale_session_observer = backend.session_observers.lock().unwrap()[0].clone();

        stale_session_observer(BackendSessionEvent::Interrupted {
            reason: InterruptionReason::System,
        });
        stale_session_observer(BackendSessionEvent::Error(CameraError::new(
            CameraErrorKind::Io,
            "stale backend error while idle",
        )));
        assert_eq!(session.state(), CameraSessionState::Idle);

        block_on_ready(session.start()).expect("fresh start succeeds");
        assert_eq!(session.state(), CameraSessionState::Running);
        let events_after_fresh_start = events.lock().unwrap().len();

        stale_device_observer(Vec::new());
        stale_session_observer(BackendSessionEvent::Interrupted {
            reason: InterruptionReason::System,
        });
        stale_session_observer(BackendSessionEvent::InterruptionEnded {
            reason: InterruptionReason::System,
        });
        stale_session_observer(BackendSessionEvent::Error(CameraError::new(
            CameraErrorKind::Io,
            "stale backend error after fresh start",
        )));

        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(events.lock().unwrap().len(), events_after_fresh_start);

        block_on_ready(session.close());
    }
}
