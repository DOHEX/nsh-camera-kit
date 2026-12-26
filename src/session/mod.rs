mod consumers;
pub(crate) mod js;
mod lease;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};

use nsh_core::element::{EngineId, Owner, create_root, engine_id};
use nsh_core::platform::Lifecycle;
use nsh_core::prelude::{effect, lifecycle, spawn, untracked};

use self::consumers::FrameConsumers;
pub use self::consumers::{FrameConsumerOptions, FrameSubscription};
use self::lease::DeviceLease;
use crate::backend::{
    AttachedPreviews, BackendFuture, BackendSessionEvent, BackendSubscription, CameraBackend,
    CaptureHandle, CaptureStartRequest, FrameSink, PreferredPixelFormat, PreviewAttachment,
    PreviewViewId, SessionEventObserver, active_backend, is_surface_supported,
};
use crate::camera::{CameraSubscription, EventReceiver};
use crate::channel::{EventChannel, OneShot, StopFlag};
use crate::error::{CameraError, CameraErrorKind};
use crate::format::{CameraSessionConfig, ResolvedCaptureConfig, select_camera_format};
use crate::frame::{Frame, Rotation};
use crate::geometry::{CameraViewFit, CameraViewMirror};
use crate::types::{
    Authorization, CameraControlsEvent, CameraDevice, CameraErrorEvent, CameraFacing, CameraFormat,
    CameraInterruptedEvent, CameraSessionEvent, CameraSessionState, CameraStateEvent, ExposureMode,
    FocusMode, InterruptionReason, NormalizedPoint, StabilizationMode, TorchMode,
};

pub(crate) type SessionObserver = Arc<dyn Fn(CameraSessionEvent) + Send + Sync>;
pub(crate) type PreviewObserver = Arc<dyn Fn(PreviewSnapshot) + Send + Sync>;
type DirectSessionListener = Rc<dyn Fn(CameraSessionEvent)>;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct PreviewSnapshot {
    pub(crate) facing: Option<CameraFacing>,
    pub(crate) format: Option<CameraFormat>,
    pub(crate) rotation: Rotation,
}

struct PreviewNotification {
    snapshot: PreviewSnapshot,
    observers: Vec<PreviewObserver>,
}

impl PreviewNotification {
    fn emit(self) {
        for observer in self.observers {
            observer(self.snapshot);
        }
    }
}

thread_local! {
    static DIRECT_SESSION_LISTENERS: RefCell<HashMap<u64, DirectSessionListener>> =
        RefCell::new(HashMap::new());
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CAPTURE_TOKEN: AtomicU64 = AtomicU64::new(1);
static NEXT_DEVICE_SUBSCRIPTION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_DIRECT_SESSION_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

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

#[derive(Debug, Clone, Copy)]
enum ControlDomain {
    Zoom,
    Torch,
    ExposureBias,
    Focus,
    Exposure,
}

#[derive(Debug, Default)]
struct ControlSeqs {
    next: u64,
    zoom: u64,
    torch: u64,
    exposure_bias: u64,
    focus: u64,
    exposure: u64,
}

impl ControlSeqs {
    fn issue(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    fn slot_mut(&mut self, domain: ControlDomain) -> &mut u64 {
        match domain {
            ControlDomain::Zoom => &mut self.zoom,
            ControlDomain::Torch => &mut self.torch,
            ControlDomain::ExposureBias => &mut self.exposure_bias,
            ControlDomain::Focus => &mut self.focus,
            ControlDomain::Exposure => &mut self.exposure,
        }
    }

    fn try_commit(&mut self, domain: ControlDomain, seq: u64) -> bool {
        let slot = self.slot_mut(domain);
        if seq < *slot {
            return false;
        }
        *slot = seq;
        true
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

struct ActiveDeviceSubscription {
    id: u64,
    subscription: BackendSubscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HardwarePauseState {
    Known(bool),
    Uncertain,
}

struct PauseWaiterWakers {
    wakers: Mutex<Vec<(u64, Waker)>>,
}

impl PauseWaiterWakers {
    fn new() -> Self {
        Self {
            wakers: Mutex::new(Vec::new()),
        }
    }

    fn register(&self, id: u64, waker: &Waker) {
        let mut wakers = self
            .wakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, existing)) = wakers.iter_mut().find(|(entry_id, _)| *entry_id == id) {
            if !existing.will_wake(waker) {
                existing.clone_from(waker);
            }
        } else {
            wakers.push((id, waker.clone()));
        }
    }

    fn remove(&self, id: u64) {
        let mut wakers = self
            .wakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        wakers.retain(|(entry_id, _)| *entry_id != id);
    }

    fn wake_all(&self) {
        let wakers = {
            let mut guard = self
                .wakers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *guard)
        };
        for (_, waker) in wakers {
            waker.wake();
        }
    }
}

impl std::task::Wake for PauseWaiterWakers {
    fn wake(self: Arc<Self>) {
        self.wake_all();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wake_all();
    }
}

struct PauseWaiter {
    id: u64,
    target_paused: bool,
    slot: Arc<OneShot<Result<(), CameraError>>>,
}

fn settle_pause_waiters(waiters: Vec<PauseWaiter>, result: Result<(), CameraError>) {
    for waiter in waiters {
        waiter.slot.resolve(result.clone());
    }
}

struct PendingPause {
    capture_epoch: u64,
    capture: Arc<dyn CaptureHandle>,
    desired_paused: bool,
    in_flight_target: Option<bool>,
    in_flight_future: Option<BackendFuture<Result<(), CameraError>>>,
    polling: bool,
    next_waiter_id: u64,
    waiters: Vec<PauseWaiter>,
    wakers: Arc<PauseWaiterWakers>,
}

struct PauseRegistration {
    waiter_id: u64,
    slot: Arc<OneShot<Result<(), CameraError>>>,
    superseded: Vec<PauseWaiter>,
}

impl PendingPause {
    fn new(
        capture_epoch: u64,
        capture: Arc<dyn CaptureHandle>,
        target_paused: bool,
    ) -> (Self, PauseRegistration) {
        let slot = Arc::new(OneShot::new());
        let waiter_id = 1;
        let pending = Self {
            capture_epoch,
            capture,
            desired_paused: target_paused,
            in_flight_target: None,
            in_flight_future: None,
            polling: false,
            next_waiter_id: 2,
            waiters: vec![PauseWaiter {
                id: waiter_id,
                target_paused,
                slot: slot.clone(),
            }],
            wakers: Arc::new(PauseWaiterWakers::new()),
        };
        (
            pending,
            PauseRegistration {
                waiter_id,
                slot,
                superseded: Vec::new(),
            },
        )
    }

    fn update_target(&mut self, target_paused: bool) -> PauseRegistration {
        let mut superseded = Vec::new();
        if self.desired_paused != target_paused {
            self.desired_paused = target_paused;
            let mut kept = Vec::new();
            for waiter in self.waiters.drain(..) {
                if waiter.target_paused == target_paused {
                    kept.push(waiter);
                } else {
                    self.wakers.remove(waiter.id);
                    superseded.push(waiter);
                }
            }
            self.waiters = kept;
        }
        let id = self.next_waiter_id;
        self.next_waiter_id = id.wrapping_add(1);
        let slot = Arc::new(OneShot::new());
        self.waiters.push(PauseWaiter {
            id,
            target_paused,
            slot: slot.clone(),
        });
        PauseRegistration {
            waiter_id: id,
            slot,
            superseded,
        }
    }

    fn settle_all(self, result: Result<(), CameraError>) {
        let PendingPause {
            in_flight_future,
            waiters,
            wakers,
            ..
        } = self;
        drop(in_flight_future);
        settle_pause_waiters(waiters, result);
        wakers.wake_all();
    }
}

struct PausePollGuard<'a> {
    inner: &'a SessionInner,
    capture_epoch: u64,
    armed: bool,
}

impl Drop for PausePollGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let wakers = {
            let mut data = self.inner.lock_data();
            let Some(pending) = data
                .pending_pause
                .as_mut()
                .filter(|pending| pending.capture_epoch == self.capture_epoch)
            else {
                return;
            };
            pending.polling = false;
            pending.in_flight_target = None;
            pending.wakers.clone()
        };
        wakers.wake_all();
    }
}

struct PauseFuture<'a> {
    inner: &'a SessionInner,
    capture_epoch: u64,
    waiter_id: u64,
    slot: Arc<OneShot<Result<(), CameraError>>>,
}

