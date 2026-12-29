use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use super::controls::{requested_stabilization, restore_to_capture};
use super::events::{EventDispatcher, SessionEvents};
use super::ownership::{
    CaptureAttempt, CaptureIdentity, DeviceWatch, ReleasedCapture, StagedCapture,
};
use super::pause::{
    HardwarePauseState, PauseFuture, PauseWaiter, PendingPause, settle_pause_waiters,
};
use super::preview::{PreviewNotification, SessionPreviews, emit_preview};
use super::{
    ActiveInterruption, CameraSession, SessionData, SessionInner, closed_error, is_backgrounded,
    superseded_error,
};
use crate::backend::{
    CameraBackend, CaptureHandle, CaptureStartRequest, active_backend, is_surface_supported,
};
use crate::channel::{OneShot, StopFlag};
use crate::error::{CameraError, CameraErrorKind};
use crate::format::{CameraSessionConfig, ResolvedCaptureConfig, select_camera_format};
use crate::types::{
    Authorization, CameraControlsEvent, CameraSessionState, CameraStateEvent, InterruptionReason,
    StabilizationMode,
};

static NEXT_SWITCH_WAITER_ID: AtomicU64 = AtomicU64::new(1);

pub(super) struct PendingSwitchWaiter {
    id: u64,
    target_state: CameraSessionState,
    slot: Arc<OneShot<Result<(), CameraError>>>,
}

pub(super) struct SwitchWaitRegistration {
    pub(super) waiter_id: u64,
    pub(super) slot: Arc<OneShot<Result<(), CameraError>>>,
    pub(super) superseded: Vec<PendingSwitchWaiter>,
}

pub(super) fn settle_switch_waiters(
    waiters: Vec<PendingSwitchWaiter>,
    result: Result<(), CameraError>,
) {
    for waiter in waiters {
        waiter.slot.resolve(result.clone());
    }
}

pub(super) struct PendingSwitch {
    pub(super) generation: u64,
    pub(super) target_state: CameraSessionState,
    waiters: Vec<PendingSwitchWaiter>,
}

impl PendingSwitch {
    pub(super) fn new(generation: u64, target_state: CameraSessionState) -> Self {
        Self {
            generation,
            target_state,
            waiters: Vec::new(),
        }
    }

    pub(super) fn handoff(mut self, next_generation: u64) -> Self {
        self.generation = next_generation;
        self
    }

    pub(super) fn settle_all(self, result: Result<(), CameraError>) {
        settle_switch_waiters(self.waiters, result);
    }

    pub(super) fn remove_waiter(&mut self, waiter_id: u64) {
        self.waiters.retain(|waiter| waiter.id != waiter_id);
    }

    pub(super) fn update_target(
        &mut self,
        target_state: CameraSessionState,
    ) -> SwitchWaitRegistration {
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
        let waiter_id = NEXT_SWITCH_WAITER_ID.fetch_add(1, Ordering::Relaxed);
        let slot = Arc::new(OneShot::new());
        self.waiters.push(PendingSwitchWaiter {
            id: waiter_id,
            target_state,
            slot: slot.clone(),
        });
        SwitchWaitRegistration {
            waiter_id,
            slot,
            superseded,
        }
    }
}

struct SwitchWaitFuture<'a> {
    inner: &'a SessionInner,
    waiter_id: u64,
    slot: Arc<OneShot<Result<(), CameraError>>>,
}

impl Future for SwitchWaitFuture<'_> {
    type Output = Result<(), CameraError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.slot.poll_wait(cx)
    }
}

impl Drop for SwitchWaitFuture<'_> {
    fn drop(&mut self) {
        let mut data = self.inner.lock_data();
        if let Some(pending) = data.pending_switch.as_mut() {
            pending.remove_waiter(self.waiter_id);
        }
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

#[derive(Clone, Copy)]
pub(super) struct SessionNotifications<'a> {
    pub(super) previews: &'a SessionPreviews,
    pub(super) events: &'a SessionEvents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LifecycleState {
    state: CameraSessionState,
    generation: u64,
}

impl LifecycleState {
    pub(super) const fn new() -> Self {
        Self {
            state: CameraSessionState::Idle,
            generation: 0,
        }
    }

    pub(super) const fn state(&self) -> CameraSessionState {
        self.state
    }

    pub(super) const fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) const fn is_closed(&self) -> bool {
        matches!(self.state, CameraSessionState::Closed)
    }

    pub(super) const fn is_current(&self, expected: u64) -> bool {
        self.generation == expected && !self.is_closed()
    }

    pub(super) fn advance_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub(super) fn transition_with_new_generation(
        &mut self,
        next: CameraSessionState,
    ) -> Option<(CameraSessionState, u64)> {
        if self.is_closed() {
            return None;
        }
        let previous = self.state;
        let generation = self.advance_generation();
        self.state = next;
        Some((previous, generation))
    }

    pub(super) fn commit_state_for_generation(
        &mut self,
        expected: u64,
        next: CameraSessionState,
    ) -> Option<CameraStateEvent> {
        if !self.is_current(expected) {
            return None;
        }
        let previous = self.state;
        self.state = next;
        (previous != next).then(|| CameraStateEvent::new(previous, next))
    }

    pub(super) fn transition_pause_state(&mut self, paused: bool) -> Option<CameraStateEvent> {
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

    pub(super) fn enter_interrupted(&mut self) -> Option<CameraSessionState> {
        if !matches!(
            self.state,
            CameraSessionState::Running | CameraSessionState::Paused
        ) {
            return None;
        }
        let previous = self.state;
        self.state = CameraSessionState::Interrupted;
        Some(previous)
    }

    pub(super) fn leave_interrupted(
        &mut self,
        target: CameraSessionState,
    ) -> Option<CameraStateEvent> {
        if self.state != CameraSessionState::Interrupted
            || !matches!(
                target,
                CameraSessionState::Running | CameraSessionState::Paused
            )
        {
            return None;
        }
        self.state = target;
        Some(CameraStateEvent::new(
            CameraSessionState::Interrupted,
            target,
        ))
    }

    pub(super) fn close(&mut self) -> Option<CameraStateEvent> {
        if self.is_closed() {
            return None;
        }
        let previous = self.state;
        self.advance_generation();
        self.state = CameraSessionState::Closed;
        Some(CameraStateEvent::new(previous, CameraSessionState::Closed))
    }

    pub(super) fn force_close(&mut self) {
        self.advance_generation();
        self.state = CameraSessionState::Closed;
    }
}

pub(super) struct ReleasedHardware {
    pub(super) capture: ReleasedCapture,
    pub(super) pending_switch: Option<PendingSwitch>,
    pub(super) pending_pause: Option<PendingPause>,
}

impl ReleasedHardware {
    pub(super) fn settle_pending(&mut self, result: Result<(), CameraError>) {
        if let Some(pending) = self.pending_switch.take() {
            pending.settle_all(result.clone());
        }
        if let Some(pending) = self.pending_pause.take() {
            pending.settle_all(result);
        }
    }

