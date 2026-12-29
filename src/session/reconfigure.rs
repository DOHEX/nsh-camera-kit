use std::sync::Arc;

use nsh_core::platform::Lifecycle;

use super::controls::requested_stabilization;
use super::events::EventDispatcher;
use super::lifecycle::{
    InterruptedChangeOutcome, InterruptedRecovery, ReleasedHardware, ReplaceCaptureOutcome,
    SessionNotifications, ensure_backend_available, preflight_access,
};
use super::preview::{PreviewNotification, SessionPreviews, emit_preview};
use super::{CameraSession, SessionData, closed_error, is_backgrounded, superseded_error};
use crate::backend::{CameraBackend, CaptureHandle, active_backend};
use crate::error::CameraError;
use crate::format::{CameraSessionConfig, ResolvedCaptureConfig, select_camera_format};
use crate::types::{CameraControlsEvent, CameraSessionState, StabilizationMode};

pub(super) enum ChangeRequest {
    Configure(CameraSessionConfig),
    SwitchDevice(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeOrigin {
    Configure,
    SwitchDevice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreflightStatus {
    AvailabilityOnly,
    AccessVerified,
}

struct RestartStartingPlan {
    my_gen: u64,
    config: CameraSessionConfig,
    released: ReleasedHardware,
    preview: Option<PreviewNotification>,
}

struct ResolveChangePlan {
    expected_gen: u64,
    config: CameraSessionConfig,
    origin: ChangeOrigin,
    preflight: PreflightStatus,
}

enum InitialChangePlan {
    Done,
    RestartStarting(Box<RestartStartingPlan>),
    RecoverInterrupted(Box<InterruptedRecovery>),
    Resolve(Box<ResolveChangePlan>),
}

struct InPlaceReconfigurePlan {
    my_gen: u64,
    capture_epoch: u64,
    capture: Arc<dyn CaptureHandle>,
    config: CameraSessionConfig,
    resolved: ResolvedCaptureConfig,
    requested_stab: StabilizationMode,
}

struct ReplaceCapturePlan {
    expected_gen: u64,
    config: CameraSessionConfig,
    resolved: ResolvedCaptureConfig,
}

enum ResolvedChangeDecision {
    Done,
    NeedsPreflight {
        config: Box<CameraSessionConfig>,
        resolved: Box<ResolvedCaptureConfig>,
    },
    RecoverInterrupted(Box<InterruptedRecovery>),
    ReconfigureInPlace(Box<InPlaceReconfigurePlan>),
    ReplaceCapture(Box<ReplaceCapturePlan>),
}

struct InPlaceReconfigureUpdate {
    my_gen: u64,
    capture_epoch: u64,
    config: CameraSessionConfig,
    resolved: ResolvedCaptureConfig,
    effective_stab: StabilizationMode,
}

struct InPlaceReconfigureCommit {
    controls_event: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    events: EventDispatcher,
}

impl InPlaceReconfigureCommit {
    fn finish(self) {
        emit_preview(self.preview);
        self.events.emit_controls(self.controls_event);
    }
}

impl SessionData {
    fn derive_switch_config(&self, device_id: &str) -> CameraSessionConfig {
        let mut next = self.config.clone();
        let keeping_live_device = matches!(
            self.lifecycle.state(),
            CameraSessionState::Running | CameraSessionState::Paused
        ) && self.pending_switch.is_none()
            && self.ownership.has_active_capture()
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.device.id == device_id);
        next.device_id = Some(device_id.to_owned());
        if !keeping_live_device {
            next.format = None;
            next.fps = None;
        }
        next
    }

    fn plan_initial_change(
        &mut self,
        request: ChangeRequest,
        previews: &SessionPreviews,
    ) -> Result<InitialChangePlan, CameraError> {
        match self.lifecycle.state() {
            CameraSessionState::Closed => Err(closed_error()),
            CameraSessionState::Idle => match request {
                ChangeRequest::Configure(config) => {
                    self.lifecycle.advance_generation();
                    self.config = config;
                    Ok(InitialChangePlan::Done)
                }
                ChangeRequest::SwitchDevice(device_id) => {
                    let config = self.derive_switch_config(&device_id);
                    Ok(InitialChangePlan::Resolve(Box::new(ResolveChangePlan {
                        expected_gen: self.lifecycle.generation(),
                        config,
                        origin: ChangeOrigin::SwitchDevice,
                        preflight: PreflightStatus::AvailabilityOnly,
                    })))
                }
            },
            CameraSessionState::Starting => {
                let config = match request {
                    ChangeRequest::Configure(config) => config,
                    ChangeRequest::SwitchDevice(device_id) => self.derive_switch_config(&device_id),
                };
                let (my_gen, released, preview) =
                    self.begin_restart_starting(config.clone(), previews)?;
                Ok(InitialChangePlan::RestartStarting(Box::new(
                    RestartStartingPlan {
                        my_gen,
                        config,
                        released,
                        preview,
                    },
                )))
            }
            CameraSessionState::Interrupted => match request {
                ChangeRequest::Configure(config) => match self.accept_interrupted_change(config) {
                    InterruptedChangeOutcome::Deferred => Ok(InitialChangePlan::Done),
                    InterruptedChangeOutcome::Recover(recovery) => {
                        Ok(InitialChangePlan::RecoverInterrupted(recovery))
                    }
                },
                ChangeRequest::SwitchDevice(device_id) => {
                    let config = self.derive_switch_config(&device_id);
                    Ok(InitialChangePlan::Resolve(Box::new(ResolveChangePlan {
                        expected_gen: self.lifecycle.generation(),
                        config,
                        origin: ChangeOrigin::SwitchDevice,
                        preflight: PreflightStatus::AvailabilityOnly,
                    })))
                }
            },
            CameraSessionState::Running | CameraSessionState::Paused => {
                let (config, origin) = match request {
                    ChangeRequest::Configure(config) => (config, ChangeOrigin::Configure),
                    ChangeRequest::SwitchDevice(device_id) => (
                        self.derive_switch_config(&device_id),
                        ChangeOrigin::SwitchDevice,
                    ),
                };
                Ok(InitialChangePlan::Resolve(Box::new(ResolveChangePlan {
                    expected_gen: self.lifecycle.generation(),
                    config,
                    origin,
                    preflight: PreflightStatus::AccessVerified,
                })))
            }
        }
    }

    fn decide_resolved_change(
        &mut self,
        expected_gen: u64,
        config: CameraSessionConfig,
        resolved: ResolvedCaptureConfig,
        origin: ChangeOrigin,
        preflight: PreflightStatus,
    ) -> Result<ResolvedChangeDecision, CameraError> {
        if self.lifecycle.is_closed() {
            return Err(closed_error());
        }
        if self.lifecycle.generation() != expected_gen {
            return Err(superseded_error());
        }
        match self.lifecycle.state() {
            CameraSessionState::Closed => Err(closed_error()),
            CameraSessionState::Idle => {
                self.lifecycle.advance_generation();
                self.config = config;
                Ok(ResolvedChangeDecision::Done)
            }
            CameraSessionState::Interrupted => match self.accept_interrupted_change(config) {
                InterruptedChangeOutcome::Deferred => Ok(ResolvedChangeDecision::Done),
                InterruptedChangeOutcome::Recover(recovery) => {
                    Ok(ResolvedChangeDecision::RecoverInterrupted(recovery))
                }
            },
            CameraSessionState::Starting => Err(superseded_error()),
            CameraSessionState::Running | CameraSessionState::Paused => {
                if preflight != PreflightStatus::AccessVerified {
                    return Ok(ResolvedChangeDecision::NeedsPreflight {
                        config: Box::new(config),
                        resolved: Box::new(resolved),
                    });
                }
                let same_live_device = self.pending_switch.is_none()
                    && self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.device.id == resolved.device.id);
                if same_live_device && let Some(capture) = self.ownership.active_capture() {
                    if origin == ChangeOrigin::SwitchDevice {
                        self.config = config;
                        return Ok(ResolvedChangeDecision::Done);
                    }
                    let my_gen = self.lifecycle.advance_generation();
                    let capture_epoch = self.ownership.capture_epoch();
                    let requested_stab = requested_stabilization(&resolved.device, &config);
                    return Ok(ResolvedChangeDecision::ReconfigureInPlace(Box::new(
                        InPlaceReconfigurePlan {
                            my_gen,
                            capture_epoch,
                            capture,
                            config,
                            resolved,
                            requested_stab,
                        },
                    )));
                }
                Ok(ResolvedChangeDecision::ReplaceCapture(Box::new(
                    ReplaceCapturePlan {
                        expected_gen,
                        config,
                        resolved,
                    },
                )))
            }
        }
    }

    fn commit_in_place_reconfigure(
        &mut self,
        update: InPlaceReconfigureUpdate,
        notifications: SessionNotifications<'_>,
    ) -> Result<InPlaceReconfigureCommit, CameraError> {
        if self.lifecycle.is_closed() {
            return Err(closed_error());
        }
        if !self.lifecycle.is_current(update.my_gen)
            || self.ownership.capture_epoch() != update.capture_epoch
        {
            return Err(superseded_error());
        }
        self.config = update.config;
        let controls_event = self
            .controls
            .apply_reconfigured(&update.resolved.device, update.effective_stab);
        let preview = notifications
            .previews
            .set_device_and_format(&update.resolved.device, update.resolved.format);
        self.active = Some(update.resolved);
        Ok(InPlaceReconfigureCommit {
            controls_event,
            preview,
            events: notifications.events.snapshot(),
        })
    }
}

impl CameraSession {
    pub(super) async fn apply_change(&self, request: ChangeRequest) -> Result<(), CameraError> {
        let plan = self
            .inner
            .lock_data()
            .plan_initial_change(request, &self.inner.previews)?;

        match plan {
            InitialChangePlan::Done => Ok(()),
            InitialChangePlan::RestartStarting(plan) => {
                emit_preview(plan.preview);
                self.restart_starting(plan.my_gen, plan.config, plan.released)
                    .await
            }
            InitialChangePlan::RecoverInterrupted(recovery) => {
                self.recover_interrupted_start(
                    recovery.my_gen,
                    recovery.config,
                    recovery.resume_state,
                    recovery.reason,
                    recovery.released,
                )
                .await
            }
            InitialChangePlan::Resolve(plan) => {
                let backend = active_backend();
                match plan.preflight {
                    PreflightStatus::AvailabilityOnly => ensure_backend_available(&backend).await?,
                    PreflightStatus::AccessVerified => preflight_access(&backend).await?,
                }
                let devices = backend.devices().await;
                let resolved = select_camera_format(&devices, &plan.config)?;
                self.commit_or_apply_resolved_change(
                    backend,
                    plan.expected_gen,
                    plan.config,
                    resolved,
                    plan.origin,
                    plan.preflight,
                )
                .await
            }
        }
    }