impl Future for PauseFuture<'_> {
    type Output = Result<(), CameraError>;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        enum Step {
            Ready(Result<(), CameraError>),
            Pending,
            Drive {
                driver_waker: Waker,
                capture: Arc<dyn CaptureHandle>,
                target: bool,
                future: Option<BackendFuture<Result<(), CameraError>>>,
            },
        }

        loop {
            let step = {
                let mut data = self.inner.lock_data();
                if let Some(result) = self.slot.try_take() {
                    Step::Ready(result)
                } else if let Some(pending) = data
                    .pending_pause
                    .as_mut()
                    .filter(|pending| pending.capture_epoch == self.capture_epoch)
                {
                    pending.wakers.register(self.waiter_id, cx.waker());
                    if let Poll::Ready(result) = self.slot.poll_wait(cx) {
                        Step::Ready(result)
                    } else if pending.polling {
                        Step::Pending
                    } else {
                        pending.polling = true;
                        let driver_waker = Waker::from(pending.wakers.clone());
                        let (future, target) = if let (Some(future), Some(target)) =
                            (pending.in_flight_future.take(), pending.in_flight_target)
                        {
                            (Some(future), target)
                        } else {
                            let target = pending.desired_paused;
                            pending.in_flight_target = Some(target);
                            (None, target)
                        };
                        let capture = pending.capture.clone();
                        Step::Drive {
                            driver_waker,
                            capture,
                            target,
                            future,
                        }
                    }
                } else {
                    Step::Ready(
                        self.slot
                            .try_take()
                            .unwrap_or_else(|| Err(superseded_error())),
                    )
                }
            };

            let (driver_waker, capture, target, existing_future) = match step {
                Step::Ready(result) => return Poll::Ready(result),
                Step::Pending => return Poll::Pending,
                Step::Drive {
                    driver_waker,
                    capture,
                    target,
                    future,
                } => (driver_waker, capture, target, future),
            };

            let mut poll_guard = PausePollGuard {
                inner: self.inner,
                capture_epoch: self.capture_epoch,
                armed: true,
            };
            let mut future = existing_future.unwrap_or_else(|| capture.set_paused(target));
            let mut driver_cx = Context::from_waker(&driver_waker);
            match future.as_mut().poll(&mut driver_cx) {
                Poll::Pending => {
                    let outcome = {
                        let mut data = self.inner.lock_data();
                        if let Some(pending) = data
                            .pending_pause
                            .as_mut()
                            .filter(|pending| pending.capture_epoch == self.capture_epoch)
                        {
                            pending.in_flight_future = Some(future);
                            pending.polling = false;
                            poll_guard.armed = false;
                            self.slot.try_take().map(Some)
                        } else {
                            poll_guard.armed = false;
                            Some(None)
                        }
                    };
                    return match outcome {
                        None => Poll::Pending,
                        Some(Some(result)) => Poll::Ready(result),
                        Some(None) => Poll::Ready(
                            self.slot
                                .try_take()
                                .unwrap_or_else(|| Err(superseded_error())),
                        ),
                    };
                }
                Poll::Ready(result) => {
                    drop(future);
                    let finish = {
                        let mut data = self.inner.lock_data();
                        poll_guard.armed = false;
                        let matches_epoch = data
                            .pending_pause
                            .as_ref()
                            .is_some_and(|pending| pending.capture_epoch == self.capture_epoch);
                        if !matches_epoch {
                            None
                        } else {
                            match result {
                                Ok(()) => {
                                    data.hardware_paused = HardwarePauseState::Known(target);
                                    let desired = data
                                        .pending_pause
                                        .as_ref()
                                        .expect("pending pause checked")
                                        .desired_paused;
                                    if desired == target {
                                        let pending = data.pending_pause.take().expect("checked");
                                        let final_state = if target {
                                            CameraSessionState::Paused
                                        } else {
                                            CameraSessionState::Running
                                        };
                                        let transition = if matches!(
                                            data.state,
                                            CameraSessionState::Running
                                                | CameraSessionState::Paused
                                        ) && data.state != final_state
                                        {
                                            let previous = data.state;
                                            data.state = final_state;
                                            Some(CameraStateEvent::new(previous, final_state))
                                        } else {
                                            None
                                        };
                                        Some(Ok((
                                            transition,
                                            None,
                                            pending,
                                            Ok(()),
                                            data.snapshot_observers(),
                                        )))
                                    } else {
                                        let pending = data.pending_pause.as_mut().expect("checked");
                                        pending.polling = false;
                                        pending.in_flight_target = None;
                                        Some(Err(()))
                                    }
                                }
                                Err(error) => {
                                    let desired = data
                                        .pending_pause
                                        .as_ref()
                                        .expect("pending pause checked")
                                        .desired_paused;
                                    if desired != target {
                                        if data.hardware_paused
                                            == HardwarePauseState::Known(desired)
                                        {
                                            let pending =
                                                data.pending_pause.take().expect("checked");
                                            let final_state = if desired {
                                                CameraSessionState::Paused
                                            } else {
                                                CameraSessionState::Running
                                            };
                                            let transition = if matches!(
                                                data.state,
                                                CameraSessionState::Running
                                                    | CameraSessionState::Paused
                                            ) && data.state != final_state
                                            {
                                                let previous = data.state;
                                                data.state = final_state;
                                                Some(CameraStateEvent::new(previous, final_state))
                                            } else {
                                                None
                                            };
                                            Some(Ok((
                                                transition,
                                                None,
                                                pending,
                                                Ok(()),
                                                data.snapshot_observers(),
                                            )))
                                        } else {
                                            let pending =
                                                data.pending_pause.as_mut().expect("checked");
                                            pending.polling = false;
                                            pending.in_flight_target = None;
                                            Some(Err(()))
                                        }
                                    } else {
                                        let pending = data.pending_pause.take().expect("checked");
                                        let transition = match data.hardware_paused {
                                            HardwarePauseState::Known(hw_paused)
                                                if matches!(
                                                    data.state,
                                                    CameraSessionState::Running
                                                        | CameraSessionState::Paused
                                                ) =>
                                            {
                                                let actual_state = if hw_paused {
                                                    CameraSessionState::Paused
                                                } else {
                                                    CameraSessionState::Running
                                                };
                                                if data.state != actual_state {
                                                    let previous = data.state;
                                                    data.state = actual_state;
                                                    Some(CameraStateEvent::new(
                                                        previous,
                                                        actual_state,
                                                    ))
                                                } else {
                                                    None
                                                }
                                            }
                                            _ => None,
                                        };
                                        Some(Ok((
                                            transition,
                                            Some(error.clone()),
                                            pending,
                                            Err(error),
                                            data.snapshot_observers(),
                                        )))
                                    }
                                }
                            }
                        }
                    };

                    match finish {
                        None => {
                            return Poll::Ready(
                                self.slot
                                    .try_take()
                                    .unwrap_or_else(|| Err(superseded_error())),
                            );
                        }
                        Some(Err(())) => continue,
                        Some(Ok((transition, error_event, pending, settle_result, observers))) => {
                            if let Some(state_event) = transition {
                                emit_to(&observers, CameraSessionEvent::State(state_event));
                            }
                            if let Some(error) = error_event {
                                emit_to(
                                    &observers,
                                    CameraSessionEvent::Error(CameraErrorEvent::from_error(&error)),
                                );
                            }
                            pending.settle_all(settle_result.clone());
                            return Poll::Ready(self.slot.try_take().unwrap_or(settle_result));
                        }
                    }
                }
            }
        }
    }
}

impl Drop for PauseFuture<'_> {
    fn drop(&mut self) {
        let mut data = self.inner.lock_data();
        if let Some(pending) = data
            .pending_pause
            .as_mut()
            .filter(|pending| pending.capture_epoch == self.capture_epoch)
        {
            pending.wakers.remove(self.waiter_id);
            pending.waiters.retain(|waiter| waiter.id != self.waiter_id);
        }
    }
}

struct SessionData {
    config: CameraSessionConfig,
    state: CameraSessionState,
    generation: u64,
    capture_epoch: u64,
    control_seqs: ControlSeqs,
    active: Option<ResolvedCaptureConfig>,
    preview_rotation: Rotation,
    last_preview_snapshot: PreviewSnapshot,
    watched_device_id: Option<String>,
    controls: CameraControlsEvent,
    backend: Option<Arc<dyn CameraBackend>>,
    capture: Option<Arc<dyn CaptureHandle>>,
    capture_token: Option<u64>,
    hardware_paused: HardwarePauseState,
    pending_pause: Option<PendingPause>,
    pending_switch: Option<PendingSwitch>,
    frame_consumers: FrameConsumers,
    lease: Option<DeviceLease>,
    device_subscription: Option<ActiveDeviceSubscription>,
    interruption: Option<ActiveInterruption>,
    pending_startup_interruption: Option<InterruptionReason>,
    lifecycle_watcher: Option<(EngineId, Arc<StopFlag>)>,
    next_observer_id: u64,
    observers: Vec<(u64, SessionObserver)>,
    next_preview_observer_id: u64,
    preview_observers: Vec<(u64, PreviewObserver)>,
}

impl SessionData {
    fn new(config: CameraSessionConfig) -> Self {
        Self {
            config,
            state: CameraSessionState::Idle,
            generation: 0,
            capture_epoch: 0,
            control_seqs: ControlSeqs::default(),
            active: None,
            preview_rotation: Rotation::Upright,
            last_preview_snapshot: PreviewSnapshot::default(),
            watched_device_id: None,
            controls: CameraControlsEvent::default(),
            backend: None,
            capture: None,
            capture_token: None,
            hardware_paused: HardwarePauseState::Known(false),
            pending_pause: None,
            pending_switch: None,
            frame_consumers: FrameConsumers::new(),
            lease: None,
            device_subscription: None,
            interruption: None,
            pending_startup_interruption: None,
            lifecycle_watcher: None,
            next_observer_id: 1,
            observers: Vec::new(),
            next_preview_observer_id: 1,
            preview_observers: Vec::new(),
        }
    }

    fn snapshot_observers(&self) -> Vec<SessionObserver> {
        self.observers
            .iter()
            .map(|(_, observer)| observer.clone())
            .collect()
    }

    fn current_preview_snapshot(&self) -> PreviewSnapshot {
        PreviewSnapshot {
            facing: self.active.as_ref().map(|active| active.device.facing),
            format: self.active.as_ref().map(|active| active.format),
            rotation: self.preview_rotation,
        }
    }

    fn take_preview_notification(&mut self) -> Option<PreviewNotification> {
        let next = self.current_preview_snapshot();
        if next == self.last_preview_snapshot {
            return None;
        }
        self.last_preview_snapshot = next;
        let observers = self
            .preview_observers
            .iter()
            .map(|(_, observer)| observer.clone())
            .collect();
        Some(PreviewNotification {
            snapshot: next,
            observers,
        })
    }