    pub(super) fn release_sync(mut self) {
        if let Some(pending) = self.pending_pause.take() {
            pending.settle_all(Err(superseded_error()));
        }
        std::mem::take(&mut self.capture).release_sync();
        self.settle_pending(Err(superseded_error()));
    }

    pub(super) async fn release_async(mut self) {
        if let Some(pending) = self.pending_pause.take() {
            pending.settle_all(Err(superseded_error()));
        }
        std::mem::take(&mut self.capture).release_async().await;
        self.settle_pending(Err(superseded_error()));
    }
}

impl Drop for ReleasedHardware {
    fn drop(&mut self) {
        if let Some(pending) = self.pending_pause.take() {
            pending.settle_all(Err(superseded_error()));
        }
        if let Some(pending) = self.pending_switch.take() {
            pending.settle_all(Err(superseded_error()));
        }
    }
}

struct IdleNotifications {
    controls_reset: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    events: EventDispatcher,
}

impl IdleNotifications {
    fn emit(self, emitted_previous: CameraSessionState) {
        emit_preview(self.preview);
        if emitted_previous != CameraSessionState::Idle {
            self.events.emit_state(CameraStateEvent::new(
                emitted_previous,
                CameraSessionState::Idle,
            ));
        }
        self.events.emit_controls(self.controls_reset);
    }

    fn emit_with_error(self, emitted_previous: CameraSessionState, error: &CameraError) {
        let events = self.events.clone();
        self.emit(emitted_previous);
        events.emit_error(error);
    }
}

pub(super) struct IdleTeardown {
    pub(super) previous: CameraSessionState,
    released: ReleasedHardware,
    notifications: IdleNotifications,
}

impl IdleTeardown {
    pub(super) fn finish_sync(self, emitted_previous: CameraSessionState) {
        self.released.release_sync();
        self.notifications.emit(emitted_previous);
    }

    async fn finish_stop(self) {
        self.released.release_async().await;
        self.notifications.emit(self.previous);
    }

    async fn finish_failure(mut self, error: CameraError) -> Result<(), CameraError> {
        self.released.settle_pending(Err(error.clone()));
        self.released.release_async().await;
        self.notifications.emit_with_error(self.previous, &error);
        Err(error)
    }

    pub(super) fn finish_runtime_error(mut self, error: &CameraError) {
        self.released.settle_pending(Err(error.clone()));
        self.released.release_sync();
        self.notifications.emit_with_error(self.previous, error);
    }
}

struct CloseNotifications {
    state_event: CameraStateEvent,
    controls_reset: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    events: EventDispatcher,
}

impl CloseNotifications {
    fn emit(self) {
        emit_preview(self.preview);
        self.events.emit_state(self.state_event);
        self.events.emit_controls(self.controls_reset);
    }
}

pub(super) struct CloseTransition {
    released: ReleasedHardware,
    watcher: Option<Arc<StopFlag>>,
    notifications: CloseNotifications,
}

impl CloseTransition {
    fn prepare_release(&mut self) {
        if let Some(flag) = self.watcher.take() {
            flag.notify();
        }
        self.released.settle_pending(Err(closed_error()));
    }

    pub(super) fn finish_sync(mut self) {
        self.prepare_release();
        self.released.release_sync();
        self.notifications.emit();
    }

    async fn finish_async(mut self) {
        self.prepare_release();
        self.released.release_async().await;
        self.notifications.emit();
    }
}

pub(super) struct StartTransition {
    generation: u64,
    config: CameraSessionConfig,
    previous: CameraSessionState,
    released: ReleasedHardware,
    controls_reset: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    events: EventDispatcher,
}

pub(super) enum StartDecision {
    AlreadyRunning,
    ResumePaused,
    Proceed(Box<StartTransition>),
}

pub(super) enum StopDecision {
    AlreadyIdle,
    Stopped(Box<IdleTeardown>),
}

