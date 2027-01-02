use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak as RcWeak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use nsh_core::element::{EngineId, engine_id};
use nsh_core::prelude::spawn;

use crate::camera::{CameraSubscription, EventReceiver};
use crate::channel::EventChannel;
use crate::error::CameraError;
use crate::types::{
    CameraControlsEvent, CameraErrorEvent, CameraInterruptedEvent, CameraSessionEvent,
    CameraStateEvent, InterruptionReason,
};

type DirectSessionListener = Rc<dyn Fn(CameraSessionEvent)>;
type EngineListenerCallback = Rc<dyn Fn(CameraSessionEvent)>;
type HubCloseCallback = Box<dyn FnOnce(u64)>;
type ObserverCallback = Box<dyn Fn(CameraSessionEvent) + Send + Sync>;

thread_local! {
    static DIRECT_SESSION_LISTENERS: RefCell<HashMap<u64, DirectSessionListener>> =
        RefCell::new(HashMap::new());
    static ENGINE_EVENT_HUBS: RefCell<HashMap<(u64, EngineId), Rc<EngineEventHub>>> =
        RefCell::new(HashMap::new());
}

static NEXT_SESSION_EVENTS_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_ENGINE_HUB_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_DIRECT_SESSION_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventFilter {
    All,
    State,
    Error,
    Interrupted,
    Controls,
}

impl EventFilter {
    fn matches(self, event: &CameraSessionEvent) -> bool {
        matches!(
            (self, event),
            (Self::All, _)
                | (Self::State, CameraSessionEvent::State(_))
                | (Self::Error, CameraSessionEvent::Error(_))
                | (Self::Interrupted, CameraSessionEvent::Interrupted(_))
                | (Self::Controls, CameraSessionEvent::Controls(_))
        )
    }
}

struct ObserverEntry {
    id: u64,
    filter: EventFilter,
    active: Arc<AtomicBool>,
    callback: ObserverCallback,
}

impl ObserverEntry {
    fn notify(&self, event: &CameraSessionEvent) {
        if !self.active.load(Ordering::Acquire) || !self.filter.matches(event) {
            return;
        }
        (self.callback)(event.clone());
    }

    fn deactivate(&self) -> bool {
        self.active.swap(false, Ordering::AcqRel)
    }
}

struct EventRegistryState {
    next_id: u64,
    entries: Arc<[Arc<ObserverEntry>]>,
}

struct EventRegistry {
    state: Mutex<EventRegistryState>,
}

