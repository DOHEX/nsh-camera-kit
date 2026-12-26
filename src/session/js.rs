use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak as RcWeak};
use std::sync::Weak;

use nsh_core::element::{
    Arg, CallCx, Callback, Class, Instance, JsError, JsHost, JsIn, JsOwned, JsValue, Local,
    PropEnum, PropError, Ret, Stop, System, TsTypes, class,
};
use nsh_core::prelude::spawn;

use super::events::{EngineEventHub, EngineEventSubscription, EventFilter};
use super::{CameraSession as RustCameraSession, SessionInner};
use crate::format::CameraSessionConfig;
use crate::types::{
    CameraControlsEvent, CameraDevice, CameraErrorEvent, CameraFormat, CameraInterruptedEvent,
    CameraSessionEvent, CameraSessionState, CameraStateEvent, ExposureMode, FocusMode,
    NormalizedPoint, StabilizationMode, TorchMode,
};

impl JsValue for RustCameraSession {
    fn ts_type(types: &mut TsTypes) -> String {
        types.class(<CameraSession as Class>::DEF)
    }

    fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
        let instance = <Instance<CameraSession> as Arg>::from_js(value)?;
        if instance.is_disposed() {
            return Err(PropError("CameraSession is disposed".to_owned()));
        }
        Ok(instance.with(|session| session.handle().clone()))
    }

    fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
        Ret::into_js(
            Instance::new(CameraSession::from_handle(self.clone())),
            host,
        )
    }
}

#[derive(Default)]
struct JsCameraSessions {
    next_id: Cell<u64>,
    sessions: RefCell<Vec<(u64, Weak<SessionInner>)>>,
    hubs: RefCell<HashMap<u64, Rc<EngineEventHub>>>,
}

impl JsCameraSessions {
    fn remove_hub(&self, session_id: u64, hub_id: u64) {
        if let Ok(mut hubs) = self.hubs.try_borrow_mut()
            && hubs
                .get(&session_id)
                .is_some_and(|hub| hub.hub_id() == hub_id)
        {
            hubs.remove(&session_id);
        }
    }
}

impl Local for JsCameraSessions {
    fn close(&self) {
        let hubs = std::mem::take(&mut *self.hubs.borrow_mut());
        for (_, hub) in hubs {
            hub.close();
        }
        let sessions = std::mem::take(&mut *self.sessions.borrow_mut());
        for (_, weak) in sessions {
            if let Some(inner) = weak.upgrade() {
                inner.close_sync();
            }
        }
    }
}

macro_rules! string_literal_tag {
    ($name:ident, $literal:literal) => {
        pub struct $name;

        impl JsValue for $name {
            fn ts_type(_types: &mut TsTypes) -> String {
                concat!("\"", $literal, "\"").to_owned()
            }

            fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
                if value.as_string().as_deref() == Some($literal) {
                    Ok(Self)
                } else {
                    Err(value.expected(concat!("\"", $literal, "\"")))
                }
            }

            fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
                $literal.to_owned().to_js(host)
            }
        }
    };
}

string_literal_tag!(StateEventTag, "state");
string_literal_tag!(ErrorEventTag, "error");
string_literal_tag!(InterruptedEventTag, "interrupted");
string_literal_tag!(ControlsEventTag, "controls");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PropEnum)]
pub enum SessionEventKind {
    State,
    Error,
    Interrupted,
    Controls,
}

impl From<SessionEventKind> for EventFilter {
    fn from(kind: SessionEventKind) -> Self {
        match kind {
            SessionEventKind::State => Self::State,
            SessionEventKind::Error => Self::Error,
            SessionEventKind::Interrupted => Self::Interrupted,
            SessionEventKind::Controls => Self::Controls,
        }
    }
}