    async fn commit_or_apply_resolved_change(
        &self,
        backend: Arc<dyn CameraBackend>,
        expected_gen: u64,
        mut config: CameraSessionConfig,
        mut resolved: ResolvedCaptureConfig,
        origin: ChangeOrigin,
        mut preflight: PreflightStatus,
    ) -> Result<(), CameraError> {
        loop {
            let decision = self.inner.lock_data().decide_resolved_change(
                expected_gen,
                config,
                resolved,
                origin,
                preflight,
            )?;

            match decision {
                ResolvedChangeDecision::Done => return Ok(()),
                ResolvedChangeDecision::NeedsPreflight {
                    config: next_config,
                    resolved: next_resolved,
                } => {
                    preflight_access(&backend).await?;
                    config = *next_config;
                    resolved = *next_resolved;
                    preflight = PreflightStatus::AccessVerified;
                }
                ResolvedChangeDecision::RecoverInterrupted(recovery) => {
                    return self
                        .recover_interrupted_start_with_backend(
                            backend,
                            recovery.my_gen,
                            recovery.config,
                            recovery.resume_state,
                            recovery.reason,
                            recovery.released,
                        )
                        .await;
                }
                ResolvedChangeDecision::ReconfigureInPlace(plan) => {
                    return self.apply_in_place_reconfigure(*plan).await;
                }
                ResolvedChangeDecision::ReplaceCapture(plan) => {
                    match self
                        .replace_capture(
                            backend.clone(),
                            plan.expected_gen,
                            plan.config.clone(),
                            plan.resolved.clone(),
                        )
                        .await?
                    {
                        ReplaceCaptureOutcome::Applied => return Ok(()),
                        ReplaceCaptureOutcome::Interrupted => {
                            config = plan.config;
                            resolved = plan.resolved;
                        }
                    }
                }
            }
        }
    }

