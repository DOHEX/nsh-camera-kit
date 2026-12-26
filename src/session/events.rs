use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use nsh_core::element::engine_id;
use nsh_core::prelude::spawn;

use crate::camera::{CameraSubscription, EventReceiver};
use crate::channel::EventChannel;
use crate::error::CameraError;
use crate::types::{
    CameraControlsEvent, CameraErrorEvent, CameraInterruptedEvent, CameraSessionEvent,
    CameraStateEvent, InterruptionReason,
};

type DirectSessionListener = Rc<dyn Fn(CameraSessionEvent)>;
type ObserverCallback = Box<dyn Fn(CameraSessionEvent) + Send + Sync>;

thread_local! {
    static DIRECT_SESSION_LISTENERS: RefCell<HashMap<u64, DirectSessionListener>> =
        RefCell::new(HashMap::new());
}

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
    active: AtomicBool,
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

    fn add(&self, filter: EventFilter, callback: ObserverCallback) -> Arc<ObserverEntry> {
        let mut state = self.lock_state();
        let id = state.next_id;
        state.next_id = id.wrapping_add(1);
        let entry = Arc::new(ObserverEntry {
            id,
            filter,
            active: AtomicBool::new(true),
            callback,
        });
        state.entries = state
            .entries
            .iter()
            .cloned()
            .chain([entry.clone()])
            .collect();
        entry
    }

    fn register(
        self: &Arc<Self>,
        filter: EventFilter,
        callback: ObserverCallback,
    ) -> ObserverRegistration {
        let entry = self.add(filter, callback);
        ObserverRegistration {
            registry: Arc::downgrade(self),
            entry,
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
    entry: Arc<ObserverEntry>,
}

impl ObserverRegistration {
    fn cancel(&self) {
        if !self.entry.deactivate() {
            return;
        }
        if let Some(registry) = self.registry.upgrade() {
            registry.remove_inactive(self.entry.id);
        }
    }
}

pub(super) struct EngineSubscriptionHandle {
    cancelled: AtomicBool,
    channel: Arc<EventChannel<CameraSessionEvent>>,
    registration: ObserverRegistration,
}

impl EngineSubscriptionHandle {
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.channel.close();
        self.registration.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

struct EngineTaskGuard(Arc<EngineSubscriptionHandle>);

impl Drop for EngineTaskGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) struct EngineEventPump {
    guard: EngineTaskGuard,
}

impl EngineEventPump {
    pub(super) async fn run(self, deliver: impl Fn(CameraSessionEvent)) {
        let guard = self.guard;
        while let Some(event) = guard.0.channel.next().await {
            if guard.0.is_cancelled() {
                break;
            }
            deliver(event);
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
    registry: Arc<EventRegistry>,
}

impl SessionEvents {
    pub(super) fn new() -> Self {
        Self {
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

    pub(super) fn subscribe_engine(
        &self,
        filter: EventFilter,
    ) -> (Arc<EngineSubscriptionHandle>, EngineEventPump) {
        let channel = Arc::new(EventChannel::new());
        let observer_channel = channel.clone();
        let registration = self
            .registry
            .register(filter, Box::new(move |event| observer_channel.push(event)));
        let handle = Arc::new(EngineSubscriptionHandle {
            cancelled: AtomicBool::new(false),
            channel,
            registration,
        });
        let pump = EngineEventPump {
            guard: EngineTaskGuard(handle.clone()),
        };
        (handle, pump)
    }

    fn subscribe_filtered(
        &self,
        filter: EventFilter,
        listener: impl Fn(CameraSessionEvent) + 'static,
    ) -> CameraSubscription {
        if engine_id().is_some() {
            let (handle, pump) = self.subscribe_engine(filter);
            spawn(pump.run(listener));
            return CameraSubscription::new(move || handle.cancel());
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
    fn engine_pump_filters_cancels_mid_stream_and_unregisters_on_drop() {
        let events = SessionEvents::new();
        let (handle, pump) = events.subscribe_engine(EventFilter::State);
        let delivered = Rc::new(RefCell::new(Vec::new()));
        let cancel_handle = handle.clone();
        let delivered_sink = delivered.clone();
        let mut pump_fut = Box::pin(pump.run(move |event| {
            if let CameraSessionEvent::State(state_event) = event {
                delivered_sink
                    .borrow_mut()
                    .push((state_event.previous, state_event.state));
                cancel_handle.cancel();
            }
        }));

        let dispatcher = events.snapshot();
        dispatcher.emit_interrupted(true, InterruptionReason::System);
        dispatcher.emit_state(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        ));
        dispatcher.emit_state(CameraStateEvent::new(
            CameraSessionState::Starting,
            CameraSessionState::Running,
        ));

        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::as_mut(&mut pump_fut).poll(&mut cx),
            Poll::Ready(())
        ));
        assert_eq!(
            *delivered.borrow(),
            vec![(CameraSessionState::Idle, CameraSessionState::Starting)]
        );
        assert_eq!(events.snapshot().entries.len(), 0);

        let (_dropped_handle, dropped_pump) = events.subscribe_engine(EventFilter::All);
        assert_eq!(events.snapshot().entries.len(), 1);
        drop(dropped_pump);
        assert_eq!(events.snapshot().entries.len(), 0);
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
        let mut next_a = Box::pin(closed_receiver.next());
        let async_waker_a = Waker::from(waker_a.clone());
        let async_waker_b = Waker::from(waker_b.clone());
        assert!(matches!(
            next_a
                .as_mut()
                .poll(&mut Context::from_waker(&async_waker_a)),
            Poll::Ready(Some(_))
        ));
        let mut next_a = Box::pin(closed_receiver.next());
        let mut next_b = Box::pin(closed_receiver.next());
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