pub(super) enum PauseDecision {
    AlreadyInState,
    AwaitPendingSwitch {
        waiter_id: u64,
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

pub(super) struct InterruptedRecovery {
    pub(super) my_gen: u64,
    pub(super) config: CameraSessionConfig,
    pub(super) resume_state: CameraSessionState,
    pub(super) reason: InterruptionReason,
    pub(super) released: ReleasedHardware,
}

pub(super) enum InterruptedChangeOutcome {
    Deferred,
    Recover(Box<InterruptedRecovery>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StageReplacementRejection {
    Closed,
    Superseded,
    Interrupted,
}

pub(super) struct StagedReplacement {
    generation: u64,
    initial_target: CameraSessionState,
    old_released: ReleasedHardware,
}

pub(super) struct PendingReplacement {
    opened: OpenedCapture,
    config: CameraSessionConfig,
    resolved: ResolvedCaptureConfig,
}

pub(super) enum ReplacementCommitStep {
    ReconcilePause { desired_paused: bool },
    Committed(Box<ReplacementCommit>),
}

pub(super) struct ReplacementCommit {
    commit: StartCommit,
    pending_switch: Option<PendingSwitch>,
}

impl ReplacementCommit {
    fn finish(self) {
        self.commit.finish(None);
        if let Some(pending) = self.pending_switch {
            pending.settle_all(Ok(()));
        }
    }
}

pub(super) enum ReplaceCaptureOutcome {
    Applied,
    Interrupted,
}

pub(super) struct OpenedCapture {
    pub(super) staged: StagedCapture,
    pub(super) controls: CameraControlsEvent,
    pub(super) paused: bool,
}

struct StartCommit {
    transition: Option<CameraStateEvent>,
    startup_interruption: Option<InterruptionReason>,
    controls_event: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    installed_capture: Arc<dyn CaptureHandle>,
    events: EventDispatcher,
}

impl StartCommit {
    fn finish(self, ended_interruption: Option<InterruptionReason>) {
        self.installed_capture.on_previews_changed();
        emit_preview(self.preview);
        if let Some(transition) = self.transition {
            self.events.emit_state(transition);
        }
        if let Some(reason) = ended_interruption {
            self.events.emit_interrupted(false, reason);
        }
        if let Some(reason) = self.startup_interruption {
            self.events.emit_interrupted(true, reason);
        }
        self.events.emit_controls(self.controls_event);
    }
}

struct BackgroundSuspensionTarget {
    resolved: ResolvedCaptureConfig,
    resume_state: CameraSessionState,
    requested_stab: StabilizationMode,
    next_config: Option<CameraSessionConfig>,
}

struct BackgroundSuspensionCommit {
    transition: Option<CameraStateEvent>,
    emit_interrupted: bool,
    controls_event: Option<CameraControlsEvent>,
    preview: Option<PreviewNotification>,
    previous_released: ReleasedCapture,
    pending_switch: Option<PendingSwitch>,
    events: EventDispatcher,
}

impl BackgroundSuspensionCommit {
    async fn finish(self) {
        self.previous_released.release_async().await;
        emit_preview(self.preview);
        if let Some(state_event) = self.transition {
            self.events.emit_state(state_event);
        }
        if self.emit_interrupted {
            self.events
                .emit_interrupted(true, InterruptionReason::Background);
        }
        self.events.emit_controls(self.controls_event);
        if let Some(pending) = self.pending_switch {
            pending.settle_all(Err(superseded_error()));
        }
    }
}

pub(super) struct PendingStartGuard<'a> {
    inner: &'a SessionInner,
    generation: u64,
    expected_state: CameraSessionState,
    emitted_state: CameraSessionState,
    pending_preview: Option<PreviewNotification>,
    pending_controls_reset: Option<CameraControlsEvent>,
    pending_events: EventDispatcher,
    armed: bool,
}

impl<'a> PendingStartGuard<'a> {
    fn from_transition(
        inner: &'a SessionInner,
        transition: StartTransition,
    ) -> (Self, u64, CameraSessionConfig, ReleasedHardware) {
        let guard = Self {
            inner,
            generation: transition.generation,
            expected_state: CameraSessionState::Starting,
            emitted_state: transition.previous,
            pending_preview: transition.preview,
            pending_controls_reset: transition.controls_reset,
            pending_events: transition.events,
            armed: true,
        };
        (
            guard,
            transition.generation,
            transition.config,
            transition.released,
        )
    }

    pub(super) fn for_starting(inner: &'a SessionInner, generation: u64) -> Self {
        Self {
            inner,
            generation,
            expected_state: CameraSessionState::Starting,
            emitted_state: CameraSessionState::Starting,
            pending_preview: None,
            pending_controls_reset: None,
            pending_events: EventDispatcher::empty(),
            armed: true,
        }
    }

    pub(super) fn for_interrupted_recovery(inner: &'a SessionInner, generation: u64) -> Self {
        Self {
            inner,
            generation,
            expected_state: CameraSessionState::Interrupted,
            emitted_state: CameraSessionState::Interrupted,
            pending_preview: None,
            pending_controls_reset: None,
            pending_events: EventDispatcher::empty(),
            armed: true,
        }
    }

    fn emit_starting(&mut self) {
        emit_preview(self.pending_preview.take());
        let events = std::mem::take(&mut self.pending_events);
        if self.emitted_state != CameraSessionState::Starting {
            events.emit_state(CameraStateEvent::new(
                self.emitted_state,
                CameraSessionState::Starting,
            ));
            self.emitted_state = CameraSessionState::Starting;
        }
        events.emit_controls(self.pending_controls_reset.take());
    }

    pub(super) fn disarm(&mut self) {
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
            if !data.lifecycle.is_current(self.generation)
                || data.lifecycle.state() != self.expected_state
                || data.ownership.has_active_capture()
            {
                return;
            }
            data.abort_to_idle(self.inner.notifications())
        };
        let Some(mut teardown) = teardown else {
            return;
        };
        teardown.notifications.preview = self
            .pending_preview
            .take()
            .or(teardown.notifications.preview);
        teardown.notifications.controls_reset = self
            .pending_controls_reset
            .take()
            .or(teardown.notifications.controls_reset);
        teardown.finish_sync(self.emitted_state);
    }
}

impl SessionData {
    pub(super) fn lends_frames_from(&self, capture_token: u64) -> bool {
        self.lifecycle.state() == CameraSessionState::Running
            && self.ownership.is_active_capture(capture_token)
            && self.hardware_paused != HardwarePauseState::Known(true)
            && self
                .pending_pause
                .as_ref()
                .is_none_or(|pending| !pending.blocks_frame_lending())
    }

    pub(super) fn begin_start(
        &mut self,
        notifications: SessionNotifications<'_>,
    ) -> Result<StartDecision, CameraError> {
        match self.lifecycle.state() {
            CameraSessionState::Closed => Err(closed_error()),
            CameraSessionState::Running
                if self.ownership.has_active_capture()
                    && self.pending_switch.is_none()
                    && self.pending_pause.is_none()
                    && self.hardware_paused == HardwarePauseState::Known(false) =>
            {
                Ok(StartDecision::AlreadyRunning)
            }
            CameraSessionState::Running | CameraSessionState::Paused
                if self.ownership.has_active_capture() && self.pending_switch.is_none() =>
            {
                Ok(StartDecision::ResumePaused)
            }
            CameraSessionState::Idle
            | CameraSessionState::Starting
            | CameraSessionState::Running
            | CameraSessionState::Paused
            | CameraSessionState::Interrupted => {
                let (previous, generation) = self
                    .lifecycle
                    .transition_with_new_generation(CameraSessionState::Starting)
                    .ok_or_else(closed_error)?;
                let (released, controls_reset, preview) =
                    self.clear_active_hardware(notifications.previews);
                let config = self.config.clone();
                Ok(StartDecision::Proceed(Box::new(StartTransition {
                    generation,
                    config,
                    previous,
                    released,
                    controls_reset,
                    preview,
                    events: notifications.events.snapshot(),
                })))
            }
        }
    }

    pub(super) fn begin_stop(
        &mut self,
        notifications: SessionNotifications<'_>,
    ) -> Result<StopDecision, CameraError> {
        match self.lifecycle.state() {
            CameraSessionState::Closed => Err(closed_error()),
            CameraSessionState::Idle => Ok(StopDecision::AlreadyIdle),
            _ => {
                let teardown = self.abort_to_idle(notifications).ok_or_else(closed_error)?;
                Ok(StopDecision::Stopped(Box::new(teardown)))
            }
        }
    }

    pub(super) fn begin_pause_change(
        &mut self,
        paused: bool,
    ) -> Result<PauseDecision, CameraError> {
        let (target_state, verb) = if paused {
            (CameraSessionState::Paused, "pause")
        } else {
            (CameraSessionState::Running, "resume")
        };

        match self.lifecycle.state() {
            CameraSessionState::Closed => Err(closed_error()),
            CameraSessionState::Running | CameraSessionState::Paused => {
                let current_gen = self.lifecycle.generation();
                if let Some(pending) = self.pending_switch.as_mut()
                    && pending.generation == current_gen
                {
                    let reg = pending.update_target(target_state);
                    Ok(PauseDecision::AwaitPendingSwitch {
                        waiter_id: reg.waiter_id,
                        slot: reg.slot,
                        superseded: reg.superseded,
                    })
                } else if self.pending_pause.is_none()
                    && self.lifecycle.state() == target_state
                    && self.hardware_paused == HardwarePauseState::Known(paused)
                {
                    Ok(PauseDecision::AlreadyInState)
                } else if let Some(pending) = self.pending_pause.as_mut() {
                    let capture_epoch = pending.capture_epoch;
                    let reg = pending.update_target(paused);
                    Ok(PauseDecision::AwaitPendingPause {
                        capture_epoch,
                        waiter_id: reg.waiter_id,
                        slot: reg.slot,
                        superseded: reg.superseded,
                    })
                } else {
                    let Some(capture) = self.ownership.active_capture() else {
                        return Err(CameraError::new(
                            CameraErrorKind::Io,
                            "camera session has no active capture handle",
                        ));
                    };
                    let capture_epoch = self.ownership.capture_epoch();
                    let (pending, reg) = PendingPause::new(capture_epoch, capture, paused);
                    self.pending_pause = Some(pending);
                    Ok(PauseDecision::AwaitPendingPause {
                        capture_epoch,
                        waiter_id: reg.waiter_id,
                        slot: reg.slot,
                        superseded: reg.superseded,
                    })
                }
            }
            state => Err(CameraError::new(
                CameraErrorKind::Io,
                format!("cannot {verb} camera session while {state:?}"),
            )),
        }
    }

    pub(super) fn begin_close(
        &mut self,
        notifications: SessionNotifications<'_>,
    ) -> Option<CloseTransition> {
        let state_event = self.lifecycle.close()?;
        let (released, controls_reset, preview) =
            self.clear_active_hardware(notifications.previews);
        let watcher = self.lifecycle_watcher.take().map(|(_, flag)| flag);
        Some(CloseTransition {
            released,
            watcher,
            notifications: CloseNotifications {
                state_event,
                controls_reset,
                preview,
                events: notifications.events.snapshot(),
            },
        })
    }

    pub(super) fn begin_drop_close(
        &mut self,
        previews: &SessionPreviews,
    ) -> (ReleasedHardware, Option<Arc<StopFlag>>) {
        self.lifecycle.force_close();
        let watcher = self.lifecycle_watcher.take().map(|(_, flag)| flag);
        let (released, _, _) = self.clear_active_hardware(previews);
        (released, watcher)
    }

    pub(super) fn abort_to_idle(
        &mut self,
        notifications: SessionNotifications<'_>,
    ) -> Option<IdleTeardown> {
        let (previous, _) = self
            .lifecycle
            .transition_with_new_generation(CameraSessionState::Idle)?;
        let (released, controls_reset, preview) =
            self.clear_active_hardware(notifications.previews);
        Some(IdleTeardown {
            previous,
            released,
            notifications: IdleNotifications {
                controls_reset,
                preview,
                events: notifications.events.snapshot(),
            },
        })
    }

    pub(super) fn fail_to_idle_if_current(
        &mut self,
        my_gen: u64,
        notifications: SessionNotifications<'_>,
    ) -> Option<IdleTeardown> {
        if !self.lifecycle.is_current(my_gen) {
            return None;
        }
        self.abort_to_idle(notifications)
    }

    pub(super) fn begin_restart_starting(
        &mut self,
        next_config: CameraSessionConfig,
        previews: &SessionPreviews,
    ) -> Result<(u64, ReleasedHardware, Option<PreviewNotification>), CameraError> {
        if self.lifecycle.is_closed() {
            return Err(closed_error());
        }
        self.config = next_config;
        let my_gen = self.lifecycle.advance_generation();
        let (released, _, preview) = self.clear_active_hardware(previews);
        Ok((my_gen, released, preview))
    }

    pub(super) fn accept_interrupted_change(
        &mut self,
        config: CameraSessionConfig,
    ) -> InterruptedChangeOutcome {
        let resume_bg =
            !config.pause_in_background && self.interruption.is_some_and(|i| i.from_background);
        let recovering_reason = self
            .interruption
            .and_then(|i| i.recovering_reason)
            .or_else(|| resume_bg.then_some(InterruptionReason::Background));
        self.config = config.clone();
        if let Some(reason) = recovering_reason {
            let resume_state = self
                .interruption
                .map_or(CameraSessionState::Running, |i| i.resume_state);
            if let Some(interruption) = self.interruption.as_mut() {
                interruption.recovering_reason = Some(reason);
                interruption.reconfigure_on_resume = false;
            }
            let my_gen = self.lifecycle.advance_generation();
            let capture = self.release_all_ownership();
            let released = self.release_hardware(capture);
            InterruptedChangeOutcome::Recover(Box::new(InterruptedRecovery {
                my_gen,
                config,
                resume_state,
                reason,
                released,
            }))
        } else {
            self.lifecycle.advance_generation();
            if let Some(interruption) = self.interruption.as_mut() {
                interruption.reconfigure_on_resume = true;
            }
            InterruptedChangeOutcome::Deferred
        }
    }

    pub(super) fn stage_attempt_for_generation(
        &mut self,
        my_gen: u64,
        attempt: &mut Option<CaptureAttempt>,
    ) -> Option<ReleasedCapture> {
        if !self.lifecycle.is_current(my_gen) {
            return None;
        }
        let attempt = attempt.take().expect("capture attempt still held");
        Some(self.stage_attempt(attempt))
    }

    pub(super) fn stage_capture_replacement(
        &mut self,
        expected_gen: u64,
        attempt: &mut Option<CaptureAttempt>,
    ) -> Result<StagedReplacement, StageReplacementRejection> {
        if self.lifecycle.is_closed() {
            return Err(StageReplacementRejection::Closed);
        }
        if self.lifecycle.generation() != expected_gen {
            return Err(StageReplacementRejection::Superseded);
        }
        match self.lifecycle.state() {
            CameraSessionState::Running | CameraSessionState::Paused => {}
            CameraSessionState::Interrupted => {
                return Err(StageReplacementRejection::Interrupted);
            }
            CameraSessionState::Idle
            | CameraSessionState::Starting
            | CameraSessionState::Closed => {
                return Err(StageReplacementRejection::Superseded);
            }
        }
        let attempt = attempt.take().expect("capture attempt still held");
        let my_gen = self.lifecycle.advance_generation();
        debug_assert_eq!(my_gen, attempt.identity().generation);
        let initial_target = self.pending_target_state(expected_gen, self.lifecycle.state());
        let mut stale_switch = None;
        let next_switch = match self.pending_switch.take() {
            Some(existing) if existing.generation == expected_gen => existing.handoff(my_gen),
            Some(stale) => {
                stale_switch = Some(stale);
                PendingSwitch::new(my_gen, initial_target)
            }
            None => PendingSwitch::new(my_gen, initial_target),
        };
        self.pending_switch = Some(next_switch);
        let old_released = ReleasedHardware {
            capture: self.stage_attempt(attempt),
            pending_switch: stale_switch,
            pending_pause: self.pending_pause.take(),
        };
        Ok(StagedReplacement {
            generation: my_gen,
            initial_target,
            old_released,
        })
    }

    fn commit_capture_transition(
        &mut self,
        my_gen: u64,
        opened: OpenedCapture,
        resolved: ResolvedCaptureConfig,
        target_state: CameraSessionState,
        notifications: SessionNotifications<'_>,
    ) -> Result<StartCommit, StagedCapture> {
        if !self.lifecycle.is_current(my_gen) {
            return Err(opened.staged);
        }
        let preview_rotation = opened.staged.handle().preview_rotation();
        let installed_capture = self.commit_capture(opened.staged, opened.paused)?;
        let startup_interruption = self.pending_startup_interruption.take();
        let final_state = if startup_interruption.is_some() {
            CameraSessionState::Interrupted
        } else {
            target_state
        };
        let transition = self
            .lifecycle
            .commit_state_for_generation(my_gen, final_state);
        let controls_event = self.controls.replace_snapshot(opened.controls);
        let preview =
            notifications
                .previews
                .set_active(&resolved.device, resolved.format, preview_rotation);
        self.active = Some(resolved);
        self.interruption =
            startup_interruption.map(|_| ActiveInterruption::new(target_state, false));
        Ok(StartCommit {
            transition,
            startup_interruption,
            controls_event,
            preview,
            installed_capture,
            events: notifications.events.snapshot(),
        })
    }

    pub(super) fn try_commit_replacement_capture(
        &mut self,
        my_gen: u64,
        pending: &mut Option<PendingReplacement>,
        initial_target: CameraSessionState,
        notifications: SessionNotifications<'_>,
    ) -> Result<ReplacementCommitStep, CameraError> {
        if !self.lifecycle.is_current(my_gen) {
            return Err(superseded_error());
        }
        let desired_state = self.pending_target_state(my_gen, initial_target);
        let desired_paused = desired_state == CameraSessionState::Paused;
        let current_paused = pending
            .as_ref()
            .expect("pending replacement still held")
            .opened
            .paused;
        if desired_paused != current_paused {
            return Ok(ReplacementCommitStep::ReconcilePause { desired_paused });
        }
        let PendingReplacement {
            opened,
            config,
            resolved,
        } = pending.take().expect("pending replacement still held");
        let controls = opened.controls;
        let paused = opened.paused;
        let commit = match self.commit_capture_transition(
            my_gen,
            opened,
            resolved.clone(),
            desired_state,
            notifications,
        ) {
            Ok(commit) => commit,
            Err(rejected) => {
                *pending = Some(PendingReplacement {
                    opened: OpenedCapture {
                        staged: rejected,
                        controls,
                        paused,
                    },
                    config,
                    resolved,
                });
                return Err(superseded_error());
            }
        };
        self.config = config;
        let pending_switch = self.pending_switch.take();
        Ok(ReplacementCommitStep::Committed(Box::new(
            ReplacementCommit {
                commit,
                pending_switch,
            },
        )))
    }

    fn commit_background_suspension(
        &mut self,
        my_gen: u64,
        watch: DeviceWatch,
        target: BackgroundSuspensionTarget,
        notifications: SessionNotifications<'_>,
    ) -> Result<BackgroundSuspensionCommit, DeviceWatch> {
        if !self.lifecycle.is_current(my_gen) {
            return Err(watch);
        }
        let resume_state = self.pending_target_state(my_gen, target.resume_state);
        let pending_switch = self.pending_switch.take();
        if let Some(config) = target.next_config {
            self.config = config;
        }
        let already_bg_interrupted = self.lifecycle.state() == CameraSessionState::Interrupted
            && self.interruption.is_some_and(|i| i.from_background);
        let transition = self
            .lifecycle
            .commit_state_for_generation(my_gen, CameraSessionState::Interrupted);
        let controls_event = self
            .controls
            .apply_reconfigured(&target.resolved.device, target.requested_stab);
        let preview = notifications
            .previews
            .set_device_and_format(&target.resolved.device, target.resolved.format);
        self.active = Some(target.resolved);
        let previous_released = self.watch_only(watch);
        self.interruption = Some(ActiveInterruption::new(resume_state, true));
        Ok(BackgroundSuspensionCommit {
            transition,
            emit_interrupted: !already_bg_interrupted,
            controls_event,
            preview,
            previous_released,
            pending_switch,
            events: notifications.events.snapshot(),
        })
    }
}

impl SessionInner {
    pub(super) fn notifications(&self) -> SessionNotifications<'_> {
        SessionNotifications {
            previews: &self.previews,
            events: &self.events,
        }
    }

    pub(crate) fn close_sync(&self) {
        let transition = self.lock_data().begin_close(self.notifications());
        let Some(transition) = transition else {
            return;
        };
        transition.finish_sync();
    }

    pub(super) fn drop_close(&mut self) {
        let (mut released, watcher) = self.lock_data().begin_drop_close(&self.previews);
        self.previews.clear_observers();
        self.events.clear();
        if let Some(flag) = watcher {
            flag.notify();
        }
        released.settle_pending(Err(closed_error()));
        released.release_sync();
    }
}

pub(super) async fn ensure_backend_available(
    backend: &Arc<dyn CameraBackend>,
) -> Result<(), CameraError> {
    if !is_surface_supported() || !backend.available().await {
        return Err(CameraError::unavailable(
            "live camera capture is unavailable on this platform",
        ));
    }
    Ok(())
}

pub(super) async fn preflight_access(backend: &Arc<dyn CameraBackend>) -> Result<(), CameraError> {
    ensure_backend_available(backend).await?;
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

impl CameraSession {
    /// Starts hardware capture asynchronously without ever prompting for camera authorization.
    ///
    /// Resolves immediately if already running, resumes if paused, or transitions from
    /// [`CameraSessionState::Idle`] through [`CameraSessionState::Starting`] to
    /// [`CameraSessionState::Running`].
    pub async fn start(&self) -> Result<(), CameraError> {
        let decision = self
            .inner
            .lock_data()
            .begin_start(self.inner.notifications())?;

        let transition = match decision {
            StartDecision::AlreadyRunning => return Ok(()),
            StartDecision::ResumePaused => return self.set_paused_state(false).await,
            StartDecision::Proceed(transition) => *transition,
        };

        let (mut start_guard, my_gen, config, released) =
            PendingStartGuard::from_transition(&self.inner, transition);
        released.release_async().await;
        start_guard.emit_starting();

        self.ensure_lifecycle_watcher();
        let result = self
            .start_for_generation(my_gen, config, CameraSessionState::Running, None)
            .await;
        start_guard.disarm();
        result
    }

    /// Stops capture and releases the bound [`crate::CameraDevice`] asynchronously, returning to `Idle`.
    pub async fn stop(&self) -> Result<(), CameraError> {
        let decision = self
            .inner
            .lock_data()
            .begin_stop(self.inner.notifications())?;
        match decision {
            StopDecision::AlreadyIdle => Ok(()),
            StopDecision::Stopped(teardown) => {
                teardown.finish_stop().await;
                Ok(())
            }
        }
    }

    /// Transitions a running session to [`CameraSessionState::Paused`] while keeping hardware warm.
    pub async fn pause(&self) -> Result<(), CameraError> {
        self.set_paused_state(true).await
    }

    /// Resumes capture from [`CameraSessionState::Paused`] back to [`CameraSessionState::Running`].
    pub async fn resume(&self) -> Result<(), CameraError> {
        self.set_paused_state(false).await
    }

    /// Permanently closes the session and releases capture hardware immediately.
    ///
    /// Calling `close` repeatedly is idempotent and always succeeds.
    pub async fn close(&self) {
        let transition = self
            .inner
            .lock_data()
            .begin_close(self.inner.notifications());
        let Some(transition) = transition else {
            return;
        };
        transition.finish_async().await;
    }

    async fn set_paused_state(&self, paused: bool) -> Result<(), CameraError> {
        let decision = self.inner.lock_data().begin_pause_change(paused)?;
        match decision {
            PauseDecision::AlreadyInState => Ok(()),
            PauseDecision::AwaitPendingSwitch {
                waiter_id,
                slot,
                superseded,
            } => {
                settle_switch_waiters(superseded, Err(superseded_error()));
                SwitchWaitFuture {
                    inner: &self.inner,
                    waiter_id,
                    slot,
                }
                .await
            }
            PauseDecision::AwaitPendingPause {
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

    pub(super) async fn restart_starting(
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

    pub(super) async fn recover_interrupted_start(
        &self,
        my_gen: u64,
        config: CameraSessionConfig,
        resume_state: CameraSessionState,
        reason: InterruptionReason,
        released: ReleasedHardware,
    ) -> Result<(), CameraError> {
        let backend = active_backend();
        self.recover_interrupted_start_with_backend(
            backend,
            my_gen,
            config,
            resume_state,
            reason,
            released,
        )
        .await
    }

    pub(super) async fn recover_interrupted_start_with_backend(
        &self,
        backend: Arc<dyn CameraBackend>,
        my_gen: u64,
        config: CameraSessionConfig,
        resume_state: CameraSessionState,
        reason: InterruptionReason,
        released: ReleasedHardware,
    ) -> Result<(), CameraError> {
        let mut guard = PendingStartGuard::for_interrupted_recovery(&self.inner, my_gen);
        released.release_async().await;
        self.ensure_lifecycle_watcher();
        let result = self
            .start_for_generation_with_backend(backend, my_gen, config, resume_state, Some(reason))
            .await;
        guard.disarm();
        result
    }

    pub(super) fn is_current_generation(&self, expected: u64) -> bool {
        self.inner.lock_data().lifecycle.is_current(expected)
    }

    pub(super) async fn fail_start_if_current(
        &self,
        my_gen: u64,
        error: CameraError,
    ) -> Result<(), CameraError> {
        let teardown = self
            .inner
            .lock_data()
            .fail_to_idle_if_current(my_gen, self.inner.notifications());
        let Some(teardown) = teardown else {
            return Err(superseded_error());
        };
        teardown.finish_failure(error).await
    }

    pub(super) async fn start_for_generation(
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

    pub(super) async fn start_for_generation_with_backend(
        &self,
        backend: Arc<dyn CameraBackend>,
        my_gen: u64,
        config: CameraSessionConfig,
        target_state: CameraSessionState,
        ended_interruption: Option<InterruptionReason>,
    ) -> Result<(), CameraError> {
        if let Err(error) = preflight_access(&backend).await {
            return self.fail_start_if_current(my_gen, error).await;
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
            Err(error) => return self.fail_start_if_current(my_gen, error).await,
        };

        let requested_stab = requested_stabilization(&resolved.device, &config);
        if config.pause_in_background && is_backgrounded() {
            return self
                .suspend_into_background(
                    my_gen,
                    &backend,
                    BackgroundSuspensionTarget {
                        resolved,
                        resume_state: target_state,
                        requested_stab,
                        next_config: None,
                    },
                )
                .await;
        }

        let attempt = match self.acquire_attempt(my_gen, &backend, &resolved.device.id) {
            Ok(attempt) => attempt,
            Err(error) => return self.fail_start_if_current(my_gen, error).await,
        };
        let identity = attempt.identity();
        let mut attempt = Some(attempt);
        let previous_released = self
            .inner
            .lock_data()
            .stage_attempt_for_generation(my_gen, &mut attempt);
        let Some(previous_released) = previous_released else {
            drop(attempt);
            return Err(superseded_error());
        };
        previous_released.release_async().await;
        if !self.is_current_generation(my_gen) {
            return Err(superseded_error());
        }

        let opened = self
            .open_capture_for_generation(
                &backend,
                identity,
                &resolved,
                target_state,
                requested_stab,
            )
            .await?;

        if config.pause_in_background && is_backgrounded() {
            opened.staged.release_async().await;
            return self
                .suspend_into_background(
                    my_gen,
                    &backend,
                    BackgroundSuspensionTarget {
                        resolved,
                        resume_state: target_state,
                        requested_stab,
                        next_config: None,
                    },
                )
                .await;
        }

        let commit_result = self.inner.lock_data().commit_capture_transition(
            my_gen,
            opened,
            resolved,
            target_state,
            self.inner.notifications(),
        );
        let commit = match commit_result {
            Ok(commit) => commit,
            Err(rejected) => {
                rejected.release_async().await;
                return Err(superseded_error());
            }
        };

        commit.finish(ended_interruption);
        Ok(())
    }

    pub(super) async fn replace_capture(
        &self,
        backend: Arc<dyn CameraBackend>,
        expected_gen: u64,
        next_config: CameraSessionConfig,
        resolved: ResolvedCaptureConfig,
    ) -> Result<ReplaceCaptureOutcome, CameraError> {
        let attempt =
            self.acquire_attempt(expected_gen.wrapping_add(1), &backend, &resolved.device.id)?;
        let identity = attempt.identity();
        let mut attempt = Some(attempt);

        let staged_replacement = self
            .inner
            .lock_data()
            .stage_capture_replacement(expected_gen, &mut attempt);
        let StagedReplacement {
            generation: my_gen,
            initial_target,
            old_released,
        } = match staged_replacement {
            Ok(staged) => staged,
            Err(rejection) => {
                drop(attempt);
                return match rejection {
                    StageReplacementRejection::Closed => Err(closed_error()),
                    StageReplacementRejection::Superseded => Err(superseded_error()),
                    StageReplacementRejection::Interrupted => {
                        Ok(ReplaceCaptureOutcome::Interrupted)
                    }
                };
            }
        };

        let mut switch_guard = PendingSwitchGuard::new(&self.inner, my_gen);
        old_released.release_async().await;
        if !self.is_current_generation(my_gen) {
            return Err(superseded_error());
        }

        let requested_stab = requested_stabilization(&resolved.device, &next_config);
        if next_config.pause_in_background && is_backgrounded() {
            return self
                .finish_replacement_in_background(
                    my_gen,
                    &backend,
                    BackgroundSuspensionTarget {
                        resolved,
                        resume_state: initial_target,
                        requested_stab,
                        next_config: Some(next_config),
                    },
                    &mut switch_guard,
                )
                .await;
        }

        let opened = self
            .open_capture_for_generation(
                &backend,
                identity,
                &resolved,
                initial_target,
                requested_stab,
            )
            .await?;

        if next_config.pause_in_background && is_backgrounded() {
            opened.staged.release_async().await;
            return self
                .finish_replacement_in_background(
                    my_gen,
                    &backend,
                    BackgroundSuspensionTarget {
                        resolved,
                        resume_state: initial_target,
                        requested_stab,
                        next_config: Some(next_config),
                    },
                    &mut switch_guard,
                )
                .await;
        }

        let mut pending = Some(PendingReplacement {
            opened,
            config: next_config,
            resolved,
        });

        let commit = loop {
            let step = self.inner.lock_data().try_commit_replacement_capture(
                my_gen,
                &mut pending,
                initial_target,
                self.inner.notifications(),
            );
            match step {
                Ok(ReplacementCommitStep::Committed(commit)) => break *commit,
                Ok(ReplacementCommitStep::ReconcilePause { desired_paused }) => {
                    let handle = pending
                        .as_ref()
                        .expect("pending replacement still held")
                        .opened
                        .staged
                        .handle()
                        .clone();
                    if let Err(error) = handle.set_paused(desired_paused).await {
                        if let Some(pending) = pending.take() {
                            pending.opened.staged.release_async().await;
                        }
                        return self
                            .fail_start_if_current(my_gen, error)
                            .await
                            .map(|()| ReplaceCaptureOutcome::Applied);
                    }
                    pending
                        .as_mut()
                        .expect("pending replacement still held")
                        .opened
                        .paused = desired_paused;
                }
                Err(error) => {
                    if let Some(pending) = pending.take() {
                        pending.opened.staged.release_async().await;
                    }
                    return Err(error);
                }
            }
        };

        switch_guard.disarm();
        commit.finish();
        Ok(ReplaceCaptureOutcome::Applied)
    }

    async fn finish_replacement_in_background(
        &self,
        my_gen: u64,
        backend: &Arc<dyn CameraBackend>,
        target: BackgroundSuspensionTarget,
        switch_guard: &mut PendingSwitchGuard<'_>,
    ) -> Result<ReplaceCaptureOutcome, CameraError> {
        self.ensure_lifecycle_watcher();
        let result = self.suspend_into_background(my_gen, backend, target).await;
        switch_guard.disarm();
        result.map(|()| ReplaceCaptureOutcome::Applied)
    }

    async fn suspend_into_background(
        &self,
        my_gen: u64,
        backend: &Arc<dyn CameraBackend>,
        target: BackgroundSuspensionTarget,
    ) -> Result<(), CameraError> {
        let watch = self.subscribe_active_device(backend, target.resolved.device.id.clone());
        let commit_result = self.inner.lock_data().commit_background_suspension(
            my_gen,
            watch,
            target,
            self.inner.notifications(),
        );
        let commit = match commit_result {
            Ok(commit) => commit,
            Err(rejected) => {
                rejected.cancel();
                return Err(superseded_error());
            }
        };
        commit.finish().await;
        Ok(())
    }

    pub(super) async fn open_capture_for_generation(
        &self,
        backend: &Arc<dyn CameraBackend>,
        identity: CaptureIdentity,
        resolved: &ResolvedCaptureConfig,
        target_state: CameraSessionState,
        stabilization: StabilizationMode,
    ) -> Result<OpenedCapture, CameraError> {
        let my_gen = identity.generation;
        let initially_paused = {
            let mut data = self.inner.lock_data();
            if !data.lifecycle.is_current(my_gen) {
                return Err(superseded_error());
            }
            data.pending_startup_interruption = None;
            data.pending_target_state(my_gen, target_state) == CameraSessionState::Paused
        };
        let observer = self.make_backend_event_observer(identity.capture_token);
        let capture = match backend
            .start_capture(
                CaptureStartRequest {
                    device_id: resolved.device.id.clone(),
                    format: resolved.format,
                    fps: resolved.fps,
                    stabilization,
                    paused: initially_paused,
                    pixel_format: self.inner.preferred_pixel_format.clone(),
                    previews: self.inner.previews.attached(),
                },
                observer,
                self.make_frame_sink(identity.capture_token),
            )
            .await
        {
            Ok(capture) => StagedCapture::new(identity, capture),
            Err(error) => {
                return self
                    .fail_start_if_current(my_gen, error)
                    .await
                    .map(|()| unreachable!());
            }
        };

        if !self.is_current_generation(my_gen) {
            capture.release_async().await;
            return Err(superseded_error());
        }

        let desired_controls = {
            let data = self.inner.lock_data();
            if data.lifecycle.is_current(my_gen) {
                Some(data.controls.snapshot())
            } else {
                None
            }
        };
        let Some(desired_controls) = desired_controls else {
            capture.release_async().await;
            return Err(superseded_error());
        };

        let applied_controls =
            match restore_to_capture(capture.handle(), &resolved.device, desired_controls).await {
                Ok(controls) => controls,
                Err(error) => {
                    capture.release_async().await;
                    return self
                        .fail_start_if_current(my_gen, error)
                        .await
                        .map(|()| unreachable!());
                }
            };

        if !self.is_current_generation(my_gen) {
            capture.release_async().await;
            return Err(superseded_error());
        }

        Ok(OpenedCapture {
            staged: capture,
            controls: applied_controls,
            paused: initially_paused,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::backend::{
        BackendFuture, BackendId, BackendSubscription, DevicesObserver, FrameSink,
        SessionEventObserver,
    };
    use crate::error::EIO;
    use crate::frame::Rotation;
    use crate::types::{
        CameraDevice, CameraFacing, CameraFormat, ExposureMode, FocusMode, Lens, NormalizedPoint,
        TorchMode,
    };

    struct ReentrantStopCapture {
        session: CameraSession,
        stopped_unlocked: Arc<AtomicBool>,
    }

    impl CaptureHandle for ReentrantStopCapture {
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
            self.stop_sync();
            Box::pin(ready(Ok(())))
        }

        fn stop_sync(&self) {
            let _ = self.session.state();
            self.stopped_unlocked.store(true, Ordering::Release);
        }
    }

    struct ReentrantCancelBackend {
        session: Mutex<Option<CameraSession>>,
        watch_cancelled_unlocked: Arc<AtomicBool>,
    }

    impl CameraBackend for ReentrantCancelBackend {
        fn backend_id(&self) -> BackendId {
            BackendId::new(8301)
        }

        fn available(&self) -> BackendFuture<bool> {
            Box::pin(ready(true))
        }

        fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
            Box::pin(ready(Vec::new()))
        }

        fn subscribe_devices(&self, _observer: DevicesObserver) -> BackendSubscription {
            let session = self.session.lock().unwrap().clone();
            let flag = self.watch_cancelled_unlocked.clone();
            BackendSubscription::new(move || {
                if let Some(session) = session {
                    let _ = session.state();
                }
                flag.store(true, Ordering::Release);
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
            _observer: SessionEventObserver,
            _frames: FrameSink,
        ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
            Box::pin(ready(Err(CameraError::new(CameraErrorKind::Io, "unused"))))
        }
    }

    #[test]
    fn lifecycle_state_enforces_monotonic_generations_and_terminal_closed() {
        let mut lifecycle = LifecycleState::new();
        assert_eq!(lifecycle.state(), CameraSessionState::Idle);
        assert_eq!(lifecycle.generation(), 0);
        assert!(!lifecycle.is_closed());
        assert!(lifecycle.is_current(0));

        let (prev, gen1) = lifecycle
            .transition_with_new_generation(CameraSessionState::Starting)
            .expect("idle transitions to starting");
        assert_eq!(prev, CameraSessionState::Idle);
        assert_eq!(gen1, 1);
        assert!(!lifecycle.is_current(0));
        assert!(lifecycle.is_current(1));

        assert!(
            lifecycle
                .commit_state_for_generation(0, CameraSessionState::Running)
                .is_none()
        );
        assert_eq!(lifecycle.state(), CameraSessionState::Starting);

        let running = lifecycle
            .commit_state_for_generation(gen1, CameraSessionState::Running)
            .expect("current generation commits");
        assert_eq!(
            running,
            CameraStateEvent::new(CameraSessionState::Starting, CameraSessionState::Running)
        );
        assert_eq!(lifecycle.state(), CameraSessionState::Running);

        let paused = lifecycle
            .transition_pause_state(true)
            .expect("running pauses");
        assert_eq!(
            paused,
            CameraStateEvent::new(CameraSessionState::Running, CameraSessionState::Paused)
        );
        assert!(lifecycle.transition_pause_state(true).is_none());

        let resumed = lifecycle
            .transition_pause_state(false)
            .expect("paused resumes");
        assert_eq!(
            resumed,
            CameraStateEvent::new(CameraSessionState::Paused, CameraSessionState::Running)
        );
        assert!(lifecycle.transition_pause_state(false).is_none());

        let interrupted_from = lifecycle
            .enter_interrupted()
            .expect("running can enter interrupted");
        assert_eq!(interrupted_from, CameraSessionState::Running);
        assert_eq!(lifecycle.state(), CameraSessionState::Interrupted);
        assert_eq!(lifecycle.generation(), gen1);
        assert!(lifecycle.transition_pause_state(true).is_none());

        let recovered = lifecycle
            .leave_interrupted(CameraSessionState::Paused)
            .expect("interrupted recovers to paused");
        assert_eq!(
            recovered,
            CameraStateEvent::new(CameraSessionState::Interrupted, CameraSessionState::Paused)
        );

        let closed = lifecycle.close().expect("first close transitions");
        assert_eq!(
            closed,
            CameraStateEvent::new(CameraSessionState::Paused, CameraSessionState::Closed)
        );
        assert!(lifecycle.is_closed());
        let closed_gen = lifecycle.generation();
        assert!(!lifecycle.is_current(closed_gen));
        assert!(lifecycle.close().is_none());
        assert!(
            lifecycle
                .transition_with_new_generation(CameraSessionState::Starting)
                .is_none()
        );
        assert!(
            lifecycle
                .commit_state_for_generation(closed_gen, CameraSessionState::Running)
                .is_none()
        );
        assert!(lifecycle.transition_pause_state(false).is_none());
        assert!(lifecycle.enter_interrupted().is_none());
        assert!(
            lifecycle
                .leave_interrupted(CameraSessionState::Running)
                .is_none()
        );
        assert_eq!(lifecycle.state(), CameraSessionState::Closed);
    }

    #[test]
    fn session_data_decisions_reject_stale_failure_and_preserve_idempotency() {
        let previews = SessionPreviews::new();
        let events = SessionEvents::new();
        let notifications = SessionNotifications {
            previews: &previews,
            events: &events,
        };
        let mut data = SessionData::new(CameraSessionConfig::new());

        assert!(matches!(
            data.begin_stop(notifications).unwrap(),
            StopDecision::AlreadyIdle
        ));
        assert_eq!(data.begin_pause_change(true).err().unwrap().code(), EIO);
        assert_eq!(data.begin_pause_change(false).err().unwrap().code(), EIO);

        let first_gen = match data.begin_start(notifications).unwrap() {
            StartDecision::Proceed(t) => {
                assert_eq!(t.previous, CameraSessionState::Idle);
                t.generation
            }
            _ => panic!("idle start must proceed"),
        };
        assert_eq!(data.lifecycle.state(), CameraSessionState::Starting);

        let second_gen = match data.begin_start(notifications).unwrap() {
            StartDecision::Proceed(t) => {
                assert_eq!(t.previous, CameraSessionState::Starting);
                t.generation
            }
            _ => panic!("overlapping start must supersede"),
        };
        assert_ne!(first_gen, second_gen);

        assert!(
            data.fail_to_idle_if_current(first_gen, notifications)
                .is_none()
        );
        assert_eq!(data.lifecycle.state(), CameraSessionState::Starting);

        let teardown = data
            .fail_to_idle_if_current(second_gen, notifications)
            .expect("current generation failure returns teardown");
        assert_eq!(teardown.previous, CameraSessionState::Starting);
        assert_eq!(data.lifecycle.state(), CameraSessionState::Idle);
        drop(teardown);

        let close_once = data
            .begin_close(notifications)
            .expect("first close transitions");
        assert_eq!(
            close_once.notifications.state_event,
            CameraStateEvent::new(CameraSessionState::Idle, CameraSessionState::Closed)
        );
        assert!(data.begin_close(notifications).is_none());
        assert_eq!(data.begin_start(notifications).err().unwrap().code(), EIO);
        assert_eq!(data.begin_stop(notifications).err().unwrap().code(), EIO);
        assert_eq!(data.begin_pause_change(true).err().unwrap().code(), EIO);
        drop(close_once);
    }

    #[test]
    fn rejected_commit_and_background_suspension_release_backend_outside_state_lock() {
        let session = CameraSession::new(CameraSessionConfig::new());
        let stopped_unlocked = Arc::new(AtomicBool::new(false));
        let watch_cancelled_unlocked = Arc::new(AtomicBool::new(false));
        let backend: Arc<dyn CameraBackend> = Arc::new(ReentrantCancelBackend {
            session: Mutex::new(Some(session.clone())),
            watch_cancelled_unlocked: watch_cancelled_unlocked.clone(),
        });

        let device = CameraDevice::new("cam", "Cam", CameraFacing::Back, Lens::Wide)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
        let resolved = ResolvedCaptureConfig {
            device,
            format: CameraFormat::new(1280, 720, 15.0, 30.0),
            fps: 30.0,
        };

        let stale_gen = 99;
        let capture: Arc<dyn CaptureHandle> = Arc::new(ReentrantStopCapture {
            session: session.clone(),
            stopped_unlocked: stopped_unlocked.clone(),
        });
        let opened = OpenedCapture {
            staged: StagedCapture::new(CaptureIdentity::next(stale_gen), capture),
            controls: CameraControlsEvent::default(),
            paused: false,
        };

        let commit_result = session.inner.lock_data().commit_capture_transition(
            stale_gen,
            opened,
            resolved.clone(),
            CameraSessionState::Running,
            session.inner.notifications(),
        );
        match commit_result {
            Ok(_) => panic!("stale generation commit must be rejected"),
            Err(rejected) => drop(rejected),
        }
        assert!(stopped_unlocked.load(Ordering::Acquire));

        let mut suspend = std::pin::pin!(session.suspend_into_background(
            stale_gen,
            &backend,
            BackgroundSuspensionTarget {
                resolved,
                resume_state: CameraSessionState::Running,
                requested_stab: StabilizationMode::Off,
                next_config: None,
            },
        ));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let err = match suspend.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(Err(err)) => err,
            other => panic!("expected rejected background suspension, got {other:?}"),
        };
        assert_eq!(err.code(), EIO);
        assert!(watch_cancelled_unlocked.load(Ordering::Acquire));
    }
}