    async fn apply_in_place_reconfigure(
        &self,
        plan: InPlaceReconfigurePlan,
    ) -> Result<(), CameraError> {
        let pause_in_background = plan.config.pause_in_background;
        let effective_stab = match plan
            .capture
            .reconfigure(plan.resolved.format, plan.resolved.fps, plan.requested_stab)
            .await
        {
            Ok(stab) => stab,
            Err(error) => {
                let events = {
                    let data = self.inner.lock_data();
                    (data.lifecycle.is_current(plan.my_gen)
                        && data.ownership.capture_epoch() == plan.capture_epoch)
                        .then(|| self.inner.events.snapshot())
                };
                if let Some(events) = events {
                    events.emit_error(&error);
                }
                return Err(error);
            }
        };

        let commit = self.inner.lock_data().commit_in_place_reconfigure(
            InPlaceReconfigureUpdate {
                my_gen: plan.my_gen,
                capture_epoch: plan.capture_epoch,
                config: plan.config,
                resolved: plan.resolved,
                effective_stab,
            },
            self.inner.notifications(),
        )?;
        commit.finish();

        if pause_in_background && is_backgrounded() {
            self.ensure_lifecycle_watcher();
            self.handle_app_lifecycle(Lifecycle::Background).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::{Future, ready};
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::backend::{
        BackendFuture, BackendId, BackendSessionEvent, BackendSubscription, CameraBackend,
        CaptureHandle, CaptureStartRequest, DevicesObserver, FrameSink, SessionEventObserver,
        install_global_backend, lock_global_backend_for_test,
    };
    use crate::channel::OneShot;
    use crate::error::{CameraErrorKind, EIO};
    use crate::frame::Rotation;
    use crate::session::lifecycle::{PendingSwitch, settle_switch_waiters};
    use crate::types::{
        Authorization, CameraDevice, CameraFacing, CameraFormat, ExposureMode, FocusMode,
        InterruptionReason, Lens, NormalizedPoint, TorchMode,
    };

    type SlotQueue<T> = Mutex<VecDeque<Arc<OneShot<T>>>>;

    struct BackendGuard(Option<Arc<dyn CameraBackend>>);

    impl Drop for BackendGuard {
        fn drop(&mut self) {
            install_global_backend(self.0.take());
        }
    }

    fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        let mut cx = Context::from_waker(Waker::noop());
        Pin::new(future).poll(&mut cx)
    }

    fn ready_val<F: Future>(future: F) -> F::Output {
        let mut pinned = Box::pin(future);
        match poll_once(&mut pinned) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("expected test future to complete synchronously"),
        }
    }

