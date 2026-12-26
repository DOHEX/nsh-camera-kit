use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use super::{
    CameraSessionEvent, CameraSessionState, CameraStateEvent, SessionData, SessionInner,
    SessionObserver, emit_to, superseded_error,
};
use crate::backend::{BackendFuture, CaptureHandle};
use crate::channel::OneShot;
use crate::error::CameraError;
use crate::types::CameraErrorEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HardwarePauseState {
    Known(bool),
    Uncertain,
}

impl HardwarePauseState {
    pub(super) fn state_for(paused: bool) -> CameraSessionState {
        if paused {
            CameraSessionState::Paused
        } else {
            CameraSessionState::Running
        }
    }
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

impl Wake for PauseWaiterWakers {
    fn wake(self: Arc<Self>) {
        self.wake_all();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wake_all();
    }
}

pub(super) struct PauseWaiter {
    id: u64,
    target_paused: bool,
    slot: Arc<OneShot<Result<(), CameraError>>>,
}

pub(super) fn settle_pause_waiters(waiters: Vec<PauseWaiter>, result: Result<(), CameraError>) {
    for waiter in waiters {
        waiter.slot.resolve(result.clone());
    }
}

pub(super) struct PauseRegistration {
    pub(super) waiter_id: u64,
    pub(super) slot: Arc<OneShot<Result<(), CameraError>>>,
    pub(super) superseded: Vec<PauseWaiter>,
}

pub(super) struct PendingPause {
    pub(super) capture_epoch: u64,
    capture: Arc<dyn CaptureHandle>,
    desired_paused: bool,
    in_flight_target: Option<bool>,
    in_flight_future: Option<BackendFuture<Result<(), CameraError>>>,
    polling: bool,
    wake_on_poll_finish: bool,
    next_waiter_id: u64,
    waiters: Vec<PauseWaiter>,
    wakers: Arc<PauseWaiterWakers>,
}

impl PendingPause {
    pub(super) fn new(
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
            wake_on_poll_finish: false,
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

    pub(super) fn blocks_frame_lending(&self) -> bool {
        self.desired_paused || self.in_flight_target == Some(true)
    }

    pub(super) fn has_in_flight_call(&self) -> bool {
        self.in_flight_target.is_some()
    }

    pub(super) fn update_target(&mut self, target_paused: bool) -> PauseRegistration {
        let mut superseded = Vec::new();
        if self.desired_paused != target_paused {
            self.desired_paused = target_paused;
            if self.polling {
                self.wake_on_poll_finish = true;
            }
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

    pub(super) fn settle_all(self, result: Result<(), CameraError>) {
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

    fn reset_in_flight(&mut self) -> (bool, Arc<PauseWaiterWakers>) {
        self.polling = false;
        self.in_flight_target = None;
        let should_wake = std::mem::replace(&mut self.wake_on_poll_finish, false);
        (should_wake, self.wakers.clone())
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
            let Some(pending) = data.pending_pause_for_epoch_mut(self.capture_epoch) else {
                return;
            };
            let (_, wakers) = pending.reset_in_flight();
            wakers
        };
        wakers.wake_all();
    }
}

enum PollStep {
    Ready(Result<(), CameraError>),
    Pending,
    Drive {
        driver_waker: Waker,
        capture: Arc<dyn CaptureHandle>,
        target: bool,
        future: Option<BackendFuture<Result<(), CameraError>>>,
    },
}

enum PendingStoreOutcome {
    Parked {
        wake: Option<Arc<PauseWaiterWakers>>,
    },
    CallerSuperseded {
        result: Result<(), CameraError>,
        wake: Option<Arc<PauseWaiterWakers>>,
    },
    EpochChanged,
}

enum ReadyAction {
    Stale,
    Retry {
        wake: Arc<PauseWaiterWakers>,
    },
    Settled {
        transition: Option<CameraStateEvent>,
        error_event: Option<CameraError>,
        pending: PendingPause,
        result: Result<(), CameraError>,
        observers: Vec<SessionObserver>,
    },
}

impl SessionData {
    fn pending_pause_for_epoch_mut(&mut self, capture_epoch: u64) -> Option<&mut PendingPause> {
        self.pending_pause
            .as_mut()
            .filter(|pending| pending.capture_epoch == capture_epoch)
    }

    pub(super) fn apply_pause_state(&mut self, paused: bool) -> Option<CameraStateEvent> {
        if !matches!(
            self.state,
            CameraSessionState::Running | CameraSessionState::Paused
        ) {
            return None;
        }
        let target_state = HardwarePauseState::state_for(paused);
        if self.state == target_state {
            return None;
        }
        let previous = self.state;
        self.state = target_state;
        Some(CameraStateEvent::new(previous, target_state))
    }

    fn begin_pause_poll(
        &mut self,
        capture_epoch: u64,
        waiter_id: u64,
        slot: &Arc<OneShot<Result<(), CameraError>>>,
        cx: &mut Context<'_>,
    ) -> PollStep {
        if let Some(result) = slot.try_take() {
            return PollStep::Ready(result);
        }
        let Some(pending) = self.pending_pause_for_epoch_mut(capture_epoch) else {
            return PollStep::Ready(slot.try_take().unwrap_or_else(|| Err(superseded_error())));
        };
        pending.wakers.register(waiter_id, cx.waker());
        if let Poll::Ready(result) = slot.poll_wait(cx) {
            return PollStep::Ready(result);
        }
        if pending.polling {
            pending.wake_on_poll_finish = true;
            return PollStep::Pending;
        }
        pending.polling = true;
        pending.wake_on_poll_finish = false;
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
        PollStep::Drive {
            driver_waker,
            capture,
            target,
            future,
        }
    }

    fn store_pending_pause_future(
        &mut self,
        capture_epoch: u64,
        future: BackendFuture<Result<(), CameraError>>,
        slot: &Arc<OneShot<Result<(), CameraError>>>,
    ) -> PendingStoreOutcome {
        let Some(pending) = self.pending_pause_for_epoch_mut(capture_epoch) else {
            return PendingStoreOutcome::EpochChanged;
        };
        pending.in_flight_future = Some(future);
        pending.polling = false;
        let should_wake = std::mem::replace(&mut pending.wake_on_poll_finish, false);
        if let Some(result) = slot.try_take() {
            let wake = (!pending.waiters.is_empty()).then(|| pending.wakers.clone());
            return PendingStoreOutcome::CallerSuperseded { result, wake };
        }
        let wake = should_wake.then(|| pending.wakers.clone());
        PendingStoreOutcome::Parked { wake }
    }

    fn finish_pause_poll(
        &mut self,
        capture_epoch: u64,
        target: bool,
        result: Result<(), CameraError>,
    ) -> ReadyAction {
        let Some(desired) = self
            .pending_pause_for_epoch_mut(capture_epoch)
            .map(|pending| pending.desired_paused)
        else {
            return ReadyAction::Stale;
        };
        match result {
            Ok(()) => {
                self.hardware_paused = HardwarePauseState::Known(target);
                if desired == target {
                    let pending = self.pending_pause.take().expect("pending pause checked");
                    let transition = self.apply_pause_state(target);
                    ReadyAction::Settled {
                        transition,
                        error_event: None,
                        pending,
                        result: Ok(()),
                        observers: self.snapshot_observers(),
                    }
                } else {
                    let pending = self
                        .pending_pause_for_epoch_mut(capture_epoch)
                        .expect("pending pause checked");
                    let (_, wake) = pending.reset_in_flight();
                    ReadyAction::Retry { wake }
                }
            }
            Err(error) => {
                if desired != target {
                    if self.hardware_paused == HardwarePauseState::Known(desired) {
                        let pending = self.pending_pause.take().expect("pending pause checked");
                        let transition = self.apply_pause_state(desired);
                        ReadyAction::Settled {
                            transition,
                            error_event: None,
                            pending,
                            result: Ok(()),
                            observers: self.snapshot_observers(),
                        }
                    } else {
                        let pending = self
                            .pending_pause_for_epoch_mut(capture_epoch)
                            .expect("pending pause checked");
                        let (_, wake) = pending.reset_in_flight();
                        ReadyAction::Retry { wake }
                    }
                } else {
                    let pending = self.pending_pause.take().expect("pending pause checked");
                    let transition = match self.hardware_paused {
                        HardwarePauseState::Known(hw_paused) => self.apply_pause_state(hw_paused),
                        HardwarePauseState::Uncertain => None,
                    };
                    ReadyAction::Settled {
                        transition,
                        error_event: Some(error.clone()),
                        pending,
                        result: Err(error),
                        observers: self.snapshot_observers(),
                    }
                }
            }
        }
    }
}

pub(super) struct PauseFuture<'a> {
    pub(super) inner: &'a SessionInner,
    pub(super) capture_epoch: u64,
    pub(super) waiter_id: u64,
    pub(super) slot: Arc<OneShot<Result<(), CameraError>>>,
}

impl Future for PauseFuture<'_> {
    type Output = Result<(), CameraError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            let step = self.inner.lock_data().begin_pause_poll(
                self.capture_epoch,
                self.waiter_id,
                &self.slot,
                cx,
            );
            let (driver_waker, capture, target, existing_future) = match step {
                PollStep::Ready(result) => return Poll::Ready(result),
                PollStep::Pending => return Poll::Pending,
                PollStep::Drive {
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
                        poll_guard.armed = false;
                        data.store_pending_pause_future(self.capture_epoch, future, &self.slot)
                    };
                    match outcome {
                        PendingStoreOutcome::Parked { wake } => {
                            if let Some(wakers) = wake {
                                wakers.wake_all();
                            }
                            return Poll::Pending;
                        }
                        PendingStoreOutcome::CallerSuperseded { result, wake } => {
                            if let Some(wakers) = wake {
                                wakers.wake_all();
                            }
                            return Poll::Ready(result);
                        }
                        PendingStoreOutcome::EpochChanged => {
                            return Poll::Ready(
                                self.slot
                                    .try_take()
                                    .unwrap_or_else(|| Err(superseded_error())),
                            );
                        }
                    }
                }
                Poll::Ready(result) => {
                    drop(future);
                    let action = {
                        let mut data = self.inner.lock_data();
                        poll_guard.armed = false;
                        data.finish_pause_poll(self.capture_epoch, target, result)
                    };
                    match action {
                        ReadyAction::Stale => {
                            return Poll::Ready(
                                self.slot
                                    .try_take()
                                    .unwrap_or_else(|| Err(superseded_error())),
                            );
                        }
                        ReadyAction::Retry { wake } => {
                            if let Some(result) = self.slot.try_take() {
                                wake.wake_all();
                                return Poll::Ready(result);
                            }
                            continue;
                        }
                        ReadyAction::Settled {
                            transition,
                            error_event,
                            pending,
                            result,
                            observers,
                        } => {
                            if let Some(state_event) = transition {
                                emit_to(&observers, CameraSessionEvent::State(state_event));
                            }
                            if let Some(error) = error_event {
                                emit_to(
                                    &observers,
                                    CameraSessionEvent::Error(CameraErrorEvent::from_error(&error)),
                                );
                            }
                            pending.settle_all(result.clone());
                            return Poll::Ready(self.slot.try_take().unwrap_or(result));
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
        if let Some(pending) = data.pending_pause_for_epoch_mut(self.capture_epoch) {
            pending.wakers.remove(self.waiter_id);
            pending.waiters.retain(|waiter| waiter.id != self.waiter_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Wake;

    use super::*;
    use crate::backend::{
        BackendFuture, BackendId, BackendSubscription, CameraBackend, CaptureStartRequest,
        DevicesObserver, FrameSink, SessionEventObserver, install_global_backend,
        lock_global_backend_for_test,
    };
    use crate::format::CameraSessionConfig;
    use crate::frame::Rotation;
    use crate::session::CameraSession;
    use crate::types::{
        Authorization, CameraDevice, CameraFacing, CameraFormat, ExposureMode, FocusMode, Lens,
        NormalizedPoint, StabilizationMode, TorchMode,
    };

    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct BackendGuard(Option<Arc<dyn CameraBackend>>);

    impl Drop for BackendGuard {
        fn drop(&mut self) {
            install_global_backend(self.0.take());
        }
    }

    struct ReentrantPauseCapture {
        session: Mutex<Option<CameraSession>>,
        paused: Arc<AtomicBool>,
        resume_woken: Arc<FlagWaker>,
        resume_future_slot: Mutex<Option<BackendFuture<Result<(), CameraError>>>>,
        triggered: AtomicBool,
    }

    impl CaptureHandle for ReentrantPauseCapture {
        fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
            let state = self.paused.clone();
            if !paused {
                state.store(false, Ordering::Release);
                return Box::pin(ready(Ok(())));
            }
            if !self.triggered.swap(true, Ordering::AcqRel) {
                let session = self.session.lock().unwrap().clone();
                let waker = self.resume_woken.clone();
                let mut fut = Box::pin(async move {
                    if let Some(session) = session {
                        session.resume().await
                    } else {
                        Ok(())
                    }
                });
                let waker = Waker::from(waker);
                let mut cx = Context::from_waker(&waker);
                assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
                *self.resume_future_slot.lock().unwrap() = Some(fut);
            }
            state.store(true, Ordering::Release);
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

    struct ReentrantPauseBackend {
        device: CameraDevice,
        capture: Arc<ReentrantPauseCapture>,
    }

    impl CameraBackend for ReentrantPauseBackend {
        fn backend_id(&self) -> BackendId {
            BackendId::new(8201)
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
            _observer: SessionEventObserver,
            _frames: FrameSink,
        ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
            let handle: Arc<dyn CaptureHandle> = self.capture.clone();
            Box::pin(ready(Ok(handle)))
        }
    }

    #[test]
    fn superseded_pause_poller_wakes_surviving_resume_waiter_to_reconcile() {
        let _serial = lock_global_backend_for_test();
        let paused = Arc::new(AtomicBool::new(false));
        let resume_woken = Arc::new(FlagWaker(AtomicBool::new(false)));
        let capture = Arc::new(ReentrantPauseCapture {
            session: Mutex::new(None),
            paused: paused.clone(),
            resume_woken: resume_woken.clone(),
            resume_future_slot: Mutex::new(None),
            triggered: AtomicBool::new(false),
        });
        let device = CameraDevice::new("reentrant", "Reentrant", CameraFacing::Back, Lens::Wide)
            .with_default(true)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
        let backend = Arc::new(ReentrantPauseBackend {
            device,
            capture: capture.clone(),
        });
        let _guard = BackendGuard(install_global_backend(Some(backend)));

        let session =
            CameraSession::new(CameraSessionConfig::new().with_pause_in_background(false));
        *capture.session.lock().unwrap() = Some(session.clone());

        let mut cx = Context::from_waker(Waker::noop());
        let mut start_fut = Box::pin(session.start());
        assert!(matches!(
            start_fut.as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));

        let mut pause_fut = Box::pin(session.pause());
        let pause_result = pause_fut.as_mut().poll(&mut cx);
        assert!(matches!(pause_result, Poll::Ready(Err(_))));
        assert!(
            resume_woken.0.load(Ordering::Acquire),
            "surviving resume waiter must be woken when superseded pause finishes polling"
        );

        let mut resume_fut = capture
            .resume_future_slot
            .lock()
            .unwrap()
            .take()
            .expect("resume future registered reentrantly");
        let resume_waker = Waker::from(resume_woken);
        let mut resume_cx = Context::from_waker(&resume_waker);
        assert!(matches!(
            resume_fut.as_mut().poll(&mut resume_cx),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(session.state(), CameraSessionState::Running);
        assert!(!paused.load(Ordering::Acquire));

        let mut close_fut = Box::pin(session.close());
        assert!(matches!(close_fut.as_mut().poll(&mut cx), Poll::Ready(())));
    }
}