    fn bump_capture_epoch(&mut self) {
        self.capture_epoch = self.capture_epoch.wrapping_add(1);
        self.control_seqs = ControlSeqs::default();
    }

    fn take_capture(&mut self) -> Option<Arc<dyn CaptureHandle>> {
        self.bump_capture_epoch();
        self.capture_token = None;
        self.hardware_paused = HardwarePauseState::Known(false);
        self.capture.take()
    }

    fn set_capture(
        &mut self,
        capture: Arc<dyn CaptureHandle>,
        capture_token: u64,
        applied_paused: bool,
    ) {
        self.bump_capture_epoch();
        self.capture_token = Some(capture_token);
        self.hardware_paused = HardwarePauseState::Known(applied_paused);
        self.capture = Some(capture);
    }

    fn lends_frames_from(&self, capture_token: u64) -> bool {
        self.state == CameraSessionState::Running
            && self.capture_token == Some(capture_token)
            && self.hardware_paused != HardwarePauseState::Known(true)
            && self.pending_pause.as_ref().is_none_or(|pending| {
                !pending.desired_paused && pending.in_flight_target != Some(true)
            })
    }

    fn desired_active_state(&self, fallback: CameraSessionState) -> CameraSessionState {
        if let Some(pending) = self.pending_pause.as_ref() {
            if pending.desired_paused {
                CameraSessionState::Paused
            } else {
                CameraSessionState::Running
            }
        } else {
            fallback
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

    fn update_controls(
        &mut self,
        update: impl FnOnce(&mut CameraControlsEvent),
    ) -> Option<CameraControlsEvent> {
        let previous = self.controls;
        update(&mut self.controls);
        (self.controls != previous).then_some(self.controls)
    }

    fn replace_device_subscription(
        &mut self,
        subscription: ActiveDeviceSubscription,
    ) -> Option<BackendSubscription> {
        self.device_subscription
            .replace(subscription)
            .map(|previous| previous.subscription)
    }

    fn take_device_subscription(&mut self) -> Option<BackendSubscription> {
        self.device_subscription
            .take()
            .map(|active| active.subscription)
    }

    fn matches_device_subscription(&self, id: u64) -> bool {
        self.device_subscription
            .as_ref()
            .is_some_and(|active| active.id == id)
    }

    fn clear_active_hardware(&mut self) -> (ReleasedHardware, Option<CameraControlsEvent>) {
        self.active = None;
        self.backend = None;
        self.preview_rotation = Rotation::Upright;
        self.watched_device_id = None;
        self.interruption = None;
        self.pending_startup_interruption = None;
        let controls_reset =
            self.update_controls(|controls| *controls = CameraControlsEvent::default());
        let released = ReleasedHardware {
            capture: self.take_capture(),
            lease: self.lease.take(),
            device_subscription: self.take_device_subscription(),
            pending_switch: self.pending_switch.take(),
            pending_pause: self.pending_pause.take(),
        };
        (released, controls_reset)
    }

    fn abort_to_idle(&mut self) -> IdleTeardown {
        let previous = self.state;
        self.generation = self.generation.wrapping_add(1);
        self.state = CameraSessionState::Idle;
        let (released, controls_reset) = self.clear_active_hardware();
        let preview = self.take_preview_notification();
        let observers = self.snapshot_observers();
        IdleTeardown {
            previous,
            released,
            controls_reset,
            preview,
            observers,
        }
    }
}

struct ReleasedHardware {
    capture: Option<Arc<dyn CaptureHandle>>,
    lease: Option<DeviceLease>,
    device_subscription: Option<BackendSubscription>,
    pending_switch: Option<PendingSwitch>,
    pending_pause: Option<PendingPause>,
}

impl ReleasedHardware {
    fn settle_pending(&mut self, result: Result<(), CameraError>) {
        if let Some(pending) = self.pending_switch.take() {
            pending.settle_all(result.clone());
        }
        if let Some(pending) = self.pending_pause.take() {
            pending.settle_all(result);
        }
    }

    fn release_sync(mut self) {
        if let Some(sub) = self.device_subscription.take() {
            sub.cancel();
        }
        if let Some(pending) = self.pending_pause.take() {
            pending.settle_all(Err(superseded_error()));
        }
        if let Some(capture) = self.capture.take() {
            capture.stop_sync();
        }
        drop(self.lease.take());
        self.settle_pending(Err(superseded_error()));
    }

    async fn release_async(mut self) {
        if let Some(sub) = self.device_subscription.take() {
            sub.cancel();
        }
        if let Some(pending) = self.pending_pause.take() {
            pending.settle_all(Err(superseded_error()));
        }
        if let Some(capture) = self.capture.take() {
            let _ = capture.stop().await;
        }
        drop(self.lease.take());
        self.settle_pending(Err(superseded_error()));
    }
}

struct IdleTeardown {
    previous: CameraSessionState,
    released: ReleasedHardware,
    controls_reset: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    observers: Vec<SessionObserver>,
}

impl IdleTeardown {
    fn finish(self, emitted_previous: CameraSessionState) {
        self.released.release_sync();
        emit_preview(self.preview);
        if emitted_previous != CameraSessionState::Idle {
            emit_to(
                &self.observers,
                CameraSessionEvent::State(CameraStateEvent::new(
                    emitted_previous,
                    CameraSessionState::Idle,
                )),
            );
        }
        emit_controls_if_some(&self.observers, self.controls_reset);
    }
}

struct PendingStartGuard<'a> {
    inner: &'a SessionInner,
    generation: u64,
    emitted_state: CameraSessionState,
    pending_preview: Option<PreviewNotification>,
    pending_controls_reset: Option<CameraControlsEvent>,
    pending_observers: Vec<SessionObserver>,
    armed: bool,
}

impl<'a> PendingStartGuard<'a> {
    fn new(
        inner: &'a SessionInner,
        generation: u64,
        previous: CameraSessionState,
        preview: Option<PreviewNotification>,
        controls_reset: Option<CameraControlsEvent>,
        observers: Vec<SessionObserver>,
    ) -> Self {
        Self {
            inner,
            generation,
            emitted_state: previous,
            pending_preview: preview,
            pending_controls_reset: controls_reset,
            pending_observers: observers,
            armed: true,
        }
    }

    fn for_starting(inner: &'a SessionInner, generation: u64) -> Self {
        Self {
            inner,
            generation,
            emitted_state: CameraSessionState::Starting,
            pending_preview: None,
            pending_controls_reset: None,
            pending_observers: Vec::new(),
            armed: true,
        }
    }

    fn emit_starting(&mut self) {
        emit_preview(self.pending_preview.take());
        let observers = std::mem::take(&mut self.pending_observers);
        if self.emitted_state != CameraSessionState::Starting {
            emit_to(
                &observers,
                CameraSessionEvent::State(CameraStateEvent::new(
                    self.emitted_state,
                    CameraSessionState::Starting,
                )),
            );
            self.emitted_state = CameraSessionState::Starting;
        }
        emit_controls_if_some(&observers, self.pending_controls_reset.take());
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingStartGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let teardown = {
            let mut data = self.inner.lock_data();
            if data.generation != self.generation
                || data.state != CameraSessionState::Starting
                || data.capture.is_some()
            {
                return;
            }
            data.abort_to_idle()
        };
        let teardown = IdleTeardown {
            preview: self.pending_preview.take().or(teardown.preview),
            controls_reset: self
                .pending_controls_reset
                .take()
                .or(teardown.controls_reset),
            ..teardown
        };
        teardown.finish(self.emitted_state);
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
            if data.generation != self.generation
                || data.state == CameraSessionState::Closed
                || data.capture.is_some()
            {
                return;
            }
            if data
                .pending_switch
                .as_ref()
                .is_none_or(|pending| pending.generation != self.generation)
            {
                return;
            }
            data.abort_to_idle()
        };
        let previous = teardown.previous;
        teardown.finish(previous);
    }
}

struct UncommittedCapture(Option<Arc<dyn CaptureHandle>>);

impl UncommittedCapture {
    fn new(capture: Arc<dyn CaptureHandle>) -> Self {
        Self(Some(capture))
    }

    fn handle(&self) -> &Arc<dyn CaptureHandle> {
        self.0.as_ref().expect("uncommitted capture still held")
    }

    fn into_inner(mut self) -> Arc<dyn CaptureHandle> {
        self.0.take().expect("uncommitted capture still held")
    }
}

impl Drop for UncommittedCapture {
    fn drop(&mut self) {
        if let Some(capture) = self.0.take() {
            capture.stop_sync();
        }
    }
}

struct OpenedCapture {
    handle: Arc<dyn CaptureHandle>,
    controls: CameraControlsEvent,
    capture_token: u64,
    paused: bool,
}

struct CloseTransition {
    state_event: CameraStateEvent,
    controls_reset: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    released: ReleasedHardware,
    watcher: Option<Arc<StopFlag>>,
    observers: Vec<SessionObserver>,
}

pub(crate) struct SessionInner {
    session_id: u64,
    preferred_pixel_format: Arc<PreferredPixelFormat>,
    attached_previews: Arc<AttachedPreviews>,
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

    fn add_preview_observer(&self, observer: PreviewObserver) -> (u64, PreviewSnapshot) {
        let mut data = self.lock_data();
        let id = data.next_preview_observer_id;
        data.next_preview_observer_id = id.wrapping_add(1);
        data.preview_observers.push((id, observer));
        let snapshot = data.current_preview_snapshot();
        (id, snapshot)
    }