    struct DeferredCapture {
        reconfigure_calls: Arc<AtomicUsize>,
        reconfigure_slots: SlotQueue<Result<StabilizationMode, CameraError>>,
        pause_slots: SlotQueue<Result<(), CameraError>>,
        stop_slots: SlotQueue<Result<(), CameraError>>,
        defer_reconfigure: Mutex<bool>,
        defer_pause: Mutex<bool>,
        defer_stop: Mutex<bool>,
    }

    impl DeferredCapture {
        fn new(reconfigure_calls: Arc<AtomicUsize>) -> Self {
            Self {
                reconfigure_calls,
                reconfigure_slots: Mutex::new(VecDeque::new()),
                pause_slots: Mutex::new(VecDeque::new()),
                stop_slots: Mutex::new(VecDeque::new()),
                defer_reconfigure: Mutex::new(false),
                defer_pause: Mutex::new(false),
                defer_stop: Mutex::new(false),
            }
        }

        fn set_defer_reconfigure(&self, defer: bool) {
            *self.defer_reconfigure.lock().unwrap() = defer;
        }

        fn set_defer_pause(&self, defer: bool) {
            *self.defer_pause.lock().unwrap() = defer;
        }

        fn set_defer_stop(&self, defer: bool) {
            *self.defer_stop.lock().unwrap() = defer;
        }

        fn complete_next_reconfigure(
            &self,
            result: Result<StabilizationMode, CameraError>,
        ) -> bool {
            let slot = self.reconfigure_slots.lock().unwrap().pop_front();
            let Some(slot) = slot else {
                return false;
            };
            slot.resolve(result);
            true
        }

        fn complete_next_pause(&self, result: Result<(), CameraError>) -> bool {
            let slot = self.pause_slots.lock().unwrap().pop_front();
            let Some(slot) = slot else {
                return false;
            };
            slot.resolve(result);
            true
        }

        fn complete_next_stop(&self) -> bool {
            let slot = self.stop_slots.lock().unwrap().pop_front();
            let Some(slot) = slot else {
                return false;
            };
            slot.resolve(Ok(()));
            true
        }
    }

    impl CaptureHandle for DeferredCapture {
        fn set_paused(&self, _paused: bool) -> BackendFuture<Result<(), CameraError>> {
            if *self.defer_pause.lock().unwrap() {
                let slot = Arc::new(OneShot::new());
                self.pause_slots.lock().unwrap().push_back(slot.clone());
                return Box::pin(std::future::poll_fn(move |cx| slot.poll_wait(cx)));
            }
            Box::pin(ready(Ok(())))
        }