impl EventRegistry {
    fn new() -> Self {
        Self {
            state: Mutex::new(EventRegistryState {
                next_id: 1,
                entries: Arc::new([]),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, EventRegistryState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn add(&self, filter: EventFilter, callback: ObserverCallback) -> (u64, Arc<AtomicBool>) {
        let mut state = self.lock_state();
        let id = state.next_id;
        state.next_id = id.wrapping_add(1);
        let active = Arc::new(AtomicBool::new(true));
        let entry = Arc::new(ObserverEntry {
            id,
            filter,
            active: active.clone(),
            callback,
        });
        state.entries = state.entries.iter().cloned().chain([entry]).collect();
        (id, active)
    }

    fn register(
        self: &Arc<Self>,
        filter: EventFilter,
        callback: ObserverCallback,
    ) -> ObserverRegistration {
        let (entry_id, active) = self.add(filter, callback);
        ObserverRegistration {
            registry: Arc::downgrade(self),
            entry_id,
            active,
        }
    }

    fn remove_inactive(&self, id: u64) {
        let mut state = self.lock_state();
        state.entries = state
            .entries
            .iter()
            .filter(|entry| entry.id != id)
            .cloned()
            .collect();
    }

    fn snapshot(&self) -> Arc<[Arc<ObserverEntry>]> {
        self.lock_state().entries.clone()
    }

    fn clear(&self) {
        let entries = {
            let mut state = self.lock_state();
            std::mem::replace(&mut state.entries, Arc::new([]))
        };
        for entry in entries.iter() {
            entry.deactivate();
        }
        drop(entries);
    }
}

struct ObserverRegistration {
    registry: Weak<EventRegistry>,
    entry_id: u64,
    active: Arc<AtomicBool>,
}

impl ObserverRegistration {
    fn cancel(&self) {
        if !self.active.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(registry) = self.registry.upgrade() {
            registry.remove_inactive(self.entry_id);
        }
    }
}

struct CloseOnDrop(Arc<EventChannel<CameraSessionEvent>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[derive(Clone)]
struct EngineListenerEntry {
    id: u64,
    filter: EventFilter,
    active: Rc<Cell<bool>>,
    callback: EngineListenerCallback,
}

pub(super) struct EngineEventHub {
    hub_id: u64,
    closed: Cell<bool>,
    next_listener_id: Cell<u64>,
    listeners: RefCell<Vec<EngineListenerEntry>>,
    channel: Arc<EventChannel<CameraSessionEvent>>,
    registration: RefCell<Option<ObserverRegistration>>,
    on_close: RefCell<Option<HubCloseCallback>>,
}

impl EngineEventHub {
    pub(super) fn hub_id(&self) -> u64 {
        self.hub_id
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.get()
    }

    pub(super) fn subscribe(
        self: &Rc<Self>,
        filter: EventFilter,
        callback: impl Fn(CameraSessionEvent) + 'static,
    ) -> EngineEventSubscription {
        let listener_id = self.next_listener_id.get();
        self.next_listener_id.set(listener_id.wrapping_add(1));
        let active = Rc::new(Cell::new(true));
        self.listeners.borrow_mut().push(EngineListenerEntry {
            id: listener_id,
            filter,
            active: active.clone(),
            callback: Rc::new(callback),
        });
        EngineEventSubscription {
            hub: Rc::downgrade(self),
            listener_id,
            active,
        }
    }

    fn unsubscribe(&self, listener_id: u64, active: &Cell<bool>) {
        if !active.replace(false) {
            return;
        }
        let empty = {
            let mut listeners = self.listeners.borrow_mut();
            listeners.retain(|entry| entry.id != listener_id);
            listeners.is_empty()
        };
        if empty {
            self.close();
        }
    }

    pub(super) fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        self.channel.close();
        if let Some(registration) = self.registration.borrow_mut().take() {
            registration.cancel();
        }
        let listeners = std::mem::take(&mut *self.listeners.borrow_mut());
        for entry in &listeners {
            entry.active.set(false);
        }
        drop(listeners);
        let on_close = self.on_close.borrow_mut().take();
        if let Some(on_close) = on_close {
            on_close(self.hub_id);
        }
    }

    fn dispatch(&self, event: CameraSessionEvent) {
        let entries = self.listeners.borrow().clone();
        for entry in entries {
            if self.closed.get() {
                break;
            }
            if !entry.active.get() || !entry.filter.matches(&event) {
                continue;
            }
            (entry.callback)(event.clone());
        }
    }
}

#[derive(Clone)]
pub(super) struct EngineEventSubscription {
    hub: RcWeak<EngineEventHub>,
    listener_id: u64,
    active: Rc<Cell<bool>>,
}

impl EngineEventSubscription {
    pub(super) fn cancel(&self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.unsubscribe(self.listener_id, &self.active);
        } else {
            self.active.set(false);
        }
    }
}

struct EngineHubGuard(Rc<EngineEventHub>);

impl Drop for EngineHubGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

pub(super) struct EngineEventPump {
    guard: EngineHubGuard,
}

impl EngineEventPump {
    pub(super) async fn run(self) {
        let guard = self.guard;
        while let Some(event) = guard.0.channel.next().await {
            if guard.0.is_closed() {
                break;
            }
            guard.0.dispatch(event);
        }
    }
}

#[derive(Clone)]
pub(super) struct EventDispatcher {
    entries: Arc<[Arc<ObserverEntry>]>,
}

impl Default for EventDispatcher {
    fn default() -> Self {
        Self::empty()
    }
}

impl EventDispatcher {
    pub(super) fn empty() -> Self {
        Self {
            entries: Arc::new([]),
        }
    }

    pub(super) fn emit(&self, event: CameraSessionEvent) {
        for entry in self.entries.iter() {
            entry.notify(&event);
        }
    }

    pub(super) fn emit_state(&self, event: CameraStateEvent) {
        self.emit(CameraSessionEvent::State(event));
    }

    pub(super) fn emit_error(&self, error: &CameraError) {
        self.emit(CameraSessionEvent::Error(CameraErrorEvent::from_error(
            error,
        )));
    }

    pub(super) fn emit_interrupted(&self, interrupted: bool, reason: InterruptionReason) {
        self.emit(CameraSessionEvent::Interrupted(
            CameraInterruptedEvent::new(interrupted, reason),
        ));
    }

    pub(super) fn emit_controls(&self, event: Option<CameraControlsEvent>) {
        if let Some(event) = event {
            self.emit(CameraSessionEvent::Controls(event));
        }
    }
}

pub(super) struct SessionEvents {
    id: u64,
    registry: Arc<EventRegistry>,
}

impl SessionEvents {
    pub(super) fn new() -> Self {
        Self {
            id: NEXT_SESSION_EVENTS_ID.fetch_add(1, Ordering::Relaxed),
            registry: Arc::new(EventRegistry::new()),
        }
    }

    pub(super) fn snapshot(&self) -> EventDispatcher {
        EventDispatcher {
            entries: self.registry.snapshot(),
        }
    }

    pub(super) fn clear(&self) {
        self.registry.clear();
    }

    pub(super) fn create_engine_hub(
        &self,
        on_close: impl FnOnce(u64) + 'static,
    ) -> (Rc<EngineEventHub>, EngineEventPump) {
        let hub_id = NEXT_ENGINE_HUB_ID.fetch_add(1, Ordering::Relaxed);
        let channel = Arc::new(EventChannel::new());
        let observer_channel = CloseOnDrop(channel.clone());
        let registration = self.registry.register(
            EventFilter::All,
            Box::new(move |event| observer_channel.0.push(event)),
        );
        let hub = Rc::new(EngineEventHub {
            hub_id,
            closed: Cell::new(false),
            next_listener_id: Cell::new(1),
            listeners: RefCell::new(Vec::new()),
            channel,
            registration: RefCell::new(Some(registration)),
            on_close: RefCell::new(Some(Box::new(on_close))),
        });
        let pump = EngineEventPump {
            guard: EngineHubGuard(hub.clone()),
        };
        (hub, pump)
    }

    fn subscribe_filtered(
        &self,
        filter: EventFilter,
        listener: impl Fn(CameraSessionEvent) + 'static,
    ) -> CameraSubscription {
        if let Some(current_engine) = engine_id() {
            let key = (self.id, current_engine);
            let existing = ENGINE_EVENT_HUBS.with(|hubs| {
                hubs.borrow()
                    .get(&key)
                    .filter(|hub| !hub.is_closed())
                    .cloned()
            });
            let (hub, new_pump) = if let Some(hub) = existing {
                (hub, None)
            } else {
                let (hub, pump) = self.create_engine_hub(move |closed_hub_id| {
                    let _ = ENGINE_EVENT_HUBS.try_with(|hubs| {
                        if let Ok(mut hubs) = hubs.try_borrow_mut()
                            && hubs
                                .get(&key)
                                .is_some_and(|entry| entry.hub_id() == closed_hub_id)
                        {
                            hubs.remove(&key);
                        }
                    });
                });
                ENGINE_EVENT_HUBS.with(|hubs| {
                    hubs.borrow_mut().insert(key, hub.clone());
                });
                (hub, Some(pump))
            };
            let subscription = hub.subscribe(filter, listener);
            if let Some(pump) = new_pump {
                spawn(pump.run());
            }
            return CameraSubscription::new(move || subscription.cancel());
        }

        let listener_id = NEXT_DIRECT_SESSION_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
        let owner_thread = std::thread::current().id();
        DIRECT_SESSION_LISTENERS.with(|listeners| {
            listeners
                .borrow_mut()
                .insert(listener_id, Rc::new(listener));
        });
        let registration = self.registry.register(
            filter,
            Box::new(move |event| {
                if std::thread::current().id() != owner_thread {
                    return;
                }
                let callback = DIRECT_SESSION_LISTENERS
                    .try_with(|listeners| listeners.borrow().get(&listener_id).cloned())
                    .ok()
                    .flatten();
                if let Some(callback) = callback {
                    callback(event);
                }
            }),
        );
        CameraSubscription::new(move || {
            registration.cancel();
            let _ = DIRECT_SESSION_LISTENERS.try_with(|listeners| {
                listeners.borrow_mut().remove(&listener_id);
            });
        })
    }

    pub(super) fn on_event(
        &self,
        listener: impl Fn(CameraSessionEvent) + 'static,
    ) -> CameraSubscription {
        self.subscribe_filtered(EventFilter::All, listener)
    }

    pub(super) fn on_state(
        &self,
        listener: impl Fn(CameraStateEvent) + 'static,
    ) -> CameraSubscription {
        self.subscribe_filtered(EventFilter::State, move |event| {
            if let CameraSessionEvent::State(state_event) = event {
                listener(state_event);
            }
        })
    }

    pub(super) fn on_error(
        &self,
        listener: impl Fn(CameraErrorEvent) + 'static,
    ) -> CameraSubscription {
        self.subscribe_filtered(EventFilter::Error, move |event| {
            if let CameraSessionEvent::Error(error_event) = event {
                listener(error_event);
            }
        })
    }

    pub(super) fn on_interrupted(
        &self,
        listener: impl Fn(CameraInterruptedEvent) + 'static,
    ) -> CameraSubscription {
        self.subscribe_filtered(EventFilter::Interrupted, move |event| {
            if let CameraSessionEvent::Interrupted(interrupted_event) = event {
                listener(interrupted_event);
            }
        })
    }

    pub(super) fn on_controls(
        &self,
        listener: impl Fn(CameraControlsEvent) + 'static,
    ) -> CameraSubscription {
        self.subscribe_filtered(EventFilter::Controls, move |event| {
            if let CameraSessionEvent::Controls(controls_event) = event {
                listener(controls_event);
            }
        })
    }

    pub(super) fn open_receiver(&self) -> EventReceiver<CameraSessionEvent> {
        let channel = Arc::new(EventChannel::new());
        let observer_channel = channel.clone();
        let registration = self.registry.register(
            EventFilter::All,
            Box::new(move |event| observer_channel.push(event)),
        );
        EventReceiver::new(channel, move || registration.cancel())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::sync::{Arc, Barrier};
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::error::CameraErrorKind;
    use crate::types::CameraSessionState;

    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn controls_event(zoom: f64) -> CameraControlsEvent {
        CameraControlsEvent {
            zoom,
            ..CameraControlsEvent::default()
        }
    }

    #[test]
    fn ordered_delivery_and_filtering_match_each_subscription_kind() {
        let events = SessionEvents::new();
        let all = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let states = Rc::new(RefCell::new(Vec::new()));
        let errors = Rc::new(RefCell::new(Vec::new()));
        let interrupted = Rc::new(RefCell::new(Vec::new()));
        let controls = Rc::new(RefCell::new(Vec::new()));

        let _all_sub = events.on_event({
            let all = all.clone();
            move |ev| {
                let tag = match ev {
                    CameraSessionEvent::State(_) => "state",
                    CameraSessionEvent::Error(_) => "error",
                    CameraSessionEvent::Interrupted(_) => "interrupted",
                    CameraSessionEvent::Controls(_) => "controls",
                };
                all.borrow_mut().push(tag);
            }
        });
        let _state_sub = events.on_state({
            let states = states.clone();
            move |ev| states.borrow_mut().push((ev.previous, ev.state))
        });
        let _error_sub = events.on_error({
            let errors = errors.clone();
            move |ev| errors.borrow_mut().push(ev.message)
        });
        let _interrupted_sub = events.on_interrupted({
            let interrupted = interrupted.clone();
            move |ev| interrupted.borrow_mut().push((ev.interrupted, ev.reason))
        });
        let _controls_sub = events.on_controls({
            let controls = controls.clone();
            move |ev| controls.borrow_mut().push(ev.zoom)
        });

        let dispatcher = events.snapshot();
        dispatcher.emit_state(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        ));
        dispatcher.emit_state(CameraStateEvent::new(
            CameraSessionState::Starting,
            CameraSessionState::Running,
        ));
        dispatcher.emit_interrupted(true, InterruptionReason::System);
        dispatcher.emit_controls(Some(controls_event(2.0)));
        dispatcher.emit_controls(None);
        dispatcher.emit_error(&CameraError::new(CameraErrorKind::Io, "boom"));

        assert_eq!(
            *all.borrow(),
            vec!["state", "state", "interrupted", "controls", "error"]
        );
        assert_eq!(
            *states.borrow(),
            vec![
                (CameraSessionState::Idle, CameraSessionState::Starting),
                (CameraSessionState::Starting, CameraSessionState::Running),
            ]
        );
        assert_eq!(
            *interrupted.borrow(),
            vec![(true, InterruptionReason::System)]
        );
        assert_eq!(*controls.borrow(), vec![2.0]);
        assert_eq!(*errors.borrow(), vec!["boom".to_owned()]);
    }

    #[test]
    fn direct_listener_ignores_cross_thread_events_while_receiver_keeps_fifo_order() {
        let events = Arc::new(SessionEvents::new());
        let receiver = events.open_receiver();
        let direct_count = Rc::new(RefCell::new(0usize));
        let _sub = events.on_state({
            let direct_count = direct_count.clone();
            move |_| *direct_count.borrow_mut() += 1
        });

        let same_thread = events.snapshot();
        same_thread.emit_state(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        ));

        let worker_events = events.clone();
        thread::spawn(move || {
            let dispatcher = worker_events.snapshot();
            dispatcher.emit_state(CameraStateEvent::new(
                CameraSessionState::Starting,
                CameraSessionState::Running,
            ));
            dispatcher.emit_interrupted(true, InterruptionReason::Background);
        })
        .join()
        .unwrap();

        assert_eq!(*direct_count.borrow(), 1);
        assert_eq!(
            receiver.try_recv(),
            Some(CameraSessionEvent::State(CameraStateEvent::new(
                CameraSessionState::Idle,
                CameraSessionState::Starting,
            )))
        );
        assert_eq!(
            receiver.try_recv(),
            Some(CameraSessionEvent::State(CameraStateEvent::new(
                CameraSessionState::Starting,
                CameraSessionState::Running,
            )))
        );
        assert_eq!(
            receiver.try_recv(),
            Some(CameraSessionEvent::Interrupted(
                CameraInterruptedEvent::new(true, InterruptionReason::Background)
            ))
        );
        assert!(receiver.try_recv().is_none());
    }

    #[test]
    fn reentrant_unsubscribe_and_subscribe_during_callback_do_not_deadlock_or_duplicate() {
        let events = Rc::new(SessionEvents::new());
        let self_sub: Rc<RefCell<Option<CameraSubscription>>> = Rc::new(RefCell::new(None));
        let sibling_sub: Rc<RefCell<Option<CameraSubscription>>> = Rc::new(RefCell::new(None));
        let late_sub: Rc<RefCell<Option<CameraSubscription>>> = Rc::new(RefCell::new(None));
        let log = Rc::new(RefCell::new(Vec::<&'static str>::new()));

        *self_sub.borrow_mut() = Some(events.on_state({
            let events = events.clone();
            let self_sub = self_sub.clone();
            let sibling_sub = sibling_sub.clone();
            let late_sub = late_sub.clone();
            let log = log.clone();
            move |_| {
                log.borrow_mut().push("self");
                drop(self_sub.borrow_mut().take());
                drop(sibling_sub.borrow_mut().take());
                let late_log = log.clone();
                *late_sub.borrow_mut() = Some(events.on_state(move |_| {
                    late_log.borrow_mut().push("late");
                }));
            }
        }));
        *sibling_sub.borrow_mut() = Some(events.on_state({
            let log = log.clone();
            move |_| log.borrow_mut().push("sibling")
        }));

        let first_batch = events.snapshot();
        first_batch.emit_state(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        ));
        first_batch.emit_state(CameraStateEvent::new(
            CameraSessionState::Starting,
            CameraSessionState::Running,
        ));
        assert_eq!(*log.borrow(), vec!["self"]);

        let second_batch = events.snapshot();
        second_batch.emit_state(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Idle,
        ));
        assert_eq!(*log.borrow(), vec!["self", "late"]);
    }

    #[test]
    fn engine_hub_preserves_cross_kind_fifo_cancels_reentrantly_and_cleans_up_on_drop_and_clear() {
        let events = SessionEvents::new();
        let closed_id = Rc::new(Cell::new(None));
        let (hub, pump) = events.create_engine_hub({
            let closed_id = closed_id.clone();
            move |id| closed_id.set(Some(id))
        });

        let ordered = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let self_sub: Rc<RefCell<Option<EngineEventSubscription>>> = Rc::new(RefCell::new(None));
        let sibling_sub: Rc<RefCell<Option<EngineEventSubscription>>> = Rc::new(RefCell::new(None));

        let _state_sub = hub.subscribe(EventFilter::State, {
            let ordered = ordered.clone();
            move |_| ordered.borrow_mut().push("state")
        });
        let _controls_sub = hub.subscribe(EventFilter::Controls, {
            let ordered = ordered.clone();
            move |_| ordered.borrow_mut().push("controls")
        });
        let _error_sub = hub.subscribe(EventFilter::Error, {
            let ordered = ordered.clone();
            move |_| ordered.borrow_mut().push("error")
        });
        *self_sub.borrow_mut() = Some(hub.subscribe(EventFilter::State, {
            let ordered = ordered.clone();
            let self_sub = self_sub.clone();
            let sibling_sub = sibling_sub.clone();
            move |_| {
                ordered.borrow_mut().push("self");
                if let Some(sub) = self_sub.borrow_mut().take() {
                    sub.cancel();
                }
                if let Some(sub) = sibling_sub.borrow_mut().take() {
                    sub.cancel();
                }
            }
        }));
        *sibling_sub.borrow_mut() = Some(hub.subscribe(EventFilter::State, {
            let ordered = ordered.clone();
            move |_| ordered.borrow_mut().push("sibling")
        }));

        let dispatcher = events.snapshot();
        dispatcher.emit_state(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Idle,
        ));
        dispatcher.emit_controls(Some(controls_event(1.0)));
        dispatcher.emit_error(&CameraError::new(CameraErrorKind::Io, "unplugged"));

        let mut cx = Context::from_waker(Waker::noop());
        let mut pump_fut = Box::pin(pump.run());
        assert!(matches!(
            Pin::as_mut(&mut pump_fut).poll(&mut cx),
            Poll::Pending
        ));
        assert_eq!(
            *ordered.borrow(),
            vec!["state", "self", "controls", "error"]
        );
        assert_eq!(closed_id.get(), None);
        assert_eq!(events.snapshot().entries.len(), 1);

        drop(dispatcher);
        events.clear();
        assert!(matches!(
            Pin::as_mut(&mut pump_fut).poll(&mut cx),
            Poll::Ready(())
        ));
        assert_eq!(closed_id.get(), Some(hub.hub_id()));
        assert_eq!(events.snapshot().entries.len(), 0);

        let cleared_closed = Rc::new(Cell::new(None));
        let (cleared_hub, cleared_pump) = events.create_engine_hub({
            let cleared_closed = cleared_closed.clone();
            move |id| cleared_closed.set(Some(id))
        });
        let _keep_sub = cleared_hub.subscribe(EventFilter::All, |_| {});
        assert_eq!(events.snapshot().entries.len(), 1);
        events.clear();
        assert_eq!(events.snapshot().entries.len(), 0);
        let mut cleared_fut = Box::pin(cleared_pump.run());
        assert!(matches!(
            Pin::as_mut(&mut cleared_fut).poll(&mut cx),
            Poll::Ready(())
        ));
        assert_eq!(cleared_closed.get(), Some(cleared_hub.hub_id()));

        let dropped_closed = Rc::new(Cell::new(None));
        let (dropped_hub, dropped_pump) = events.create_engine_hub({
            let dropped_closed = dropped_closed.clone();
            move |id| dropped_closed.set(Some(id))
        });
        assert_eq!(events.snapshot().entries.len(), 1);
        drop(dropped_pump);
        assert_eq!(events.snapshot().entries.len(), 0);
        assert_eq!(dropped_closed.get(), Some(dropped_hub.hub_id()));
    }

    #[test]
    fn closing_event_receiver_wakes_all_blocked_and_async_waiters_and_suppresses_events() {
        let events = Arc::new(SessionEvents::new());
        let closed_receiver = Arc::new(events.open_receiver());
        let active_receiver = events.open_receiver();

        events.snapshot().emit_state(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        ));

        let waker_a = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker_b = Arc::new(FlagWaker(AtomicBool::new(false)));
        let mut next_a = std::pin::pin!(closed_receiver.next());
        let async_waker_a = Waker::from(waker_a.clone());
        let async_waker_b = Waker::from(waker_b.clone());
        assert!(matches!(
            next_a
                .as_mut()
                .poll(&mut Context::from_waker(&async_waker_a)),
            Poll::Ready(Some(_))
        ));
        let mut next_a = std::pin::pin!(closed_receiver.next());
        let mut next_b = std::pin::pin!(closed_receiver.next());
        assert!(matches!(
            next_a
                .as_mut()
                .poll(&mut Context::from_waker(&async_waker_a)),
            Poll::Pending
        ));
        assert!(matches!(
            next_b
                .as_mut()
                .poll(&mut Context::from_waker(&async_waker_b)),
            Poll::Pending
        ));

        let barrier = Arc::new(Barrier::new(3));
        let blocking_a = {
            let rx = closed_receiver.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                rx.recv()
            })
        };
        let blocking_b = {
            let rx = closed_receiver.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                rx.recv_timeout(Duration::from_secs(5))
            })
        };

        barrier.wait();
        thread::sleep(Duration::from_millis(20));
        closed_receiver.close();

        assert!(blocking_a.join().unwrap().is_none());
        assert!(blocking_b.join().unwrap().is_none());
        assert!(waker_a.0.load(Ordering::Acquire));
        assert!(waker_b.0.load(Ordering::Acquire));
        assert!(matches!(
            next_a
                .as_mut()
                .poll(&mut Context::from_waker(&async_waker_a)),
            Poll::Ready(None)
        ));
        assert!(matches!(
            next_b
                .as_mut()
                .poll(&mut Context::from_waker(&async_waker_b)),
            Poll::Ready(None)
        ));

        let buffered_receiver = events.open_receiver();
        events.snapshot().emit_state(CameraStateEvent::new(
            CameraSessionState::Starting,
            CameraSessionState::Running,
        ));
        buffered_receiver.close();
        assert!(buffered_receiver.try_recv().is_none());
        assert!(closed_receiver.try_recv().is_none());
        assert_eq!(
            active_receiver.try_recv(),
            Some(CameraSessionEvent::State(CameraStateEvent::new(
                CameraSessionState::Idle,
                CameraSessionState::Starting,
            )))
        );
        assert_eq!(
            active_receiver.try_recv(),
            Some(CameraSessionEvent::State(CameraStateEvent::new(
                CameraSessionState::Starting,
                CameraSessionState::Running,
            )))
        );
    }
}
