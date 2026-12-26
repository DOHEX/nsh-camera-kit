use std::sync::Arc;

use super::superseded_error;
use crate::backend::CaptureHandle;
use crate::error::{CameraError, CameraErrorKind};
use crate::format::CameraSessionConfig;
use crate::types::{
    CameraControlsEvent, CameraDevice, ExposureBiasRange, ExposureMode, FocusMode, NormalizedPoint,
    StabilizationMode, TorchMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlDomain {
    Zoom,
    Torch,
    ExposureBias,
    Focus,
    Exposure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ControlTicket {
    capture_epoch: u64,
    domain: ControlDomain,
    seq: u64,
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

fn clamp_ordered(value: f64, a: f64, b: f64) -> f64 {
    let low = a.min(b);
    let high = a.max(b);
    if low.is_finite() && high.is_finite() {
        value.clamp(low, high)
    } else {
        value
    }
}

fn clamp_zoom(device: &CameraDevice, value: f64) -> f64 {
    clamp_ordered(value, device.min_zoom, device.max_zoom)
}

fn clamp_zoom_reply(device: &CameraDevice, applied: f64, fallback: f64) -> f64 {
    let finite = if applied.is_finite() {
        applied
    } else {
        fallback
    };
    clamp_zoom(device, finite)
}

fn clamp_torch_level(level: f64) -> f64 {
    level.clamp(0.0, 1.0)
}

fn clamp_torch_level_reply(applied: f64, fallback: f64) -> f64 {
    let finite = if applied.is_finite() {
        applied
    } else {
        fallback
    };
    clamp_torch_level(finite)
}

fn clamp_exposure_bias(range: ExposureBiasRange, ev: f64) -> f64 {
    clamp_ordered(ev, range.min, range.max)
}

fn clamp_exposure_bias_reply(range: ExposureBiasRange, applied: f64, fallback: f64) -> f64 {
    let finite = if applied.is_finite() {
        applied
    } else {
        fallback
    };
    clamp_exposure_bias(range, finite)
}

fn validate_finite(value: f64, message: &str) -> Result<f64, CameraError> {
    if !value.is_finite() {
        return Err(CameraError::new(CameraErrorKind::InvalidArgument, message));
    }
    Ok(value)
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

pub(super) fn requested_stabilization(
    device: &CameraDevice,
    config: &CameraSessionConfig,
) -> StabilizationMode {
    if device.supports_stabilization {
        config.stabilization.unwrap_or(StabilizationMode::Off)
    } else {
        StabilizationMode::Off
    }
}

pub(super) fn effective_stabilization(
    device: &CameraDevice,
    effective: StabilizationMode,
) -> StabilizationMode {
    if device.supports_stabilization {
        effective
    } else {
        StabilizationMode::Off
    }
}

fn clamp_controls_for_device(controls: &mut CameraControlsEvent, device: &CameraDevice) {
    controls.zoom = clamp_zoom(device, controls.zoom);
    if !device.has_torch {
        controls.set_torch_state(TorchMode::Off);
    } else if !device.supports_torch_level {
        controls.set_torch_state(controls.torch);
    }
    if !device.supports_focus_point {
        controls.focus_point = None;
    }
    if !device.supports_exposure_point {
        controls.exposure_point = None;
    }
    controls.exposure_bias = match device.exposure_bias_range {
        Some(range) if range.min.is_finite() && range.max.is_finite() => {
            clamp_exposure_bias(range, controls.exposure_bias)
        }
        _ => 0.0,
    };
    if !device.supports_stabilization {
        controls.stabilization = StabilizationMode::Off;
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ControlCommand {
    Zoom(f64),
    Torch(TorchMode),
    TorchLevel(f64),
    FocusMode(FocusMode),
    ExposureMode(ExposureMode),
    FocusPoint { x: f64, y: f64 },
    ExposurePoint { x: f64, y: f64 },
    ExposureBias(f64),
}

impl ControlCommand {
    pub(super) const fn domain(self) -> ControlDomain {
        match self {
            Self::Zoom(_) => ControlDomain::Zoom,
            Self::Torch(_) | Self::TorchLevel(_) => ControlDomain::Torch,
            Self::ExposureBias(_) => ControlDomain::ExposureBias,
            Self::FocusMode(_) | Self::FocusPoint { .. } => ControlDomain::Focus,
            Self::ExposureMode(_) | Self::ExposurePoint { .. } => ControlDomain::Exposure,
        }
    }

    pub(super) const fn action(self) -> &'static str {
        match self {
            Self::Zoom(_) => "set zoom",
            Self::Torch(_) => "set torch",
            Self::TorchLevel(_) => "set torch level",
            Self::FocusMode(_) => "set focus mode",
            Self::ExposureMode(_) => "set exposure mode",
            Self::FocusPoint { .. } => "set focus point",
            Self::ExposurePoint { .. } => "set exposure point",
            Self::ExposureBias(_) => "set exposure bias",
        }
    }

    pub(super) fn validate_input(self) -> Result<ValidatedCommand, CameraError> {
        match self {
            Self::Zoom(zoom) => Ok(ValidatedCommand::Zoom(validate_finite(
                zoom,
                "zoom factor must be a finite number",
            )?)),
            Self::Torch(mode) => Ok(ValidatedCommand::Torch(mode)),
            Self::TorchLevel(level) => Ok(ValidatedCommand::TorchLevel(validate_finite(
                level,
                "torch level must be a finite number",
            )?)),
            Self::FocusMode(mode) => Ok(ValidatedCommand::FocusMode(mode)),
            Self::ExposureMode(mode) => Ok(ValidatedCommand::ExposureMode(mode)),
            Self::FocusPoint { x, y } => Ok(ValidatedCommand::FocusPoint(
                validate_normalized_point(x, y)?,
            )),
            Self::ExposurePoint { x, y } => Ok(ValidatedCommand::ExposurePoint(
                validate_normalized_point(x, y)?,
            )),
            Self::ExposureBias(ev) => Ok(ValidatedCommand::ExposureBias(validate_finite(
                ev,
                "exposure bias must be a finite number",
            )?)),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ValidatedCommand {
    Zoom(f64),
    Torch(TorchMode),
    TorchLevel(f64),
    FocusMode(FocusMode),
    ExposureMode(ExposureMode),
    FocusPoint(NormalizedPoint),
    ExposurePoint(NormalizedPoint),
    ExposureBias(f64),
}

impl ValidatedCommand {
    pub(super) fn prepare(self, device: &CameraDevice) -> Result<PreparedCommand, CameraError> {
        match self {
            Self::Zoom(zoom) => Ok(PreparedCommand::Zoom(clamp_zoom(device, zoom))),
            Self::Torch(mode) => {
                if !device.has_torch {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        format!("camera device `{}` does not have a torch", device.id),
                    ));
                }
                Ok(PreparedCommand::Torch(mode))
            }
            Self::TorchLevel(level) => {
                if !device.has_torch || !device.supports_torch_level {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        format!(
                            "camera device `{}` does not support variable torch level",
                            device.id
                        ),
                    ));
                }
                Ok(PreparedCommand::TorchLevel(clamp_torch_level(level)))
            }
            Self::FocusMode(mode) => Ok(PreparedCommand::FocusMode(mode)),
            Self::ExposureMode(mode) => Ok(PreparedCommand::ExposureMode(mode)),
            Self::FocusPoint(point) => {
                if !device.supports_focus_point {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        format!(
                            "camera device `{}` does not support point-of-interest focus",
                            device.id
                        ),
                    ));
                }
                Ok(PreparedCommand::FocusPoint(point))
            }
            Self::ExposurePoint(point) => {
                if !device.supports_exposure_point {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        format!(
                            "camera device `{}` does not support point-of-interest exposure",
                            device.id
                        ),
                    ));
                }
                Ok(PreparedCommand::ExposurePoint(point))
            }
            Self::ExposureBias(ev) => {
                let Some(range) = device.exposure_bias_range else {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        format!(
                            "camera device `{}` does not support exposure bias",
                            device.id
                        ),
                    ));
                };
                Ok(PreparedCommand::ExposureBias {
                    clamped: clamp_exposure_bias(range, ev),
                    range,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum PreparedCommand {
    Zoom(f64),
    Torch(TorchMode),
    TorchLevel(f64),
    FocusMode(FocusMode),
    ExposureMode(ExposureMode),
    FocusPoint(NormalizedPoint),
    ExposurePoint(NormalizedPoint),
    ExposureBias {
        clamped: f64,
        range: ExposureBiasRange,
    },
}

impl PreparedCommand {
    pub(super) async fn execute(
        self,
        capture: &Arc<dyn CaptureHandle>,
        device: &CameraDevice,
    ) -> Result<AppliedControl, CameraError> {
        match self {
            Self::Zoom(clamped) => {
                let applied = capture.set_zoom(clamped).await?;
                Ok(AppliedControl::Zoom(clamp_zoom_reply(
                    device, applied, clamped,
                )))
            }
            Self::Torch(mode) => {
                capture.set_torch(mode).await?;
                Ok(AppliedControl::Torch(mode))
            }
            Self::TorchLevel(clamped) => {
                let applied = capture.set_torch_level(clamped).await?;
                Ok(AppliedControl::TorchLevel(clamp_torch_level_reply(
                    applied, clamped,
                )))
            }
            Self::FocusMode(mode) => {
                capture.set_focus_mode(mode).await?;
                Ok(AppliedControl::FocusMode(mode))
            }
            Self::ExposureMode(mode) => {
                capture.set_exposure_mode(mode).await?;
                Ok(AppliedControl::ExposureMode(mode))
            }
            Self::FocusPoint(point) => {
                capture.focus_at(point).await?;
                Ok(AppliedControl::FocusPoint(point))
            }
            Self::ExposurePoint(point) => {
                capture.expose_at(point).await?;
                Ok(AppliedControl::ExposurePoint(point))
            }
            Self::ExposureBias { clamped, range } => {
                let applied = capture.set_exposure_bias(clamped).await?;
                Ok(AppliedControl::ExposureBias(clamp_exposure_bias_reply(
                    range, applied, clamped,
                )))
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum AppliedControl {
    Zoom(f64),
    Torch(TorchMode),
    TorchLevel(f64),
    FocusMode(FocusMode),
    ExposureMode(ExposureMode),
    FocusPoint(NormalizedPoint),
    ExposurePoint(NormalizedPoint),
    ExposureBias(f64),
}

impl AppliedControl {
    fn apply_to(self, controls: &mut CameraControlsEvent) {
        match self {
            Self::Zoom(zoom) => controls.zoom = zoom,
            Self::Torch(mode) => controls.set_torch_state(mode),
            Self::TorchLevel(level) => controls.set_torch_level_state(level),
            Self::FocusMode(mode) => controls.set_focus_mode_state(mode),
            Self::ExposureMode(mode) => controls.set_exposure_mode_state(mode),
            Self::FocusPoint(point) => controls.focus_point = Some(point),
            Self::ExposurePoint(point) => controls.exposure_point = Some(point),
            Self::ExposureBias(ev) => controls.exposure_bias = ev,
        }
    }

    const fn raw_scalar(self) -> Option<f64> {
        match self {
            Self::Zoom(v) | Self::TorchLevel(v) | Self::ExposureBias(v) => Some(v),
            Self::Torch(_)
            | Self::FocusMode(_)
            | Self::ExposureMode(_)
            | Self::FocusPoint(_)
            | Self::ExposurePoint(_) => None,
        }
    }

    const fn effective_scalar(self, snapshot: &CameraControlsEvent) -> Option<f64> {
        match self {
            Self::Zoom(_) => Some(snapshot.zoom),
            Self::TorchLevel(_) => Some(snapshot.torch_level),
            Self::ExposureBias(_) => Some(snapshot.exposure_bias),
            Self::Torch(_)
            | Self::FocusMode(_)
            | Self::ExposureMode(_)
            | Self::FocusPoint(_)
            | Self::ExposurePoint(_) => None,
        }
    }
}

pub(super) async fn restore_to_capture(
    capture: &Arc<dyn CaptureHandle>,
    device: &CameraDevice,
    desired: CameraControlsEvent,
) -> Result<CameraControlsEvent, CameraError> {
    let mut controls = desired;
    clamp_controls_for_device(&mut controls, device);
    controls.stabilization = effective_stabilization(device, capture.effective_stabilization());

    let mut commands = Vec::with_capacity(7);
    commands.push(ControlCommand::Zoom(controls.zoom));
    if device.has_torch && controls.torch == TorchMode::On {
        if device.supports_torch_level && (controls.torch_level - 1.0).abs() > f64::EPSILON {
            commands.push(ControlCommand::TorchLevel(controls.torch_level));
        } else {
            commands.push(ControlCommand::Torch(TorchMode::On));
        }
    }
    if device.exposure_bias_range.is_some() && controls.exposure_bias != 0.0 {
        commands.push(ControlCommand::ExposureBias(controls.exposure_bias));
    }
    if device.supports_focus_point
        && let Some(point) = controls.focus_point
    {
        commands.push(ControlCommand::FocusPoint {
            x: point.x,
            y: point.y,
        });
    }
    if controls.focus_mode == FocusMode::Locked {
        commands.push(ControlCommand::FocusMode(FocusMode::Locked));
    }
    if device.supports_exposure_point
        && let Some(point) = controls.exposure_point
    {
        commands.push(ControlCommand::ExposurePoint {
            x: point.x,
            y: point.y,
        });
    }
    if controls.exposure_mode == ExposureMode::Locked {
        commands.push(ControlCommand::ExposureMode(ExposureMode::Locked));
    }

    for command in commands {
        let prepared = command.validate_input()?.prepare(device)?;
        let applied = prepared.execute(capture, device).await?;
        applied.apply_to(&mut controls);
    }

    clamp_controls_for_device(&mut controls, device);
    Ok(controls)
}

pub(super) struct CommitOutcome {
    pub(super) event: Option<CameraControlsEvent>,
    pub(super) applied_value: Option<f64>,
}

pub(super) struct ControlState {
    snapshot: CameraControlsEvent,
    seqs: ControlSeqs,
}

impl ControlState {
    pub(super) fn new() -> Self {
        Self {
            snapshot: CameraControlsEvent::default(),
            seqs: ControlSeqs::default(),
        }
    }

    pub(super) fn snapshot(&self) -> CameraControlsEvent {
        self.snapshot
    }

    pub(super) fn reset_ordering(&mut self) {
        self.seqs = ControlSeqs::default();
    }

    pub(super) fn issue(&mut self, capture_epoch: u64, domain: ControlDomain) -> ControlTicket {
        ControlTicket {
            capture_epoch,
            domain,
            seq: self.seqs.issue(),
        }
    }

    pub(super) fn commit_reply(
        &mut self,
        current_epoch: u64,
        ticket: ControlTicket,
        applied: AppliedControl,
        active_device: Option<&CameraDevice>,
    ) -> Result<CommitOutcome, CameraError> {
        if current_epoch != ticket.capture_epoch {
            return Err(superseded_error());
        }
        if !self.seqs.try_commit(ticket.domain, ticket.seq) {
            return Ok(CommitOutcome {
                event: None,
                applied_value: applied.raw_scalar(),
            });
        }
        let previous = self.snapshot;
        applied.apply_to(&mut self.snapshot);
        let event = if let Some(device) = active_device {
            let before_clamp = self.snapshot;
            clamp_controls_for_device(&mut self.snapshot, device);
            let adjusted_by_caps = self.snapshot != before_clamp;
            if adjusted_by_caps && self.snapshot == previous {
                None
            } else {
                Some(self.snapshot)
            }
        } else {
            Some(self.snapshot)
        };
        Ok(CommitOutcome {
            event,
            applied_value: applied.effective_scalar(&self.snapshot),
        })
    }

    pub(super) fn replace_snapshot(
        &mut self,
        next: CameraControlsEvent,
    ) -> Option<CameraControlsEvent> {
        let previous = self.snapshot;
        self.snapshot = next;
        (self.snapshot != previous).then_some(self.snapshot)
    }

    pub(super) fn apply_reconfigured(
        &mut self,
        device: &CameraDevice,
        effective_stab: StabilizationMode,
    ) -> Option<CameraControlsEvent> {
        let previous = self.snapshot;
        clamp_controls_for_device(&mut self.snapshot, device);
        self.snapshot.stabilization = effective_stabilization(device, effective_stab);
        (self.snapshot != previous).then_some(self.snapshot)
    }

    pub(super) fn clamp_for_device(
        &mut self,
        device: &CameraDevice,
    ) -> Option<CameraControlsEvent> {
        let previous = self.snapshot;
        clamp_controls_for_device(&mut self.snapshot, device);
        (self.snapshot != previous).then_some(self.snapshot)
    }

    pub(super) fn reset(&mut self) -> Option<CameraControlsEvent> {
        let previous = self.snapshot;
        self.snapshot = CameraControlsEvent::default();
        self.seqs = ControlSeqs::default();
        (self.snapshot != previous).then_some(self.snapshot)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::{Future, ready};
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::backend::{
        BackendFuture, BackendId, BackendSubscription, CameraBackend, CaptureStartRequest,
        DevicesObserver, FrameSink, SessionEventObserver, install_global_backend,
        lock_global_backend_for_test,
    };
    use crate::error::EINVAL;
    use crate::frame::Rotation;
    use crate::session::CameraSession;
    use crate::types::{CameraFacing, CameraFormat, Lens};

    struct BackendGuard(Option<Arc<dyn CameraBackend>>);

    impl Drop for BackendGuard {
        fn drop(&mut self) {
            install_global_backend(self.0.take());
        }
    }

    struct GateInner<T> {
        result: Option<Result<T, CameraError>>,
        waker: Option<Waker>,
    }

    struct ReplyGate<T> {
        inner: Arc<Mutex<GateInner<T>>>,
    }

    impl<T> Clone for ReplyGate<T> {
        fn clone(&self) -> Self {
            Self {
                inner: self.inner.clone(),
            }
        }
    }

    impl<T> ReplyGate<T> {
        fn new() -> Self {
            Self {
                inner: Arc::new(Mutex::new(GateInner {
                    result: None,
                    waker: None,
                })),
            }
        }

        fn resolve(&self, result: Result<T, CameraError>) {
            let waker = {
                let mut guard = self.inner.lock().unwrap();
                guard.result = Some(result);
                guard.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }

        fn future(&self) -> GateFuture<T> {
            GateFuture {
                inner: self.inner.clone(),
            }
        }
    }

    struct GateFuture<T> {
        inner: Arc<Mutex<GateInner<T>>>,
    }

    impl<T> Future for GateFuture<T> {
        type Output = Result<T, CameraError>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut guard = self.inner.lock().unwrap();
            if let Some(result) = guard.result.take() {
                Poll::Ready(result)
            } else {
                guard.waker = Some(cx.waker().clone());
                Poll::Pending
            }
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
            Poll::Pending => panic!("expected future to resolve immediately"),
        }
    }

    #[derive(Default)]
    struct CaptureScript {
        zoom_gates: VecDeque<ReplyGate<f64>>,
        torch_gates: VecDeque<ReplyGate<()>>,
        torch_level_gates: VecDeque<ReplyGate<f64>>,
        ev_gates: VecDeque<ReplyGate<f64>>,
        focus_mode_gates: VecDeque<ReplyGate<()>>,
        exposure_mode_gates: VecDeque<ReplyGate<()>>,
        focus_at_gates: VecDeque<ReplyGate<()>>,
        expose_at_gates: VecDeque<ReplyGate<()>>,
        zoom_reply_override: Option<f64>,
        torch_level_reply_override: Option<f64>,
        ev_reply_override: Option<f64>,
        effective_stab_override: Option<StabilizationMode>,
        recorded_calls: Vec<String>,
    }

    struct ScriptedCapture {
        requested_stab: StabilizationMode,
        script: Mutex<CaptureScript>,
    }

    impl ScriptedCapture {
        fn new(requested_stab: StabilizationMode, script: CaptureScript) -> Self {
            Self {
                requested_stab,
                script: Mutex::new(script),
            }
        }

        fn enqueue_zoom(&self) -> ReplyGate<f64> {
            let gate = ReplyGate::new();
            self.script
                .lock()
                .unwrap()
                .zoom_gates
                .push_back(gate.clone());
            gate
        }

        fn enqueue_torch(&self) -> ReplyGate<()> {
            let gate = ReplyGate::new();
            self.script
                .lock()
                .unwrap()
                .torch_gates
                .push_back(gate.clone());
            gate
        }

        fn enqueue_torch_level(&self) -> ReplyGate<f64> {
            let gate = ReplyGate::new();
            self.script
                .lock()
                .unwrap()
                .torch_level_gates
                .push_back(gate.clone());
            gate
        }

        fn enqueue_ev(&self) -> ReplyGate<f64> {
            let gate = ReplyGate::new();
            self.script.lock().unwrap().ev_gates.push_back(gate.clone());
            gate
        }

        fn enqueue_focus_mode(&self) -> ReplyGate<()> {
            let gate = ReplyGate::new();
            self.script
                .lock()
                .unwrap()
                .focus_mode_gates
                .push_back(gate.clone());
            gate
        }

        fn enqueue_exposure_mode(&self) -> ReplyGate<()> {
            let gate = ReplyGate::new();
            self.script
                .lock()
                .unwrap()
                .exposure_mode_gates
                .push_back(gate.clone());
            gate
        }

        fn enqueue_focus_at(&self) -> ReplyGate<()> {
            let gate = ReplyGate::new();
            self.script
                .lock()
                .unwrap()
                .focus_at_gates
                .push_back(gate.clone());
            gate
        }

        fn enqueue_expose_at(&self) -> ReplyGate<()> {
            let gate = ReplyGate::new();
            self.script
                .lock()
                .unwrap()
                .expose_at_gates
                .push_back(gate.clone());
            gate
        }

        fn recorded_calls(&self) -> Vec<String> {
            self.script.lock().unwrap().recorded_calls.clone()
        }
    }

    impl CaptureHandle for ScriptedCapture {
        fn set_paused(&self, _paused: bool) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn reconfigure(
            &self,
            _format: CameraFormat,
            _fps: f64,
            stabilization: StabilizationMode,
        ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
            let effective = self
                .script
                .lock()
                .unwrap()
                .effective_stab_override
                .unwrap_or(stabilization);
            Box::pin(ready(Ok(effective)))
        }

        fn effective_stabilization(&self) -> StabilizationMode {
            self.script
                .lock()
                .unwrap()
                .effective_stab_override
                .unwrap_or(self.requested_stab)
        }

        fn preview_rotation(&self) -> Rotation {
            Rotation::Upright
        }

        fn on_previews_changed(&self) {}

        fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
            let mut script = self.script.lock().unwrap();
            script.recorded_calls.push(format!("zoom:{zoom}"));
            if let Some(gate) = script.zoom_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                let reply = script.zoom_reply_override.unwrap_or(zoom);
                Box::pin(ready(Ok(reply)))
            }
        }

        fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
            let mut script = self.script.lock().unwrap();
            script.recorded_calls.push(format!("torch:{mode:?}"));
            if let Some(gate) = script.torch_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                Box::pin(ready(Ok(())))
            }
        }

        fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
            let mut script = self.script.lock().unwrap();
            script.recorded_calls.push(format!("torch_level:{level}"));
            if let Some(gate) = script.torch_level_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                let reply = script.torch_level_reply_override.unwrap_or(level);
                Box::pin(ready(Ok(reply)))
            }
        }

        fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
            let mut script = self.script.lock().unwrap();
            script.recorded_calls.push(format!("focus_mode:{mode:?}"));
            if let Some(gate) = script.focus_mode_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                Box::pin(ready(Ok(())))
            }
        }

        fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
            let mut script = self.script.lock().unwrap();
            script
                .recorded_calls
                .push(format!("exposure_mode:{mode:?}"));
            if let Some(gate) = script.exposure_mode_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                Box::pin(ready(Ok(())))
            }
        }

        fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            let mut script = self.script.lock().unwrap();
            script
                .recorded_calls
                .push(format!("focus_at:{},{}", point.x, point.y));
            if let Some(gate) = script.focus_at_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                Box::pin(ready(Ok(())))
            }
        }

        fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            let mut script = self.script.lock().unwrap();
            script
                .recorded_calls
                .push(format!("expose_at:{},{}", point.x, point.y));
            if let Some(gate) = script.expose_at_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                Box::pin(ready(Ok(())))
            }
        }

        fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
            let mut script = self.script.lock().unwrap();
            script.recorded_calls.push(format!("ev:{ev}"));
            if let Some(gate) = script.ev_gates.pop_front() {
                Box::pin(gate.future())
            } else {
                let reply = script.ev_reply_override.unwrap_or(ev);
                Box::pin(ready(Ok(reply)))
            }
        }

        fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn stop_sync(&self) {}
    }

    struct ScriptedBackend {
        devices: Mutex<Vec<CameraDevice>>,
        observers: Mutex<Vec<DevicesObserver>>,
        next_scripts: Mutex<VecDeque<CaptureScript>>,
        captures: Mutex<Vec<Arc<ScriptedCapture>>>,
    }

    impl ScriptedBackend {
        fn new(devices: Vec<CameraDevice>) -> Self {
            Self {
                devices: Mutex::new(devices),
                observers: Mutex::new(Vec::new()),
                next_scripts: Mutex::new(VecDeque::new()),
                captures: Mutex::new(Vec::new()),
            }
        }

        fn push_script(&self, script: CaptureScript) {
            self.next_scripts.lock().unwrap().push_back(script);
        }

        fn captures(&self) -> Vec<Arc<ScriptedCapture>> {
            self.captures.lock().unwrap().clone()
        }

        fn emit_devices(&self, devices: Vec<CameraDevice>) {
            *self.devices.lock().unwrap() = devices.clone();
            let observers = self.observers.lock().unwrap().clone();
            for observer in observers {
                observer(devices.clone());
            }
        }
    }

    impl CameraBackend for ScriptedBackend {
        fn backend_id(&self) -> BackendId {
            BackendId::new(8301)
        }

        fn available(&self) -> BackendFuture<bool> {
            Box::pin(ready(true))
        }

        fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
            Box::pin(ready(self.devices.lock().unwrap().clone()))
        }

        fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
            self.observers.lock().unwrap().push(observer);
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
            let script = self
                .next_scripts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_default();
            let capture = Arc::new(ScriptedCapture::new(request.stabilization, script));
            self.captures.lock().unwrap().push(capture.clone());
            let handle: Arc<dyn CaptureHandle> = capture;
            Box::pin(ready(Ok(handle)))
        }
    }

    use crate::types::Authorization;

    fn full_device(id: &str) -> CameraDevice {
        CameraDevice::new(id, id, CameraFacing::Back, Lens::Wide)
            .with_default(true)
            .with_torch(true)
            .with_torch_level(true)
            .with_zoom_range(1.0, 8.0)
            .with_focus_point(true)
            .with_exposure_point(true)
            .with_exposure_bias_range(Some(ExposureBiasRange::new(-2.0, 2.0)))
            .with_stabilization(true)
            .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)])
    }

    fn setup_session(
        devices: Vec<CameraDevice>,
    ) -> (BackendGuard, Arc<ScriptedBackend>, CameraSession) {
        let backend = Arc::new(ScriptedBackend::new(devices));
        let guard = BackendGuard(install_global_backend(Some(backend.clone())));
        let session =
            CameraSession::new(CameraSessionConfig::new().with_pause_in_background(false));
        (guard, backend, session)
    }

    #[test]
    fn same_domain_stale_replies_cannot_overwrite_or_emit_misleading_events() {
        let _serial = lock_global_backend_for_test();
        let (_guard, backend, session) = setup_session(vec![full_device("cam-1")]);
        let events = Arc::new(Mutex::new(Vec::<CameraControlsEvent>::new()));
        let sink = events.clone();
        let _sub = session.on_controls(move |ev| sink.lock().unwrap().push(ev));

        ready_val(session.start()).unwrap();
        let capture = backend.captures()[0].clone();
        assert_eq!(events.lock().unwrap().len(), 0);

        let zoom_old_gate = capture.enqueue_zoom();
        let zoom_new_gate = capture.enqueue_zoom();
        let mut zoom_old = Box::pin(session.set_zoom(2.0));
        assert!(matches!(poll_once(&mut zoom_old), Poll::Pending));
        let mut zoom_new = Box::pin(session.set_zoom(6.0));
        assert!(matches!(poll_once(&mut zoom_new), Poll::Pending));
        zoom_new_gate.resolve(Ok(6.0));
        assert!(matches!(poll_once(&mut zoom_new), Poll::Ready(Ok(6.0))));
        assert_eq!(session.zoom(), 6.0);
        assert_eq!(events.lock().unwrap().len(), 1);
        zoom_old_gate.resolve(Ok(2.0));
        assert!(matches!(poll_once(&mut zoom_old), Poll::Ready(Ok(2.0))));
        assert_eq!(session.zoom(), 6.0);
        assert_eq!(events.lock().unwrap().len(), 1);

        let torch_on_gate = capture.enqueue_torch();
        let torch_level_gate = capture.enqueue_torch_level();
        let mut torch_on = Box::pin(session.set_torch(TorchMode::On));
        assert!(matches!(poll_once(&mut torch_on), Poll::Pending));
        let mut torch_level = Box::pin(session.set_torch_level(0.35));
        assert!(matches!(poll_once(&mut torch_level), Poll::Pending));
        torch_level_gate.resolve(Ok(0.35));
        assert!(matches!(poll_once(&mut torch_level), Poll::Ready(Ok(0.35))));
        assert_eq!(session.torch(), TorchMode::On);
        assert_eq!(session.torch_level(), 0.35);
        assert_eq!(events.lock().unwrap().len(), 2);
        torch_on_gate.resolve(Ok(()));
        assert!(matches!(poll_once(&mut torch_on), Poll::Ready(Ok(()))));
        assert_eq!(session.torch(), TorchMode::On);
        assert_eq!(session.torch_level(), 0.35);
        assert_eq!(events.lock().unwrap().len(), 2);

        let torch_level_old_gate = capture.enqueue_torch_level();
        let torch_off_gate = capture.enqueue_torch();
        let mut torch_level_old = Box::pin(session.set_torch_level(0.4));
        assert!(matches!(poll_once(&mut torch_level_old), Poll::Pending));
        let mut torch_off = Box::pin(session.set_torch(TorchMode::Off));
        assert!(matches!(poll_once(&mut torch_off), Poll::Pending));
        torch_off_gate.resolve(Ok(()));
        assert!(matches!(poll_once(&mut torch_off), Poll::Ready(Ok(()))));
        assert_eq!(session.torch(), TorchMode::Off);
        assert_eq!(session.torch_level(), 0.0);
        assert_eq!(events.lock().unwrap().len(), 3);
        torch_level_old_gate.resolve(Ok(0.4));
        assert!(matches!(
            poll_once(&mut torch_level_old),
            Poll::Ready(Ok(0.4))
        ));
        assert_eq!(session.torch(), TorchMode::Off);
        assert_eq!(session.torch_level(), 0.0);
        assert_eq!(events.lock().unwrap().len(), 3);

        let ev_old_gate = capture.enqueue_ev();
        let ev_new_gate = capture.enqueue_ev();
        let mut ev_old = Box::pin(session.set_exposure_bias(1.5));
        assert!(matches!(poll_once(&mut ev_old), Poll::Pending));
        let mut ev_new = Box::pin(session.set_exposure_bias(-1.0));
        assert!(matches!(poll_once(&mut ev_new), Poll::Pending));
        ev_new_gate.resolve(Ok(-1.0));
        assert!(matches!(poll_once(&mut ev_new), Poll::Ready(Ok(-1.0))));
        assert_eq!(session.exposure_bias(), -1.0);
        assert_eq!(events.lock().unwrap().len(), 4);
        ev_old_gate.resolve(Ok(1.5));
        assert!(matches!(poll_once(&mut ev_old), Poll::Ready(Ok(1.5))));
        assert_eq!(session.exposure_bias(), -1.0);
        assert_eq!(events.lock().unwrap().len(), 4);

        let focus_pt_gate = capture.enqueue_focus_at();
        let focus_mode_gate = capture.enqueue_focus_mode();
        let mut focus_pt = Box::pin(session.focus_at(0.2, 0.3));
        assert!(matches!(poll_once(&mut focus_pt), Poll::Pending));
        let mut focus_mode = Box::pin(session.set_focus_mode(FocusMode::ContinuousAuto));
        assert!(matches!(poll_once(&mut focus_mode), Poll::Pending));
        focus_mode_gate.resolve(Ok(()));
        assert!(matches!(poll_once(&mut focus_mode), Poll::Ready(Ok(()))));
        assert_eq!(session.focus_mode(), FocusMode::ContinuousAuto);
        assert_eq!(session.focus_point(), None);
        assert_eq!(events.lock().unwrap().len(), 5);
        focus_pt_gate.resolve(Ok(()));
        assert!(matches!(poll_once(&mut focus_pt), Poll::Ready(Ok(()))));
        assert_eq!(session.focus_point(), None);
        assert_eq!(events.lock().unwrap().len(), 5);

        let expose_pt_gate = capture.enqueue_expose_at();
        let expose_mode_gate = capture.enqueue_exposure_mode();
        let mut expose_pt = Box::pin(session.expose_at(0.2, 0.3));
        assert!(matches!(poll_once(&mut expose_pt), Poll::Pending));
        let mut expose_mode = Box::pin(session.set_exposure_mode(ExposureMode::ContinuousAuto));
        assert!(matches!(poll_once(&mut expose_mode), Poll::Pending));
        expose_mode_gate.resolve(Ok(()));
        assert!(matches!(poll_once(&mut expose_mode), Poll::Ready(Ok(()))));
        assert_eq!(session.exposure_mode(), ExposureMode::ContinuousAuto);
        assert_eq!(session.exposure_point(), None);
        assert_eq!(events.lock().unwrap().len(), 6);
        expose_pt_gate.resolve(Ok(()));
        assert!(matches!(poll_once(&mut expose_pt), Poll::Ready(Ok(()))));
        assert_eq!(session.exposure_point(), None);
        assert_eq!(events.lock().unwrap().len(), 6);

        ready_val(session.close());
    }

    #[test]
    fn independent_control_domains_commit_independently_out_of_order() {
        let _serial = lock_global_backend_for_test();
        let (_guard, backend, session) = setup_session(vec![full_device("cam-1")]);
        let events = Arc::new(Mutex::new(Vec::<CameraControlsEvent>::new()));
        let sink = events.clone();
        let _sub = session.on_controls(move |ev| sink.lock().unwrap().push(ev));

        ready_val(session.start()).unwrap();
        let capture = backend.captures()[0].clone();

        let zoom_gate = capture.enqueue_zoom();
        let mut zoom_fut = Box::pin(session.set_zoom(3.5));
        assert!(matches!(poll_once(&mut zoom_fut), Poll::Pending));

        ready_val(session.set_torch(TorchMode::On)).unwrap();
        assert_eq!(ready_val(session.set_exposure_bias(1.0)).unwrap(), 1.0);
        ready_val(session.focus_at(0.25, 0.75)).unwrap();
        ready_val(session.expose_at(0.4, 0.6)).unwrap();
        assert_eq!(events.lock().unwrap().len(), 4);
        assert_eq!(session.zoom(), 1.0);

        zoom_gate.resolve(Ok(3.5));
        assert!(matches!(poll_once(&mut zoom_fut), Poll::Ready(Ok(3.5))));
        assert_eq!(events.lock().unwrap().len(), 5);
        let last = *events.lock().unwrap().last().unwrap();
        assert_eq!(last.zoom, 3.5);
        assert_eq!(last.torch, TorchMode::On);
        assert_eq!(last.torch_level, 1.0);
        assert_eq!(last.exposure_bias, 1.0);
        assert_eq!(last.focus_point, Some(NormalizedPoint::new(0.25, 0.75)));
        assert_eq!(last.exposure_point, Some(NormalizedPoint::new(0.4, 0.6)));

        ready_val(session.close());
    }

    #[test]
    fn late_reply_from_older_capture_epoch_is_rejected_without_overwrite_or_event() {
        let _serial = lock_global_backend_for_test();
        let (_guard, backend, session) =
            setup_session(vec![full_device("cam-1"), full_device("cam-2")]);
        let events = Arc::new(Mutex::new(Vec::<CameraControlsEvent>::new()));
        let sink = events.clone();
        let _sub = session.on_controls(move |ev| sink.lock().unwrap().push(ev));

        ready_val(session.start()).unwrap();
        let first_capture = backend.captures()[0].clone();
        let switch_zoom_gate = first_capture.enqueue_zoom();
        let mut stale_switch_zoom = Box::pin(session.set_zoom(5.0));
        assert!(matches!(poll_once(&mut stale_switch_zoom), Poll::Pending));

        ready_val(session.switch_device("cam-2")).unwrap();
        assert_eq!(ready_val(session.set_zoom(2.5)).unwrap(), 2.5);
        let events_after_switch = events.lock().unwrap().len();
        switch_zoom_gate.resolve(Ok(5.0));
        assert!(matches!(
            poll_once(&mut stale_switch_zoom),
            Poll::Ready(Err(_))
        ));
        assert_eq!(session.zoom(), 2.5);
        assert_eq!(events.lock().unwrap().len(), events_after_switch);

        let second_capture = backend.captures()[1].clone();
        let stop_zoom_gate = second_capture.enqueue_zoom();
        let mut stale_stop_zoom = Box::pin(session.set_zoom(4.0));
        assert!(matches!(poll_once(&mut stale_stop_zoom), Poll::Pending));
        ready_val(session.stop()).unwrap();
        let events_after_stop = events.lock().unwrap().len();
        stop_zoom_gate.resolve(Ok(4.0));
        assert!(matches!(
            poll_once(&mut stale_stop_zoom),
            Poll::Ready(Err(_))
        ));
        assert_eq!(session.zoom(), 1.0);
        assert_eq!(events.lock().unwrap().len(), events_after_stop);

        ready_val(session.start()).unwrap();
        let third_capture = backend.captures()[2].clone();
        let close_zoom_gate = third_capture.enqueue_zoom();
        let mut stale_close_zoom = Box::pin(session.set_zoom(7.0));
        assert!(matches!(poll_once(&mut stale_close_zoom), Poll::Pending));
        ready_val(session.close());
        let events_after_close = events.lock().unwrap().len();
        close_zoom_gate.resolve(Ok(7.0));
        assert!(matches!(
            poll_once(&mut stale_close_zoom),
            Poll::Ready(Err(_))
        ));
        assert_eq!(session.zoom(), 1.0);
        assert_eq!(events.lock().unwrap().len(), events_after_close);
    }

    #[test]
    fn late_reply_after_hotplug_capability_reduction_is_clamped_without_misleading_event() {
        let _serial = lock_global_backend_for_test();
        let (_guard, backend, session) = setup_session(vec![full_device("cam-1")]);
        let events = Arc::new(Mutex::new(Vec::<CameraControlsEvent>::new()));
        let sink = events.clone();
        let _sub = session.on_controls(move |ev| sink.lock().unwrap().push(ev));

        ready_val(session.start()).unwrap();
        let capture = backend.captures()[0].clone();
        assert_eq!(ready_val(session.set_zoom(5.0)).unwrap(), 5.0);
        assert_eq!(events.lock().unwrap().len(), 1);

        let zoom_gate = capture.enqueue_zoom();
        let mut pending_zoom = Box::pin(session.set_zoom(6.0));
        assert!(matches!(poll_once(&mut pending_zoom), Poll::Pending));

        let reduced_zoom_device = full_device("cam-1").with_zoom_range(1.0, 3.0);
        backend.emit_devices(vec![reduced_zoom_device.clone()]);
        assert_eq!(session.zoom(), 3.0);
        assert_eq!(events.lock().unwrap().len(), 2);

        zoom_gate.resolve(Ok(6.0));
        assert!(matches!(poll_once(&mut pending_zoom), Poll::Ready(Ok(3.0))));
        assert_eq!(session.zoom(), 3.0);
        assert_eq!(events.lock().unwrap().len(), 2);

        let torch_gate = capture.enqueue_torch();
        let mut pending_torch = Box::pin(session.set_torch(TorchMode::On));
        assert!(matches!(poll_once(&mut pending_torch), Poll::Pending));

        let no_torch_device = reduced_zoom_device
            .with_torch(false)
            .with_torch_level(false);
        backend.emit_devices(vec![no_torch_device]);
        assert_eq!(session.torch(), TorchMode::Off);
        assert_eq!(events.lock().unwrap().len(), 2);

        torch_gate.resolve(Ok(()));
        assert!(matches!(poll_once(&mut pending_torch), Poll::Ready(Ok(()))));
        assert_eq!(session.torch(), TorchMode::Off);
        assert_eq!(session.torch_level(), 0.0);
        assert_eq!(events.lock().unwrap().len(), 2);

        ready_val(session.close());
    }

    #[test]
    fn restoration_clamps_returned_values_and_preserves_effective_stabilization() {
        let _serial = lock_global_backend_for_test();
        let first_device = full_device("cam-1").with_zoom_range(1.5, 6.0);
        let second_device = CameraDevice::new("cam-2", "cam-2", CameraFacing::Front, Lens::Wide)
            .with_zoom_range(1.0, 3.0)
            .with_torch(false)
            .with_torch_level(false)
            .with_focus_point(false)
            .with_exposure_point(false)
            .with_exposure_bias_range(Some(ExposureBiasRange::new(-1.0, 1.0)))
            .with_stabilization(false)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
        let (_guard, backend, session) = setup_session(vec![first_device, second_device]);
        let events = Arc::new(Mutex::new(Vec::<CameraControlsEvent>::new()));
        let sink = events.clone();
        let _sub = session.on_controls(move |ev| sink.lock().unwrap().push(ev));

        backend.push_script(CaptureScript {
            zoom_reply_override: Some(0.25),
            effective_stab_override: Some(StabilizationMode::Standard),
            ..CaptureScript::default()
        });
        ready_val(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("cam-1")
                    .with_stabilization(StabilizationMode::Cinematic)
                    .with_pause_in_background(false),
            ),
        )
        .unwrap();
        ready_val(session.start()).unwrap();
        assert_eq!(session.zoom(), 1.5);
        assert_eq!(session.stabilization(), StabilizationMode::Standard);
        assert_eq!(events.lock().unwrap().len(), 1);
        assert_eq!(events.lock().unwrap()[0].zoom, 1.5);
        assert_eq!(
            events.lock().unwrap()[0].stabilization,
            StabilizationMode::Standard
        );

        assert_eq!(ready_val(session.set_zoom(5.0)).unwrap(), 1.5);
        backend.captures()[0]
            .script
            .lock()
            .unwrap()
            .zoom_reply_override = None;
        assert_eq!(ready_val(session.set_zoom(5.0)).unwrap(), 5.0);
        assert_eq!(ready_val(session.set_torch_level(0.5)).unwrap(), 0.5);
        assert_eq!(ready_val(session.set_exposure_bias(1.75)).unwrap(), 1.75);
        ready_val(session.focus_at(0.3, 0.7)).unwrap();
        ready_val(session.set_focus_mode(FocusMode::Locked)).unwrap();
        ready_val(session.expose_at(0.4, 0.6)).unwrap();
        ready_val(session.set_exposure_mode(ExposureMode::Locked)).unwrap();

        backend.push_script(CaptureScript {
            zoom_reply_override: Some(9.0),
            ev_reply_override: Some(4.0),
            effective_stab_override: Some(StabilizationMode::Cinematic),
            ..CaptureScript::default()
        });
        ready_val(session.switch_device("cam-2")).unwrap();
        assert_eq!(session.zoom(), 3.0);
        assert_eq!(session.torch(), TorchMode::Off);
        assert_eq!(session.torch_level(), 0.0);
        assert_eq!(session.exposure_bias(), 1.0);
        assert_eq!(session.focus_point(), None);
        assert_eq!(session.focus_mode(), FocusMode::Locked);
        assert_eq!(session.exposure_point(), None);
        assert_eq!(session.exposure_mode(), ExposureMode::Locked);
        assert_eq!(session.stabilization(), StabilizationMode::Off);

        let second_calls = backend.captures()[1].recorded_calls();
        assert_eq!(
            second_calls,
            vec![
                "zoom:3",
                "ev:1",
                "focus_mode:Locked",
                "exposure_mode:Locked",
            ]
        );

        assert_eq!(
            ready_val(session.set_zoom(f64::NAN)).unwrap_err().code(),
            EINVAL
        );
        ready_val(session.close());
    }
}