        fn reconfigure(
            &self,
            _format: CameraFormat,
            _fps: f64,
            stabilization: StabilizationMode,
        ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
            self.reconfigure_calls.fetch_add(1, Ordering::AcqRel);
            if *self.defer_reconfigure.lock().unwrap() {
                let slot = Arc::new(OneShot::new());
                self.reconfigure_slots
                    .lock()
                    .unwrap()
                    .push_back(slot.clone());
                return Box::pin(std::future::poll_fn(move |cx| slot.poll_wait(cx)));
            }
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
            if *self.defer_stop.lock().unwrap() {
                let slot = Arc::new(OneShot::new());
                self.stop_slots.lock().unwrap().push_back(slot.clone());
                return Box::pin(std::future::poll_fn(move |cx| slot.poll_wait(cx)));
            }
            Box::pin(ready(Ok(())))
        }

        fn stop_sync(&self) {}
    }

    struct GatedReconfigureBackend {
        devices: Vec<CameraDevice>,
        defer_devices: Mutex<bool>,
        devices_slots: SlotQueue<Vec<CameraDevice>>,
        defer_starts: Mutex<bool>,
        defer_capture_pause: Mutex<bool>,
        start_slots: SlotQueue<Result<Arc<dyn CaptureHandle>, CameraError>>,
        captures: Mutex<Vec<(String, Arc<DeferredCapture>)>>,
        observers: Mutex<Vec<SessionEventObserver>>,
        reconfigure_calls: Arc<AtomicUsize>,
    }

    impl GatedReconfigureBackend {
        fn new() -> Self {
            let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
            let hd = CameraFormat::new(1280, 720, 15.0, 60.0);
            let cam_a = CameraDevice::new("cam-a", "Cam A", CameraFacing::Back, Lens::Wide)
                .with_default(true)
                .with_formats(vec![fhd, hd]);
            let cam_b = CameraDevice::new("cam-b", "Cam B", CameraFacing::Front, Lens::Wide)
                .with_formats(vec![hd]);
            Self {
                devices: vec![cam_a, cam_b],
                defer_devices: Mutex::new(false),
                devices_slots: Mutex::new(VecDeque::new()),
                defer_starts: Mutex::new(false),
                defer_capture_pause: Mutex::new(false),
                start_slots: Mutex::new(VecDeque::new()),
                captures: Mutex::new(Vec::new()),
                observers: Mutex::new(Vec::new()),
                reconfigure_calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn set_defer_devices(&self, defer: bool) {
            *self.defer_devices.lock().unwrap() = defer;
        }

        fn set_defer_starts(&self, defer: bool) {
            *self.defer_starts.lock().unwrap() = defer;
        }

        fn set_defer_capture_pause(&self, defer: bool) {
            *self.defer_capture_pause.lock().unwrap() = defer;
        }

        fn complete_next_devices(&self) -> bool {
            let slot = self.devices_slots.lock().unwrap().pop_front();
            let Some(slot) = slot else {
                return false;
            };
            slot.resolve(self.devices.clone());
            true
        }

        fn complete_next_start(&self) -> bool {
            let slot = self.start_slots.lock().unwrap().pop_front();
            let Some(slot) = slot else {
                return false;
            };
            let capture = self.captures.lock().unwrap().last().unwrap().1.clone();
            slot.resolve(Ok(capture));
            true
        }

        fn last_capture(&self) -> Arc<DeferredCapture> {
            self.captures.lock().unwrap().last().unwrap().1.clone()
        }

        fn emit_on_last(&self, event: BackendSessionEvent) {
            let observer = self.observers.lock().unwrap().last().unwrap().clone();
            observer(event);
        }

        fn start_count(&self) -> usize {
            self.captures.lock().unwrap().len()
        }

        fn reconfigure_count(&self) -> usize {
            self.reconfigure_calls.load(Ordering::Acquire)
        }
    }

    impl CameraBackend for GatedReconfigureBackend {
        fn backend_id(&self) -> BackendId {
            BackendId::new(8401)
        }

        fn available(&self) -> BackendFuture<bool> {
            Box::pin(ready(true))
        }

        fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
            if *self.defer_devices.lock().unwrap() {
                let slot = Arc::new(OneShot::new());
                self.devices_slots.lock().unwrap().push_back(slot.clone());
                return Box::pin(std::future::poll_fn(move |cx| slot.poll_wait(cx)));
            }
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
            observer: SessionEventObserver,
            _frames: FrameSink,
        ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
            self.observers.lock().unwrap().push(observer);
            let capture = Arc::new(DeferredCapture::new(self.reconfigure_calls.clone()));
            capture.set_defer_pause(*self.defer_capture_pause.lock().unwrap());
            self.captures
                .lock()
                .unwrap()
                .push((request.device_id, capture.clone()));
            if *self.defer_starts.lock().unwrap() {
                let slot = Arc::new(OneShot::new());
                self.start_slots.lock().unwrap().push_back(slot.clone());
                return Box::pin(std::future::poll_fn(move |cx| slot.poll_wait(cx)));
            }
            let handle: Arc<dyn CaptureHandle> = capture;
            Box::pin(ready(Ok(handle)))
        }
    }