    fn remove_preview_observer(&self, id: u64) {
        let mut data = self.lock_data();
        data.preview_observers
            .retain(|(entry_id, _)| *entry_id != id);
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

    fn begin_close(&self) -> Option<CloseTransition> {
        let mut data = self.lock_data();
        if data.state == CameraSessionState::Closed {
            return None;
        }
        let previous = data.state;
        data.generation = data.generation.wrapping_add(1);
        data.state = CameraSessionState::Closed;
        let (released, controls_reset) = data.clear_active_hardware();
        let preview = data.take_preview_notification();
        let watcher = data.lifecycle_watcher.take().map(|(_, flag)| flag);
        let observers = data.snapshot_observers();
        Some(CloseTransition {
            state_event: CameraStateEvent::new(previous, CameraSessionState::Closed),
            controls_reset,
            preview,
            released,
            watcher,
            observers,
        })
    }

    pub(crate) fn close_sync(&self) {
        let Some(mut transition) = self.begin_close() else {
            return;
        };
        if let Some(flag) = transition.watcher {
            flag.notify();
        }
        transition.released.settle_pending(Err(closed_error()));
        transition.released.release_sync();
        emit_preview(transition.preview);
        emit_to(
            &transition.observers,
            CameraSessionEvent::State(transition.state_event),
        );
        emit_controls_if_some(&transition.observers, transition.controls_reset);
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        let (mut released, watcher) = {
            let mut data = self.lock_data();
            data.generation = data.generation.wrapping_add(1);
            data.state = CameraSessionState::Closed;
            data.observers.clear();
            data.preview_observers.clear();
            let watcher = data.lifecycle_watcher.take().map(|(_, flag)| flag);
            let (released, _) = data.clear_active_hardware();
            (released, watcher)
        };
        if let Some(flag) = watcher {
            flag.notify();
        }
        released.settle_pending(Err(closed_error()));
        released.release_sync();
    }
}

fn emit_to(observers: &[SessionObserver], event: CameraSessionEvent) {
    for observer in observers {
        observer(event.clone());
    }
}

fn emit_preview(notification: Option<PreviewNotification>) {
    if let Some(notification) = notification {
        notification.emit();
    }
}

fn emit_controls_if_some(observers: &[SessionObserver], event: Option<CameraControlsEvent>) {
    if let Some(event) = event {
        emit_to(observers, CameraSessionEvent::Controls(event));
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
    mut controls: CameraControlsEvent,
) -> Result<CameraControlsEvent, CameraError> {
    controls.clamp_for_device(device);
    controls.stabilization = if device.supports_stabilization {
        capture.effective_stabilization()
    } else {
        StabilizationMode::Off
    };

    let applied_zoom = capture.set_zoom(controls.zoom).await?;
    controls.zoom =
        CameraControlsEvent::clamp_ordered(applied_zoom, device.min_zoom, device.max_zoom);

    if device.has_torch && controls.torch == TorchMode::On {
        if device.supports_torch_level && (controls.torch_level - 1.0).abs() > f64::EPSILON {
            let applied = capture.set_torch_level(controls.torch_level).await?;
            controls.set_torch_level_state(applied);
        } else {
            capture.set_torch(TorchMode::On).await?;
            controls.set_torch_state(TorchMode::On);
        }
    }

    if let Some(range) = device.exposure_bias_range
        && controls.exposure_bias != 0.0
    {
        let applied = capture.set_exposure_bias(controls.exposure_bias).await?;
        controls.exposure_bias = CameraControlsEvent::clamp_ordered(applied, range.min, range.max);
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
                preferred_pixel_format: Arc::new(PreferredPixelFormat::new()),
                attached_previews: Arc::new(AttachedPreviews::new()),
                data: Mutex::new(SessionData::new(config)),
            }),
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.inner.session_id
    }