impl JsValue for CameraSessionEvent {
    fn ts_type(types: &mut TsTypes) -> String {
        format!(
            "{} | {} | {} | {}",
            <CameraStateEvent as JsValue>::ts_type(types),
            <CameraErrorEvent as JsValue>::ts_type(types),
            <CameraInterruptedEvent as JsValue>::ts_type(types),
            <CameraControlsEvent as JsValue>::ts_type(types),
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
            Self::Controls(event) => event.to_js(host),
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
    session: RustCameraSession,
    owns_close_on_drop: bool,
    local_id: Option<(u64, RcWeak<JsCameraSessions>)>,
    next_sub_id: Cell<u64>,
    subscriptions: Rc<RefCell<Vec<(u64, EngineEventSubscription)>>>,
}

impl CameraSession {
    pub(super) fn from_handle(session: RustCameraSession) -> Self {
        Self {
            session,
            owns_close_on_drop: false,
            local_id: None,
            next_sub_id: Cell::new(1),
            subscriptions: Rc::new(RefCell::new(Vec::new())),
        }
    }

    pub(super) fn handle(&self) -> &RustCameraSession {
        &self.session
    }

    fn clone_handle(this: &Instance<Self>) -> Result<RustCameraSession, JsError> {
        if this.is_disposed() {
            return Err(JsError::Type("CameraSession is disposed".to_owned()));
        }
        Ok(this.with(|session| session.session.clone()))
    }
}

impl Drop for CameraSession {
    fn drop(&mut self) {
        let active = std::mem::take(&mut *self.subscriptions.borrow_mut());
        for (_, subscription) in active {
            subscription.cancel();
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
            self.session.close_sync();
        }
    }
}

#[class]
impl CameraSession {
    /// Creates a new `CameraSession` with optional `config`.
    pub fn new(config: Option<CameraSessionConfig>, sys: System) -> Self {
        let session = RustCameraSession::new(config.unwrap_or_default());
        let locals = sys.locals.get::<JsCameraSessions>();
        let id = locals.next_id.get();
        locals.next_id.set(id.wrapping_add(1));
        locals
            .sessions
            .borrow_mut()
            .push((id, session.downgrade_inner()));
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

    /// Current normalized torch intensity level snapshot in `[0.0, 1.0]`.
    #[getter]
    pub fn torch_level(&self) -> f64 {
        self.session.torch_level()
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

    /// Current normalized focus point-of-interest snapshot, or `null` when unset.
    #[getter]
    pub fn focus_point(&self) -> Option<NormalizedPoint> {
        self.session.focus_point()
    }

    /// Current normalized exposure point-of-interest snapshot, or `null` when unset.
    #[getter]
    pub fn exposure_point(&self) -> Option<NormalizedPoint> {
        self.session.exposure_point()
    }

    /// Effective hardware video stabilization mode snapshot.
    #[getter]
    pub fn stabilization(&self) -> StabilizationMode {
        self.session.stabilization()
    }

    /// Clamps `zoom` to the active device's `[minZoom, maxZoom]` bounds and resolves with the applied zoom factor.
    pub async fn set_zoom(this: Instance<Self>, zoom: f64) -> Result<f64, JsError> {
        let session = Self::clone_handle(&this)?;
        session.set_zoom(zoom).await.map_err(JsError::from)
    }

    /// Sets the active device's torch mode, failing with `ERR_UNSUPPORTED` when `hasTorch` is false.
    pub async fn set_torch(this: Instance<Self>, mode: TorchMode) -> Result<(), JsError> {
        let session = Self::clone_handle(&this)?;
        session.set_torch(mode).await.map_err(JsError::from)
    }

    /// Clamps `level` to `[0.0, 1.0]` and resolves with the applied torch level, failing with `ERR_UNSUPPORTED` when unsupported.
    pub async fn set_torch_level(this: Instance<Self>, level: f64) -> Result<f64, JsError> {
        let session = Self::clone_handle(&this)?;
        session.set_torch_level(level).await.map_err(JsError::from)
    }

    /// Sets the active device's focus mode (`continuousAuto` or `locked`).
    pub async fn set_focus_mode(this: Instance<Self>, mode: FocusMode) -> Result<(), JsError> {
        let session = Self::clone_handle(&this)?;
        session.set_focus_mode(mode).await.map_err(JsError::from)
    }

    /// Sets the active device's exposure mode (`continuousAuto` or `locked`).
    pub async fn set_exposure_mode(
        this: Instance<Self>,
        mode: ExposureMode,
    ) -> Result<(), JsError> {
        let session = Self::clone_handle(&this)?;
        session.set_exposure_mode(mode).await.map_err(JsError::from)
    }

    /// Sets a normalized focus point-of-interest with `x` and `y` in `[0.0, 1.0]`.
    pub async fn focus_at(this: Instance<Self>, x: f64, y: f64) -> Result<(), JsError> {
        let session = Self::clone_handle(&this)?;
        session.focus_at(x, y).await.map_err(JsError::from)
    }

    /// Sets a normalized exposure point-of-interest with `x` and `y` in `[0.0, 1.0]`.
    pub async fn expose_at(this: Instance<Self>, x: f64, y: f64) -> Result<(), JsError> {
        let session = Self::clone_handle(&this)?;
        session.expose_at(x, y).await.map_err(JsError::from)
    }

    /// Clamps `ev` to the active device's `exposureBiasRange` and resolves with the applied EV.
    pub async fn set_exposure_bias(this: Instance<Self>, ev: f64) -> Result<f64, JsError> {
        let session = Self::clone_handle(&this)?;
        session.set_exposure_bias(ev).await.map_err(JsError::from)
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

    /// Subscribes `listener` to `state`, `error`, `interrupted`, or `controls` session events and returns an unsubscribe function.
    #[overload(fn(event: StateEventTag, #[args(event)] listener: Callback<CameraStateEvent>) -> Stop)]
    #[overload(fn(event: ErrorEventTag, #[args(event)] listener: Callback<CameraErrorEvent>) -> Stop)]
    #[overload(fn(event: InterruptedEventTag, #[args(event)] listener: Callback<CameraInterruptedEvent>) -> Stop)]
    #[overload(fn(event: ControlsEventTag, #[args(event)] listener: Callback<CameraControlsEvent>) -> Stop)]
    pub fn on(
        &self,
        event: SessionEventKind,
        #[args(event)] listener: Callback<CameraSessionEvent>,
        sys: System,
        cx: CallCx<'_>,
    ) -> Stop {
        let locals = sys.locals.get::<JsCameraSessions>();
        let session_id = self.session.id();
        let existing = locals
            .hubs
            .borrow()
            .get(&session_id)
            .filter(|hub| !hub.is_closed())
            .cloned();
        let (hub, new_pump) = if let Some(hub) = existing {
            (hub, None)
        } else {
            let weak_locals = Rc::downgrade(&locals);
            let (hub, pump) = self.session.create_engine_event_hub(move |closed_hub_id| {
                if let Some(locals) = weak_locals.upgrade() {
                    locals.remove_hub(session_id, closed_hub_id);
                }
            });
            locals.hubs.borrow_mut().insert(session_id, hub.clone());
            (hub, Some(pump))
        };

        let subscription = hub.subscribe(EventFilter::from(event), move |ev| {
            listener.post(ev);
        });
        let sub_id = self.next_sub_id.get();
        self.next_sub_id.set(sub_id.wrapping_add(1));
        self.subscriptions
            .borrow_mut()
            .push((sub_id, subscription.clone()));

        if let Some(pump) = new_pump {
            cx.start(async move {
                spawn(pump.run());
            });
        }

        let weak_subs = Rc::downgrade(&self.subscriptions);
        Stop::new(move || {
            subscription.cancel();
            if let Some(subs) = weak_subs.upgrade() {
                subs.borrow_mut()
                    .retain(|(entry_id, _)| *entry_id != sub_id);
            }
        })
    }
}