    #[test]
    fn pending_switch_handoff_supersession_and_removal_settle_each_waiter_once() {
        let mut pending = PendingSwitch::new(1, CameraSessionState::Running);
        let pause_a = pending.update_target(CameraSessionState::Paused);
        assert!(pause_a.superseded.is_empty());
        let pause_b = pending.update_target(CameraSessionState::Paused);
        assert!(pause_b.superseded.is_empty());
        assert_eq!(pending.target_state, CameraSessionState::Paused);

        let mut pending = pending.handoff(2);
        assert_eq!(pending.generation, 2);
        assert_eq!(pending.target_state, CameraSessionState::Paused);

        let resume_a = pending.update_target(CameraSessionState::Running);
        assert_eq!(resume_a.superseded.len(), 2);
        settle_switch_waiters(resume_a.superseded, Err(superseded_error()));
        assert_eq!(pause_a.slot.try_take().unwrap().unwrap_err().code(), EIO);
        assert!(pause_a.slot.try_take().is_none());
        assert_eq!(pause_b.slot.try_take().unwrap().unwrap_err().code(), EIO);
        assert!(pause_b.slot.try_take().is_none());

        let resume_cancelled = pending.update_target(CameraSessionState::Running);
        pending.remove_waiter(resume_cancelled.waiter_id);

        pending.settle_all(Ok(()));
        assert!(resume_a.slot.try_take().unwrap().is_ok());
        assert!(resume_a.slot.try_take().is_none());
        assert!(resume_cancelled.slot.try_take().is_none());
    }

    #[test]
    fn interruption_and_recovery_racing_async_discovery_are_redecided_under_lock() {
        let _serial = lock_global_backend_for_test();
        let backend = Arc::new(GatedReconfigureBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
        let hd = CameraFormat::new(1280, 720, 15.0, 60.0);
        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("cam-a")
                .with_format(fhd)
                .with_pause_in_background(false),
        );
        ready_val(session.start()).unwrap();
        assert_eq!(backend.start_count(), 1);
        assert_eq!(backend.reconfigure_count(), 0);

        backend.set_defer_devices(true);
        let mut config_during_interrupt = Box::pin(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-a")
                    .with_format(hd)
                    .with_pause_in_background(false),
            ),
        );
        assert!(matches!(
            poll_once(&mut config_during_interrupt),
            Poll::Pending
        ));

        backend.emit_on_last(BackendSessionEvent::Interrupted {
            reason: InterruptionReason::System,
        });
        assert_eq!(session.state(), CameraSessionState::Interrupted);