    pub(crate) fn subscribe_preview(
        &self,
        observer: PreviewObserver,
    ) -> (PreviewSnapshot, BackendSubscription) {
        let (observer_id, snapshot) = self.inner.add_preview_observer(observer);
        let weak = Arc::downgrade(&self.inner);
        let subscription = BackendSubscription::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.remove_preview_observer(observer_id);
            }
        });
        (snapshot, subscription)
    }

    fn notify_previews_changed(&self) {
        let capture = self.inner.lock_data().capture.clone();
        if let Some(capture) = capture {
            capture.on_previews_changed();
        }
    }

    pub(crate) fn attach_preview(
        &self,
        view_id: PreviewViewId,
        fit: CameraViewFit,
        mirror: CameraViewMirror,
    ) {
        self.inner.attached_previews.attach(PreviewAttachment {
            view_id,
            fit,
            mirror,
        });
        self.notify_previews_changed();
    }

    pub(crate) fn update_preview(
        &self,
        view_id: PreviewViewId,
        fit: CameraViewFit,
        mirror: CameraViewMirror,
    ) {
        if !self.inner.attached_previews.update(PreviewAttachment {
            view_id,
            fit,
            mirror,
        }) {
            return;
        }
        self.notify_previews_changed();
    }

    pub(crate) fn detach_preview(&self, view_id: PreviewViewId) {
        if !self.inner.attached_previews.detach(view_id) {
            return;
        }
        self.notify_previews_changed();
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
        let (epoch, seq, capture, device) =
            self.active_control_target(ControlDomain::Zoom, "set zoom")?;
        let clamped = CameraControlsEvent::clamp_ordered(zoom, device.min_zoom, device.max_zoom);
        let applied = capture.set_zoom(clamped).await?;
        let applied = CameraControlsEvent::clamp_ordered(applied, device.min_zoom, device.max_zoom);
        self.commit_control_update(epoch, ControlDomain::Zoom, seq, |controls| {
            controls.zoom = applied;
        })?;
        Ok(applied)
    }

    /// Sets the active [`CameraDevice`]'s torch mode.
    ///
    /// Fails with [`crate::ERR_UNSUPPORTED`] when the active device reports `has_torch == false`.
    pub async fn set_torch(&self, mode: TorchMode) -> Result<(), CameraError> {
        let (epoch, seq, capture, device) =
            self.active_control_target(ControlDomain::Torch, "set torch")?;
        if !device.has_torch {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!("camera device `{}` does not have a torch", device.id),
            ));
        }
        capture.set_torch(mode).await?;
        self.commit_control_update(epoch, ControlDomain::Torch, seq, |controls| {
            controls.set_torch_state(mode);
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
        let (epoch, seq, capture, device) =
            self.active_control_target(ControlDomain::Torch, "set torch level")?;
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
        self.commit_control_update(epoch, ControlDomain::Torch, seq, |controls| {
            controls.set_torch_level_state(applied);
        })?;
        Ok(applied)
    }

    /// Sets the active [`CameraDevice`]'s focus mode (`continuousAuto` or `locked`).
    pub async fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
        let (epoch, seq, capture, _) =
            self.active_control_target(ControlDomain::Focus, "set focus mode")?;
        capture.set_focus_mode(mode).await?;
        self.commit_control_update(epoch, ControlDomain::Focus, seq, |controls| {
            controls.set_focus_mode_state(mode);
        })
    }

    /// Sets the active [`CameraDevice`]'s exposure mode (`continuousAuto` or `locked`).
    pub async fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
        let (epoch, seq, capture, _) =
            self.active_control_target(ControlDomain::Exposure, "set exposure mode")?;
        capture.set_exposure_mode(mode).await?;
        self.commit_control_update(epoch, ControlDomain::Exposure, seq, |controls| {
            controls.set_exposure_mode_state(mode);
        })
    }

    /// Sets a normalized point-of-interest for focus with `x` and `y` in `[0.0, 1.0]`.
    ///
    /// Fails with [`crate::EINVAL`] when coordinates are outside `[0.0, 1.0]` or non-finite, and
    /// fails with [`crate::ERR_UNSUPPORTED`] when the active device reports
    /// `supports_focus_point == false`. Never starts an automatic focus reset timer.
    pub async fn focus_at(&self, x: f64, y: f64) -> Result<(), CameraError> {
        let point = validate_normalized_point(x, y)?;
        let (epoch, seq, capture, device) =
            self.active_control_target(ControlDomain::Focus, "set focus point")?;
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
        self.commit_control_update(epoch, ControlDomain::Focus, seq, |controls| {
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
        let (epoch, seq, capture, device) =
            self.active_control_target(ControlDomain::Exposure, "set exposure point")?;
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
        self.commit_control_update(epoch, ControlDomain::Exposure, seq, |controls| {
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
        let (epoch, seq, capture, device) =
            self.active_control_target(ControlDomain::ExposureBias, "set exposure bias")?;
        let Some(range) = device.exposure_bias_range else {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!(
                    "camera device `{}` does not support exposure bias",
                    device.id
                ),
            ));
        };
        let clamped = CameraControlsEvent::clamp_ordered(ev, range.min, range.max);
        let applied = capture.set_exposure_bias(clamped).await?;
        let applied = CameraControlsEvent::clamp_ordered(applied, range.min, range.max);
        self.commit_control_update(epoch, ControlDomain::ExposureBias, seq, |controls| {
            controls.exposure_bias = applied;
        })?;
        Ok(applied)
    }

    fn active_control_target(
        &self,
        _domain: ControlDomain,
        action: &str,
    ) -> Result<(u64, u64, Arc<dyn CaptureHandle>, CameraDevice), CameraError> {
        let mut data = self.inner.lock_data();
        match data.state {
            CameraSessionState::Closed => Err(closed_error()),
            CameraSessionState::Running | CameraSessionState::Paused => {
                let (Some(capture), Some(device)) = (
                    data.capture.clone(),
                    data.active.as_ref().map(|active| active.device.clone()),
                ) else {
                    return Err(CameraError::new(
                        CameraErrorKind::Io,
                        "camera session has no active capture handle",
                    ));
                };
                let epoch = data.capture_epoch;
                let seq = data.control_seqs.issue();
                Ok((epoch, seq, capture, device))
            }
            state => Err(CameraError::new(
                CameraErrorKind::Io,
                format!("cannot {action} while camera session is {state:?}"),
            )),
        }
    }

    fn commit_control_update(
        &self,
        expected_epoch: u64,
        domain: ControlDomain,
        seq: u64,
        update: impl FnOnce(&mut CameraControlsEvent),
    ) -> Result<(), CameraError> {
        let notification = {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return Err(closed_error());
            }
            if data.capture_epoch != expected_epoch {
                return Err(superseded_error());
            }
            if !data.control_seqs.try_commit(domain, seq) {
                None
            } else {
                update(&mut data.controls);
                Some((data.controls, data.snapshot_observers()))
            }
        };
        if let Some((event, observers)) = notification {
            emit_to(&observers, CameraSessionEvent::Controls(event));
        }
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
            controls_reset: Option<CameraControlsEvent>,
            preview: Option<PreviewNotification>,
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
                CameraSessionState::Running
                    if data.capture.is_some()
                        && data.pending_switch.is_none()
                        && data.pending_pause.is_none()
                        && data.hardware_paused == HardwarePauseState::Known(false) =>
                {
                    StartPlan::AlreadyRunning
                }
                CameraSessionState::Running | CameraSessionState::Paused
                    if data.capture.is_some() && data.pending_switch.is_none() =>
                {
                    StartPlan::ResumePaused
                }
                CameraSessionState::Idle
                | CameraSessionState::Starting
                | CameraSessionState::Running
                | CameraSessionState::Paused
                | CameraSessionState::Interrupted => {
                    let previous = data.state;
                    data.generation = data.generation.wrapping_add(1);
                    let my_gen = data.generation;
                    data.state = CameraSessionState::Starting;
                    let (released, controls_reset) = data.clear_active_hardware();
                    let preview = data.take_preview_notification();
                    let config = data.config.clone();
                    let observers = data.snapshot_observers();
                    StartPlan::Proceed(Box::new(StartProceed {
                        my_gen,
                        config,
                        previous,
                        released,
                        controls_reset,
                        preview,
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
            controls_reset,
            preview,
            observers,
        } = *proceed;

        let mut start_guard = PendingStartGuard::new(
            &self.inner,
            my_gen,
            previous,
            preview,
            controls_reset,
            observers,
        );
        released.release_async().await;
        start_guard.emit_starting();

        self.ensure_lifecycle_watcher();
        let result = self
            .start_for_generation(my_gen, config, CameraSessionState::Running, None)
            .await;
        start_guard.disarm();
        result
    }

    async fn restart_starting(
        &self,
        my_gen: u64,
        config: CameraSessionConfig,
        released: ReleasedHardware,
    ) -> Result<(), CameraError> {
        let mut start_guard = PendingStartGuard::for_starting(&self.inner, my_gen);
        released.release_async().await;
        self.ensure_lifecycle_watcher();
        let result = self
            .start_for_generation(my_gen, config, CameraSessionState::Running, None)
            .await;
        start_guard.disarm();
        result
    }

    /// Stops capture and releases the bound [`CameraDevice`] asynchronously, returning to `Idle`.
    pub async fn stop(&self) -> Result<(), CameraError> {
        let (transition, released, controls_reset, preview, observers) = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Idle => return Ok(()),
                previous => {
                    data.generation = data.generation.wrapping_add(1);
                    data.state = CameraSessionState::Idle;
                    let (released, controls_reset) = data.clear_active_hardware();
                    let preview = data.take_preview_notification();
                    let observers = data.snapshot_observers();
                    (
                        CameraStateEvent::new(previous, CameraSessionState::Idle),
                        released,
                        controls_reset,
                        preview,
                        observers,
                    )
                }
            }
        };

        released.release_async().await;
        emit_preview(preview);
        emit_to(&observers, CameraSessionEvent::State(transition));
        emit_controls_if_some(&observers, controls_reset);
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
        enum PausePlan {
            Done,
            AwaitPendingSwitch {
                slot: Arc<OneShot<Result<(), CameraError>>>,
                superseded: Vec<PendingSwitchWaiter>,
            },
            AwaitPendingPause {
                capture_epoch: u64,
                waiter_id: u64,
                slot: Arc<OneShot<Result<(), CameraError>>>,
                superseded: Vec<PauseWaiter>,
            },
        }

        let (target_state, verb) = if paused {
            (CameraSessionState::Paused, "pause")
        } else {
            (CameraSessionState::Running, "resume")
        };

        let plan = {
            let mut data = self.inner.lock_data();
            match data.state {
                CameraSessionState::Closed => return Err(closed_error()),
                CameraSessionState::Running | CameraSessionState::Paused => {
                    let current_gen = data.generation;
                    if let Some(pending) = data.pending_switch.as_mut()
                        && pending.generation == current_gen
                    {
                        let (slot, superseded) = pending.update_target(target_state);
                        PausePlan::AwaitPendingSwitch { slot, superseded }
                    } else if data.pending_pause.is_none()
                        && data.state == target_state
                        && data.hardware_paused == HardwarePauseState::Known(paused)
                    {
                        PausePlan::Done
                    } else if let Some(pending) = data.pending_pause.as_mut() {
                        let capture_epoch = pending.capture_epoch;
                        let reg = pending.update_target(paused);
                        PausePlan::AwaitPendingPause {
                            capture_epoch,
                            waiter_id: reg.waiter_id,
                            slot: reg.slot,
                            superseded: reg.superseded,
                        }
                    } else {
                        let Some(capture) = data.capture.clone() else {
                            return Err(CameraError::new(
                                CameraErrorKind::Io,
                                "camera session has no active capture handle",
                            ));
                        };
                        let capture_epoch = data.capture_epoch;
                        let (pending, reg) = PendingPause::new(capture_epoch, capture, paused);
                        data.pending_pause = Some(pending);
                        PausePlan::AwaitPendingPause {
                            capture_epoch,
                            waiter_id: reg.waiter_id,
                            slot: reg.slot,
                            superseded: reg.superseded,
                        }
                    }
                }
                state => {
                    return Err(CameraError::new(
                        CameraErrorKind::Io,
                        format!("cannot {verb} camera session while {state:?}"),
                    ));
                }
            }
        };

        match plan {
            PausePlan::Done => Ok(()),
            PausePlan::AwaitPendingSwitch { slot, superseded } => {
                settle_waiters(superseded, Err(superseded_error()));
                slot.wait().await
            }
            PausePlan::AwaitPendingPause {
                capture_epoch,
                waiter_id,
                slot,
                superseded,
            } => {
                settle_pause_waiters(superseded, Err(superseded_error()));
                PauseFuture {
                    inner: &self.inner,
                    capture_epoch,
                    waiter_id,
                    slot,
                }
                .await
            }
        }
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
                reason: InterruptionReason,
                released: ReleasedHardware,
            },
            UpdateActive {
                current_state: CameraSessionState,
                current_gen: u64,
                active_device_id: Option<String>,
                capture: Option<Arc<dyn CaptureHandle>>,
                has_pending_switch: bool,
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
                    let (released, _) = data.clear_active_hardware();
                    ConfigurePlan::RestartStarting {
                        my_gen,
                        config,
                        released,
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
                        data.generation = data.generation.wrapping_add(1);
                        let my_gen = data.generation;
                        let released = ReleasedHardware {
                            capture: data.take_capture(),
                            lease: data.lease.take(),
                            device_subscription: data.take_device_subscription(),
                            pending_switch: data.pending_switch.take(),
                            pending_pause: data.pending_pause.take(),
                        };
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
                state @ (CameraSessionState::Running | CameraSessionState::Paused) => {
                    ConfigurePlan::UpdateActive {
                        current_state: state,
                        current_gen: data.generation,
                        active_device_id: data.active.as_ref().map(|a| a.device.id.clone()),
                        capture: data.capture.clone(),
                        has_pending_switch: data.pending_switch.is_some(),
                        config,
                    }
                }
            }
        };

        let (current_state, current_gen, active_device_id, capture, has_pending_switch, config) =
            match plan {
                ConfigurePlan::Done => return Ok(()),
                ConfigurePlan::RestartStarting {
                    my_gen,
                    config,
                    released,
                } => {
                    return self.restart_starting(my_gen, config, released).await;
                }
                ConfigurePlan::ResumeBackground {
                    my_gen,
                    config,
                    resume_state,
                    reason,
                    released,
                } => {
                    released.release_async().await;
                    self.ensure_lifecycle_watcher();
                    return self
                        .start_for_generation(my_gen, config, resume_state, Some(reason))
                        .await;
                }
                ConfigurePlan::UpdateActive {
                    current_state,
                    current_gen,
                    active_device_id,
                    capture,
                    has_pending_switch,
                    config,
                } => (
                    current_state,
                    current_gen,
                    active_device_id,
                    capture,
                    has_pending_switch,
                    config,
                ),
            };

        let backend = active_backend();
        self.preflight_access(&backend).await?;
        let devices = backend.devices().await;
        let resolved = select_camera_format(&devices, &config)?;

        let pause_now = config.pause_in_background && is_backgrounded();
        if !has_pending_switch
            && capture.is_some()
            && active_device_id.as_deref() == Some(resolved.device.id.as_str())
        {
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
            let (controls_event, preview, observers) = {
                let mut data = self.inner.lock_data();
                if data.generation != my_gen || data.state == CameraSessionState::Closed {
                    return Err(superseded_error());
                }
                data.config = config;
                let controls_event = data.update_controls(|controls| {
                    controls.clamp_for_device(&resolved.device);
                    controls.stabilization = if resolved.device.supports_stabilization {
                        effective_stab
                    } else {
                        StabilizationMode::Off
                    };
                });
                data.active = Some(resolved);
                let preview = data.take_preview_notification();
                (controls_event, preview, data.snapshot_observers())
            };
            emit_preview(preview);
            emit_controls_if_some(&observers, controls_event);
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
        let (current_state, current_gen, active_device_id, has_live_capture, mut next_config) = {
            let data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return Err(closed_error());
            }
            (
                data.state,
                data.generation,
                data.active.as_ref().map(|a| a.device.id.clone()),
                data.capture.is_some() && data.pending_switch.is_none(),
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
                let (released, _) = data.clear_active_hardware();
                (my_gen, released)
            };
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
                if data.state == CameraSessionState::Closed {
                    return Err(closed_error());
                }
                if data.generation != current_gen {
                    return Err(superseded_error());
                }
                data.config = next_config.clone();
                if data.state == CameraSessionState::Interrupted
                    && let Some(interruption) = data.interruption.as_mut()
                {
                    if let Some(reason) = interruption.recovering_reason {
                        let resume_state = interruption.resume_state;
                        interruption.reconfigure_on_resume = false;
                        data.generation = data.generation.wrapping_add(1);
                        let my_gen = data.generation;
                        let released = ReleasedHardware {
                            capture: data.take_capture(),
                            lease: data.lease.take(),
                            device_subscription: data.take_device_subscription(),
                            pending_switch: data.pending_switch.take(),
                            pending_pause: data.pending_pause.take(),
                        };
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
                released.release_async().await;
                self.ensure_lifecycle_watcher();
                return self
                    .start_for_generation_with_backend(
                        backend,
                        my_gen,
                        next_config,
                        resume_state,
                        Some(reason),
                    )
                    .await;
            }
            return Ok(());
        }

        if has_live_capture && active_device_id.as_deref() == Some(device_id.as_str()) {
            let mut data = self.inner.lock_data();
            if data.state == CameraSessionState::Closed {
                return Err(closed_error());
            }
            if data.generation != current_gen {
                return Err(superseded_error());
            }
            data.config = next_config;
            if data.state == CameraSessionState::Interrupted
                && let Some(interruption) = data.interruption.as_mut()
            {
                interruption.reconfigure_on_resume = true;
            }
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
        let Some(mut transition) = self.inner.begin_close() else {
            return;
        };
        if let Some(flag) = transition.watcher {
            flag.notify();
        }
        transition.released.settle_pending(Err(closed_error()));
        transition.released.release_async().await;
        emit_preview(transition.preview);
        emit_to(
            &transition.observers,
            CameraSessionEvent::State(transition.state_event),
        );
        emit_controls_if_some(&transition.observers, transition.controls_reset);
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
        self.on_event_filtered(|_| true, listener)
    }

    fn on_event_filtered(
        &self,
        predicate: fn(&CameraSessionEvent) -> bool,
        listener: impl Fn(CameraSessionEvent) + 'static,
    ) -> CameraSubscription {
        if engine_id().is_some() {
            let cancelled = Arc::new(AtomicBool::new(false));
            let channel = Arc::new(EventChannel::new());
            let observer_channel = channel.clone();
            let unregister = self.register_observer(Arc::new(move |event| {
                if predicate(&event) {
                    observer_channel.push(event);
                }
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
            if !predicate(&event) || std::thread::current().id() != owner_thread {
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

    /// Subscribes a thread-local `listener` to [`CameraStateEvent`] lifecycle transitions.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_state(&self, listener: impl Fn(CameraStateEvent) + 'static) -> CameraSubscription {
        self.on_event_filtered(
            |event| matches!(event, CameraSessionEvent::State(_)),
            move |event| {
                if let CameraSessionEvent::State(state_event) = event {
                    listener(state_event);
                }
            },
        )
    }

    /// Subscribes a thread-local `listener` to [`CameraErrorEvent`] notifications.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_error(&self, listener: impl Fn(CameraErrorEvent) + 'static) -> CameraSubscription {
        self.on_event_filtered(
            |event| matches!(event, CameraSessionEvent::Error(_)),
            move |event| {
                if let CameraSessionEvent::Error(error_event) = event {
                    listener(error_event);
                }
            },
        )
    }

    /// Subscribes a thread-local `listener` to [`CameraInterruptedEvent`] notifications.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_interrupted(
        &self,
        listener: impl Fn(CameraInterruptedEvent) + 'static,
    ) -> CameraSubscription {
        self.on_event_filtered(
            |event| matches!(event, CameraSessionEvent::Interrupted(_)),
            move |event| {
                if let CameraSessionEvent::Interrupted(interrupted_event) = event {
                    listener(interrupted_event);
                }
            },
        )
    }

    /// Subscribes a thread-local `listener` to [`CameraControlsEvent`] notifications.
    ///
    /// Delivery semantics match [`CameraSession::on_event`]. For cross-thread events outside an
    /// NSH engine, use [`CameraSession::events`].
    pub fn on_controls(
        &self,
        listener: impl Fn(CameraControlsEvent) + 'static,
    ) -> CameraSubscription {
        self.on_event_filtered(
            |event| matches!(event, CameraSessionEvent::Controls(_)),
            move |event| {
                if let CameraSessionEvent::Controls(controls_event) = event {
                    listener(controls_event);
                }
            },
        )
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
        let channel = Arc::new(EventChannel::new());
        let observer_channel = channel.clone();
        let unregister = Mutex::new(Some(self.register_observer(Arc::new(move |event| {
            observer_channel.push(event);
        }))));
        EventReceiver::new(channel, move || {
            if let Some(cancel) = unregister
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                cancel();
            }
        })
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
                    pending_switch: Option<PendingSwitch>,
                    pending_pause: Option<PendingPause>,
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
                            let resume_state = data.desired_active_state(
                                data.pending_target_state(data.generation, previous),
                            );
                            data.generation = data.generation.wrapping_add(1);
                            data.state = CameraSessionState::Interrupted;
                            data.interruption = Some(ActiveInterruption::new(resume_state, true));
                            Some(BackgroundSuspension {
                                state_event: Some(CameraStateEvent::new(
                                    previous,
                                    CameraSessionState::Interrupted,
                                )),
                                emit_interrupted: true,
                                capture: data.take_capture(),
                                lease: data.lease.take(),
                                pending_switch: data.pending_switch.take(),
                                pending_pause: data.pending_pause.take(),
                                observers: data.snapshot_observers(),
                            })
                        }
                        CameraSessionState::Starting => {
                            data.generation = data.generation.wrapping_add(1);
                            data.state = CameraSessionState::Interrupted;
                            data.interruption =
                                Some(ActiveInterruption::new(CameraSessionState::Running, true));
                            Some(BackgroundSuspension {
                                state_event: Some(CameraStateEvent::new(
                                    CameraSessionState::Starting,
                                    CameraSessionState::Interrupted,
                                )),
                                emit_interrupted: true,
                                capture: data.take_capture(),
                                lease: data.lease.take(),
                                pending_switch: data.pending_switch.take(),
                                pending_pause: data.pending_pause.take(),
                                observers: data.snapshot_observers(),
                            })
                        }
                        CameraSessionState::Interrupted => {
                            let existing = data.interruption;
                            let was_background = existing.is_some_and(|i| i.from_background);
                            let resume_state =
                                existing.map_or(CameraSessionState::Running, |i| i.resume_state);
                            data.generation = data.generation.wrapping_add(1);
                            data.interruption = Some(ActiveInterruption::new(resume_state, true));
                            Some(BackgroundSuspension {
                                state_event: None,
                                emit_interrupted: !was_background,
                                capture: data.take_capture(),
                                lease: data.lease.take(),
                                pending_switch: data.pending_switch.take(),
                                pending_pause: data.pending_pause.take(),
                                observers: data.snapshot_observers(),
                            })
                        }
                        CameraSessionState::Idle | CameraSessionState::Closed => None,
                    }
                };
                if let Some(suspension) = suspension {
                    if let Some(pending) = suspension.pending_pause {
                        pending.settle_all(Err(superseded_error()));
                    }
                    if let Some(capture) = suspension.capture {
                        let _ = capture.stop().await;
                    }
                    drop(suspension.lease);
                    if let Some(pending) = suspension.pending_switch {
                        pending.settle_all(Err(superseded_error()));
                    }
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
                    let Some(active) = data.interruption.as_mut() else {
                        return;
                    };
                    if !active.from_background {
                        return;
                    }
                    let resume_state = active.resume_state;
                    active.recovering_reason = Some(InterruptionReason::Background);
                    active.reconfigure_on_resume = false;
                    data.generation = data.generation.wrapping_add(1);
                    let my_gen = data.generation;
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

    async fn start_for_generation(
        &self,
        my_gen: u64,
        config: CameraSessionConfig,
        target_state: CameraSessionState,
        ended_interruption: Option<InterruptionReason>,
    ) -> Result<(), CameraError> {
        let backend = active_backend();
        self.start_for_generation_with_backend(
            backend,
            my_gen,
            config,
            target_state,
            ended_interruption,
        )
        .await
    }

    async fn start_for_generation_with_backend(
        &self,
        backend: Arc<dyn CameraBackend>,
        my_gen: u64,
        config: CameraSessionConfig,
        target_state: CameraSessionState,
        ended_interruption: Option<InterruptionReason>,
    ) -> Result<(), CameraError> {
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
                device_sub.subscription.cancel();
                drop(lease);
                return Err(superseded_error());
            }
            data.lease = Some(lease);
            data.watched_device_id = Some(resolved.device.id.clone());
            data.backend = Some(backend.clone());
            data.replace_device_subscription(device_sub)
        };
        if let Some(old_sub) = old_sub {
            old_sub.cancel();
        }

        let OpenedCapture {
            handle: capture,
            controls: applied_controls,
            capture_token,
            paused: applied_paused,
        } = self
            .open_capture_for_generation(&backend, my_gen, &resolved, target_state, requested_stab)
            .await?;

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

        let (
            transition,
            startup_interruption,
            controls_event,
            preview,
            installed_capture,
            observers,
        ) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                capture.stop_sync();
                return Err(superseded_error());
            }
            let previous = data.state;
            let startup_interruption = data.pending_startup_interruption.take();
            let final_state = if startup_interruption.is_some() {
                CameraSessionState::Interrupted
            } else {
                target_state
            };
            data.state = final_state;
            let controls_event = data.update_controls(|controls| *controls = applied_controls);
            data.active = Some(resolved);
            data.preview_rotation = capture.preview_rotation();
            let installed = capture.clone();
            data.set_capture(capture, capture_token, applied_paused);
            data.interruption =
                startup_interruption.map(|_| ActiveInterruption::new(target_state, false));
            let preview = data.take_preview_notification();
            (
                (previous != final_state).then(|| CameraStateEvent::new(previous, final_state)),
                startup_interruption,
                controls_event,
                preview,
                installed,
                data.snapshot_observers(),
            )
        };

        installed_capture.on_previews_changed();
        emit_preview(preview);
        if let Some(transition) = transition {
            emit_to(&observers, CameraSessionEvent::State(transition));
        }
        if let Some(reason) = ended_interruption {
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(false, reason)),
            );
        }
        if let Some(reason) = startup_interruption {
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(true, reason)),
            );
        }
        emit_controls_if_some(&observers, controls_event);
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
        let (
            transition,
            emit_interrupted,
            controls_event,
            preview,
            old_sub,
            dropped_lease,
            observers,
        ) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                drop(data);
                device_sub.subscription.cancel();
                return Err(superseded_error());
            }
            let previous = data.state;
            let already_bg_interrupted = previous == CameraSessionState::Interrupted
                && data.interruption.is_some_and(|i| i.from_background);
            data.state = CameraSessionState::Interrupted;
            let controls_event = data.update_controls(|controls| {
                controls.clamp_for_device(&resolved.device);
                controls.stabilization = requested_stab;
            });
            data.watched_device_id = Some(resolved.device.id.clone());
            data.backend = Some(backend.clone());
            data.active = Some(resolved);
            let preview = data.take_preview_notification();
            let old_sub = data.replace_device_subscription(device_sub);
            let dropped_lease = data.lease.take();
            data.interruption = Some(ActiveInterruption::new(resume_state, true));
            (
                (previous != CameraSessionState::Interrupted)
                    .then(|| CameraStateEvent::new(previous, CameraSessionState::Interrupted)),
                !already_bg_interrupted,
                controls_event,
                preview,
                old_sub,
                dropped_lease,
                data.snapshot_observers(),
            )
        };
        if let Some(old_sub) = old_sub {
            old_sub.cancel();
        }
        drop(dropped_lease);
        emit_preview(preview);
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
        emit_controls_if_some(&observers, controls_event);
        Ok(())
    }

    async fn open_capture_for_generation(
        &self,
        backend: &Arc<dyn CameraBackend>,
        my_gen: u64,
        resolved: &ResolvedCaptureConfig,
        target_state: CameraSessionState,
        stabilization: StabilizationMode,
    ) -> Result<OpenedCapture, CameraError> {
        let capture_token = NEXT_CAPTURE_TOKEN.fetch_add(1, Ordering::Relaxed);
        let initially_paused = {
            let mut data = self.inner.lock_data();
            if data.generation == my_gen {
                data.pending_startup_interruption = None;
            }
            data.pending_target_state(my_gen, target_state) == CameraSessionState::Paused
        };
        let observer = self.make_backend_event_observer(BackendEventSource {
            generation: my_gen,
            capture_token,
        });
        let capture = match backend
            .start_capture(
                CaptureStartRequest {
                    device_id: resolved.device.id.clone(),
                    format: resolved.format,
                    fps: resolved.fps,
                    stabilization,
                    paused: initially_paused,
                    pixel_format: self.inner.preferred_pixel_format.clone(),
                    previews: self.inner.attached_previews.clone(),
                },
                observer,
                self.make_frame_sink(capture_token),
            )
            .await
        {
            Ok(capture) => UncommittedCapture::new(capture),
            Err(error) => {
                return self
                    .fail_start_if_current(my_gen, error)
                    .map(|()| unreachable!());
            }
        };

        if !self.is_current_generation(my_gen) {
            return Err(superseded_error());
        }

        let desired_controls = {
            let data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                return Err(superseded_error());
            }
            data.controls
        };

        let applied_controls =
            match apply_controls_to_capture(capture.handle(), &resolved.device, desired_controls)
                .await
            {
                Ok(controls) => controls,
                Err(error) => {
                    drop(capture);
                    return self
                        .fail_start_if_current(my_gen, error)
                        .map(|()| unreachable!());
                }
            };

        if !self.is_current_generation(my_gen) {
            return Err(superseded_error());
        }

        let mut applied_paused = initially_paused;
        loop {
            let desired_paused = {
                let data = self.inner.lock_data();
                if data.generation != my_gen || data.state == CameraSessionState::Closed {
                    return Err(superseded_error());
                }
                let desired_state = data.pending_target_state(my_gen, target_state);
                desired_state == CameraSessionState::Paused
            };
            if desired_paused == applied_paused {
                break;
            }
            if let Err(error) = capture.handle().set_paused(desired_paused).await {
                drop(capture);
                return self
                    .fail_start_if_current(my_gen, error)
                    .map(|()| unreachable!());
            }
            applied_paused = desired_paused;
        }

        if !self.is_current_generation(my_gen) {
            return Err(superseded_error());
        }

        Ok(OpenedCapture {
            handle: capture.into_inner(),
            controls: applied_controls,
            capture_token,
            paused: applied_paused,
        })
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
                device_sub.subscription.cancel();
                drop(new_lease);
                return Err(closed_error());
            }
            if data.generation != expected_gen {
                drop(data);
                device_sub.subscription.cancel();
                drop(new_lease);
                return Err(superseded_error());
            }
            data.generation = data.generation.wrapping_add(1);
            let my_gen = data.generation;
            let initial_target =
                data.desired_active_state(data.pending_target_state(expected_gen, data.state));
            data.watched_device_id = Some(resolved.device.id.clone());
            data.backend = Some(backend.clone());
            let old_released = ReleasedHardware {
                capture: data.take_capture(),
                lease: data.lease.replace(new_lease),
                device_subscription: data.replace_device_subscription(device_sub),
                pending_switch: data
                    .pending_switch
                    .replace(PendingSwitch::new(my_gen, initial_target)),
                pending_pause: data.pending_pause.take(),
            };
            (my_gen, old_released)
        };

        let mut switch_guard = PendingSwitchGuard::new(&self.inner, my_gen);
        old_released.release_async().await;

        let requested_stab = requested_stabilization(&resolved.device, &next_config);
        let OpenedCapture {
            handle: capture,
            controls: applied_controls,
            capture_token,
            paused: mut applied_paused,
        } = self
            .open_capture_for_generation(&backend, my_gen, &resolved, target_state, requested_stab)
            .await?;
        let capture = UncommittedCapture::new(capture);

        let (
            state_transition,
            controls_event,
            interruption_event,
            preview,
            installed_capture,
            pending_switch,
            observers,
        ) = loop {
            let desired_paused = {
                let mut data = self.inner.lock_data();
                if data.generation != my_gen || data.state == CameraSessionState::Closed {
                    return Err(superseded_error());
                }
                let desired_state = data.pending_target_state(my_gen, target_state);
                let desired_paused = desired_state == CameraSessionState::Paused;
                if desired_paused != applied_paused {
                    Some(desired_paused)
                } else {
                    let pending_switch = data.pending_switch.take();
                    data.config = next_config;
                    let controls_event =
                        data.update_controls(|controls| *controls = applied_controls);
                    data.active = Some(resolved);
                    let capture = capture.into_inner();
                    data.preview_rotation = capture.preview_rotation();
                    let installed = capture.clone();
                    data.set_capture(capture, capture_token, applied_paused);
                    let previous_state = data.state;
                    let startup_interruption = data.pending_startup_interruption.take();
                    let (state_transition, interruption_event) =
                        if let Some(reason) = startup_interruption {
                            data.state = CameraSessionState::Interrupted;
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
                            data.state = desired_state;
                            (
                                (previous_state != desired_state)
                                    .then(|| CameraStateEvent::new(previous_state, desired_state)),
                                None,
                            )
                        };
                    let preview = data.take_preview_notification();
                    break (
                        state_transition,
                        controls_event,
                        interruption_event,
                        preview,
                        installed,
                        pending_switch,
                        data.snapshot_observers(),
                    );
                }
            };
            if let Some(desired_paused) = desired_paused {
                if let Err(error) = capture.handle().set_paused(desired_paused).await {
                    drop(capture);
                    return self.fail_start_if_current(my_gen, error);
                }
                applied_paused = desired_paused;
            }
        };

        switch_guard.disarm();
        installed_capture.on_previews_changed();
        emit_preview(preview);
        if let Some(transition) = state_transition {
            emit_to(&observers, CameraSessionEvent::State(transition));
        }
        emit_controls_if_some(&observers, controls_event);
        if let Some((transition, reason)) = interruption_event {
            emit_to(&observers, CameraSessionEvent::State(transition));
            emit_to(
                &observers,
                CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(true, reason)),
            );
        }
        if let Some(pending) = pending_switch {
            pending.settle_all(Ok(()));
        }

        Ok(())
    }

    fn is_current_generation(&self, expected: u64) -> bool {
        let data = self.inner.lock_data();
        data.generation == expected && data.state != CameraSessionState::Closed
    }

    fn fail_start_if_current(&self, my_gen: u64, error: CameraError) -> Result<(), CameraError> {
        let (transition, mut released, controls_reset, preview, observers) = {
            let mut data = self.inner.lock_data();
            if data.generation != my_gen || data.state == CameraSessionState::Closed {
                return Err(superseded_error());
            }
            let previous = data.state;
            data.generation = data.generation.wrapping_add(1);
            data.state = CameraSessionState::Idle;
            let (released, controls_reset) = data.clear_active_hardware();
            let preview = data.take_preview_notification();
            let observers = data.snapshot_observers();
            (
                (previous != CameraSessionState::Idle)
                    .then(|| CameraStateEvent::new(previous, CameraSessionState::Idle)),
                released,
                controls_reset,
                preview,
                observers,
            )
        };
        released.settle_pending(Err(error.clone()));
        released.release_sync();
        emit_preview(preview);
        if let Some(state_event) = transition {
            emit_to(&observers, CameraSessionEvent::State(state_event));
        }
        emit_controls_if_some(&observers, controls_reset);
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
    ) -> ActiveDeviceSubscription {
        let subscription_id = NEXT_DEVICE_SUBSCRIPTION_ID.fetch_add(1, Ordering::Relaxed);
        let weak = Arc::downgrade(&self.inner);
        let subscription = backend.subscribe_devices(Arc::new(move |devices| {
            handle_hotplug_update(&weak, subscription_id, &watched_id, &devices);
        }));
        ActiveDeviceSubscription {
            id: subscription_id,
            subscription,
        }
    }

    fn make_frame_sink(&self, capture_token: u64) -> FrameSink {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |frame| {
            weak.upgrade()
                .is_some_and(|inner| inner.lend_frame(capture_token, frame))
        })
    }

    fn make_backend_event_observer(&self, source: BackendEventSource) -> SessionEventObserver {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |event| {
            handle_backend_event(&weak, source, event);
        })
    }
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
            observers: Vec<SessionObserver>,
        },
        Disconnected {
            previous: CameraSessionState,
            released: Box<ReleasedHardware>,
            controls_reset: Option<CameraControlsEvent>,
            preview: Option<PreviewNotification>,
            observers: Vec<SessionObserver>,
        },
    }

    let outcome = {
        let mut data = inner.lock_data();
        if !data.matches_device_subscription(subscription_id) {
            return;
        }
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
            let controls = if let Some(active) = data.active.as_mut()
                && active.device.id == watched_id
            {
                active.device = updated.clone();
                data.update_controls(|controls| controls.clamp_for_device(updated))
            } else {
                None
            };
            let preview = data.take_preview_notification();
            if controls.is_some() || preview.is_some() {
                HotplugOutcome::Updated {
                    controls,
                    preview,
                    observers: data.snapshot_observers(),
                }
            } else {
                HotplugOutcome::None
            }
        } else {
            let previous = data.state;
            data.generation = data.generation.wrapping_add(1);
            data.state = CameraSessionState::Idle;
            let (released, controls_reset) = data.clear_active_hardware();
            let preview = data.take_preview_notification();
            let observers = data.snapshot_observers();
            HotplugOutcome::Disconnected {
                previous,
                released: Box::new(released),
                controls_reset,
                preview,
                observers,
            }
        }
    };

    match outcome {
        HotplugOutcome::None => {}
        HotplugOutcome::Updated {
            controls,
            preview,
            observers,
        } => {
            emit_preview(preview);
            emit_controls_if_some(&observers, controls);
        }
        HotplugOutcome::Disconnected {
            previous,
            released,
            controls_reset,
            preview,
            observers,
        } => {
            released.release_sync();
            emit_preview(preview);
            emit_to(
                &observers,
                CameraSessionEvent::State(CameraStateEvent::new(
                    previous,
                    CameraSessionState::Idle,
                )),
            );
            emit_controls_if_some(&observers, controls_reset);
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
}

#[derive(Debug, Clone, Copy)]
struct BackendEventSource {
    generation: u64,
    capture_token: u64,
}

impl BackendEventSource {
    fn is_current(self, data: &SessionData) -> bool {
        data.generation == self.generation || data.capture_token == Some(self.capture_token)
    }
}

fn handle_backend_event(
    weak: &Weak<SessionInner>,
    source: BackendEventSource,
    event: BackendSessionEvent,
) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    match event {
        BackendSessionEvent::Interrupted { reason } => {
            let (previous, interrupted_pause, observers) = {
                let mut data = inner.lock_data();
                if !source.is_current(&data) || data.state == CameraSessionState::Closed {
                    return;
                }
                if data.capture.is_none() {
                    data.pending_startup_interruption = Some(reason);
                    return;
                }
                if !matches!(
                    data.state,
                    CameraSessionState::Running | CameraSessionState::Paused
                ) {
                    return;
                }
                let previous = data.state;
                let interrupted_pause = data.pending_pause.take();
                let resume_state = if let Some(pending) = interrupted_pause.as_ref() {
                    if pending.in_flight_target.is_some() {
                        data.hardware_paused = HardwarePauseState::Uncertain;
                    }
                    if pending.desired_paused {
                        CameraSessionState::Paused
                    } else {
                        CameraSessionState::Running
                    }
                } else {
                    previous
                };
                data.state = CameraSessionState::Interrupted;
                data.interruption = Some(ActiveInterruption::new(resume_state, false));
                (previous, interrupted_pause, data.snapshot_observers())
            };
            if let Some(pending) = interrupted_pause {
                pending.settle_all(Err(superseded_error()));
            }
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
                Reconfigure {
                    backend: Arc<dyn CameraBackend>,
                    my_gen: u64,
                    config: CameraSessionConfig,
                    resume_state: CameraSessionState,
                    released: ReleasedHardware,
                },
                DeferToBackground {
                    capture: Option<Arc<dyn CaptureHandle>>,
                    lease: Option<DeviceLease>,
                    pending_switch: Option<PendingSwitch>,
                    pending_pause: Option<PendingPause>,
                    observers: Vec<SessionObserver>,
                },
            }

            let outcome = {
                let mut data = inner.lock_data();
                if !source.is_current(&data) {
                    return;
                }
                if data.capture.is_none() {
                    data.pending_startup_interruption = None;
                    return;
                }
                if data.state != CameraSessionState::Interrupted {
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
                    data.interruption = Some(ActiveInterruption::new(active.resume_state, true));
                    ResumeOutcome::DeferToBackground {
                        capture: data.take_capture(),
                        lease: data.lease.take(),
                        pending_switch: data.pending_switch.take(),
                        pending_pause: data.pending_pause.take(),
                        observers: data.snapshot_observers(),
                    }
                } else if active.reconfigure_on_resume {
                    if let Some(interruption) = data.interruption.as_mut() {
                        interruption.reconfigure_on_resume = false;
                        interruption.recovering_reason = Some(reason);
                    }
                    data.generation = data.generation.wrapping_add(1);
                    let my_gen = data.generation;
                    let config = data.config.clone();
                    let backend = data.backend.clone().unwrap_or_else(active_backend);
                    let released = ReleasedHardware {
                        capture: data.take_capture(),
                        lease: data.lease.take(),
                        device_subscription: data.take_device_subscription(),
                        pending_switch: data.pending_switch.take(),
                        pending_pause: data.pending_pause.take(),
                    };
                    ResumeOutcome::Reconfigure {
                        backend,
                        my_gen,
                        config,
                        resume_state: active.resume_state,
                        released,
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
                ResumeOutcome::DeferToBackground {
                    capture,
                    lease,
                    pending_switch,
                    pending_pause,
                    observers,
                } => {
                    if let Some(pending) = pending_pause {
                        pending.settle_all(Err(superseded_error()));
                    }
                    if let Some(capture) = capture {
                        capture.stop_sync();
                    }
                    drop(lease);
                    if let Some(pending) = pending_switch {
                        pending.settle_all(Err(superseded_error()));
                    }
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
        BackendSessionEvent::RotationChanged(rotation) => {
            let preview = {
                let mut data = inner.lock_data();
                if !source.is_current(&data) || data.state == CameraSessionState::Closed {
                    return;
                }
                data.preview_rotation = rotation;
                data.take_preview_notification()
            };
            emit_preview(preview);
        }
        BackendSessionEvent::Error(error) => {
            let (previous, released, controls_reset, preview, observers) = {
                let mut data = inner.lock_data();
                if !source.is_current(&data) || data.state == CameraSessionState::Closed {
                    return;
                }
                let previous = data.state;
                data.generation = data.generation.wrapping_add(1);
                data.state = CameraSessionState::Idle;
                let (released, controls_reset) = data.clear_active_hardware();
                let preview = data.take_preview_notification();
                let observers = data.snapshot_observers();
                (previous, released, controls_reset, preview, observers)
            };
            released.release_sync();
            emit_preview(preview);
            if previous != CameraSessionState::Idle {
                emit_to(
                    &observers,
                    CameraSessionEvent::State(CameraStateEvent::new(
                        previous,
                        CameraSessionState::Idle,
                    )),
                );
            }
            emit_controls_if_some(&observers, controls_reset);
            emit_to(
                &observers,
                CameraSessionEvent::Error(CameraErrorEvent::from_error(&error)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, ready};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::backend::{
        BackendFuture, BackendId, BackendSessionEvent, BackendSubscription, CameraBackend,
        CaptureHandle, CaptureStartRequest, DevicesObserver, FrameSink, SessionEventObserver,
        install_global_backend, lock_global_backend_for_test,
    };
    use crate::types::{CameraDevice, CameraFacing, CameraFormat, Lens};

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