        assert!(backend.complete_next_devices());
        assert!(matches!(
            poll_once(&mut config_during_interrupt),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(session.state(), CameraSessionState::Interrupted);
        assert_eq!(backend.reconfigure_count(), 0);
        assert_eq!(backend.start_count(), 1);

        backend.set_defer_devices(false);
        backend.emit_on_last(BackendSessionEvent::InterruptionEnded {
            reason: InterruptionReason::System,
        });
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(session.format(), Some(hd));
        assert_eq!(backend.start_count(), 2);

        backend.emit_on_last(BackendSessionEvent::Interrupted {
            reason: InterruptionReason::System,
        });
        assert_eq!(session.state(), CameraSessionState::Interrupted);

        backend.set_defer_devices(true);
        let mut switch_during_recovery = Box::pin(session.switch_device("cam-b"));
        assert!(matches!(
            poll_once(&mut switch_during_recovery),
            Poll::Pending
        ));

        backend.emit_on_last(BackendSessionEvent::InterruptionEnded {
            reason: InterruptionReason::System,
        });
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(
            session.device().as_ref().map(|d| d.id.as_str()),
            Some("cam-a")
        );

        assert!(backend.complete_next_devices());
        assert!(matches!(
            poll_once(&mut switch_during_recovery),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(
            session.device().as_ref().map(|d| d.id.as_str()),
            Some("cam-b")
        );
        assert_eq!(backend.start_count(), 3);

        ready_val(session.close());
    }

    #[test]
    fn in_place_reconfigure_failure_and_supersession_report_errors_only_when_current() {
        let _serial = lock_global_backend_for_test();
        let backend = Arc::new(GatedReconfigureBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
        let hd = CameraFormat::new(1280, 720, 15.0, 60.0);
        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("cam-a")
                .with_format(fhd)
                .with_pause_in_background(false),
        );
        let errors = Arc::new(Mutex::new(Vec::<CameraErrorKind>::new()));
        let error_sink = errors.clone();
        let _err_sub = session.on_error(move |ev| error_sink.lock().unwrap().push(ev.kind));

        ready_val(session.start()).unwrap();
        let capture = backend.last_capture();
        capture.set_defer_reconfigure(true);

        let mut failing_reconfig = Box::pin(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-a")
                    .with_format(hd)
                    .with_pause_in_background(false),
            ),
        );
        assert!(matches!(poll_once(&mut failing_reconfig), Poll::Pending));
        assert!(capture.complete_next_reconfigure(Err(CameraError::new(
            CameraErrorKind::Io,
            "reconfigure failed",
        ))));
        assert_eq!(
            match poll_once(&mut failing_reconfig) {
                Poll::Ready(Err(err)) => err.code(),
                other => panic!("expected reconfigure error, got {other:?}"),
            },
            EIO
        );
        assert_eq!(*errors.lock().unwrap(), vec![CameraErrorKind::Io]);
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(session.format(), Some(fhd));

        let mut superseded_reconfig = Box::pin(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-a")
                    .with_format(hd)
                    .with_pause_in_background(false),
            ),
        );
        assert!(matches!(poll_once(&mut superseded_reconfig), Poll::Pending));

        capture.set_defer_reconfigure(false);
        ready_val(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-a")
                    .with_format(fhd)
                    .with_pause_in_background(false),
            ),
        )
        .unwrap();

        assert!(capture.complete_next_reconfigure(Err(CameraError::new(
            CameraErrorKind::Io,
            "stale reconfigure error",
        ))));
        assert!(matches!(
            poll_once(&mut superseded_reconfig),
            Poll::Ready(Err(_))
        ));
        assert_eq!(errors.lock().unwrap().len(), 1);
        assert_eq!(session.format(), Some(fhd));

        ready_val(session.close());
    }

    #[test]
    fn deferred_pause_during_replacement_reconciles_overlapping_resume_and_surfaces_pause_errors() {
        let _serial = lock_global_backend_for_test();
        let backend = Arc::new(GatedReconfigureBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("cam-a")
                .with_pause_in_background(false),
        );
        ready_val(session.start()).unwrap();

        backend.set_defer_starts(true);
        backend.set_defer_capture_pause(true);
        let mut switch_fut = Box::pin(session.switch_device("cam-b"));
        assert!(matches!(poll_once(&mut switch_fut), Poll::Pending));

        let mut pause_fut = Box::pin(session.pause());
        assert!(matches!(poll_once(&mut pause_fut), Poll::Pending));

        assert!(backend.complete_next_start());
        let capture_b = backend.last_capture();
        assert!(matches!(poll_once(&mut switch_fut), Poll::Pending));

        let mut resume_fut = Box::pin(session.resume());
        assert!(matches!(poll_once(&mut resume_fut), Poll::Pending));
        assert_eq!(
            match poll_once(&mut pause_fut) {
                Poll::Ready(Err(err)) => err.code(),
                other => panic!("expected superseded pause error, got {other:?}"),
            },
            EIO
        );

        assert!(capture_b.complete_next_pause(Ok(())));
        assert!(matches!(poll_once(&mut switch_fut), Poll::Pending));
        assert!(capture_b.complete_next_pause(Ok(())));
        assert!(matches!(poll_once(&mut switch_fut), Poll::Ready(Ok(()))));
        assert!(matches!(poll_once(&mut resume_fut), Poll::Ready(Ok(()))));
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(
            session.device().as_ref().map(|d| d.id.as_str()),
            Some("cam-b")
        );

        let mut failing_switch = Box::pin(session.switch_device("cam-a"));
        assert!(matches!(poll_once(&mut failing_switch), Poll::Pending));
        let mut failing_pause = Box::pin(session.pause());
        assert!(matches!(poll_once(&mut failing_pause), Poll::Pending));
        assert!(backend.complete_next_start());
        let capture_a = backend.last_capture();
        assert!(matches!(poll_once(&mut failing_switch), Poll::Pending));
        assert!(capture_a.complete_next_pause(Err(CameraError::new(
            CameraErrorKind::Io,
            "pause hardware failed",
        ))));
        assert_eq!(
            match poll_once(&mut failing_switch) {
                Poll::Ready(Err(err)) => err.code(),
                other => panic!("expected switch pause error, got {other:?}"),
            },
            EIO
        );
        assert_eq!(
            match poll_once(&mut failing_pause) {
                Poll::Ready(Err(err)) => err.code(),
                other => panic!("expected waiting pause error, got {other:?}"),
            },
            EIO
        );
        assert_eq!(session.state(), CameraSessionState::Idle);

        ready_val(session.close());
    }

    #[test]
    fn stopped_or_superseded_replacement_does_not_open_capture_after_previous_stop_completes() {
        let _serial = lock_global_backend_for_test();
        let backend = Arc::new(GatedReconfigureBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("cam-a")
                .with_pause_in_background(false),
        );
        ready_val(session.start()).unwrap();
        assert_eq!(backend.start_count(), 1);

        let first_capture = backend.last_capture();
        first_capture.set_defer_stop(true);

        let mut switch_fut = Box::pin(session.switch_device("cam-b"));
        assert!(matches!(poll_once(&mut switch_fut), Poll::Pending));
        assert_eq!(backend.start_count(), 1);

        ready_val(session.stop()).unwrap();
        assert_eq!(session.state(), CameraSessionState::Idle);

        assert!(first_capture.complete_next_stop());
        assert_eq!(
            match poll_once(&mut switch_fut) {
                Poll::Ready(Err(err)) => err.code(),
                other => panic!("expected superseded switch after stop, got {other:?}"),
            },
            EIO
        );
        assert_eq!(backend.start_count(), 1);
        assert_eq!(session.state(), CameraSessionState::Idle);

        ready_val(session.close());
    }

    #[test]
    fn stale_reconfigure_and_discovery_cannot_clobber_changes_accepted_while_interrupted() {
        let _serial = lock_global_backend_for_test();
        let backend = Arc::new(GatedReconfigureBackend::new());
        let _guard = BackendGuard(install_global_backend(Some(backend.clone())));

        let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
        let hd = CameraFormat::new(1280, 720, 15.0, 60.0);
        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("cam-a")
                .with_format(fhd)
                .with_pause_in_background(false),
        );
        ready_val(session.start()).unwrap();
        let capture = backend.last_capture();
        capture.set_defer_reconfigure(true);

        let mut stale_reconfig = Box::pin(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-a")
                    .with_format(hd)
                    .with_pause_in_background(false),
            ),
        );
        assert!(matches!(poll_once(&mut stale_reconfig), Poll::Pending));

        backend.emit_on_last(BackendSessionEvent::Interrupted {
            reason: InterruptionReason::System,
        });
        ready_val(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-b")
                    .with_pause_in_background(false),
            ),
        )
        .unwrap();

        assert!(capture.complete_next_reconfigure(Ok(StabilizationMode::Off)));
        assert_eq!(
            match poll_once(&mut stale_reconfig) {
                Poll::Ready(Err(err)) => err.code(),
                other => panic!("expected stale reconfigure rejection, got {other:?}"),
            },
            EIO
        );

        backend.set_defer_devices(true);
        let mut stale_switch = Box::pin(session.switch_device("cam-a"));
        assert!(matches!(poll_once(&mut stale_switch), Poll::Pending));

        ready_val(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-b")
                    .with_pause_in_background(false),
            ),
        )
        .unwrap();

        assert!(backend.complete_next_devices());
        assert_eq!(
            match poll_once(&mut stale_switch) {
                Poll::Ready(Err(err)) => err.code(),
                other => panic!("expected stale interrupted switch rejection, got {other:?}"),
            },
            EIO
        );

        backend.set_defer_devices(false);
        backend.emit_on_last(BackendSessionEvent::InterruptionEnded {
            reason: InterruptionReason::System,
        });
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(
            session.device().as_ref().map(|d| d.id.as_str()),
            Some("cam-b")
        );

        ready_val(session.close());
    }
}
