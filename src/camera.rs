use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nsh_core::element::{CallCx, Callback, Local, Stop, System, engine_id};
use nsh_core::prelude::*;

use crate::backend::{BackendSubscription, active_backend, is_surface_supported};
use crate::channel::{
    EventChannel, LocalDirectEntry, LocalEventQueue, SyncDelivery, drain_local_queue,
};
use crate::types::{Authorization, CameraDevice};

type CancelCallback = Rc<dyn Fn()>;

thread_local! {
    static DIRECT_LISTENERS: RefCell<HashMap<u64, LocalDirectEntry<Vec<CameraDevice>>>> =
        RefCell::new(HashMap::new());
}

static NEXT_DIRECT_ID: AtomicU64 = AtomicU64::new(1);

struct EngineSubscriptionHandle {
    cancelled: Arc<AtomicBool>,
    channel: Arc<EventChannel<Vec<CameraDevice>>>,
    backend_slot: Arc<Mutex<Option<BackendSubscription>>>,
}

impl EngineSubscriptionHandle {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            channel: Arc::new(EventChannel::new()),
            backend_slot: Arc::new(Mutex::new(None)),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let subscription = self
            .backend_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(subscription) = subscription {
            subscription.cancel();
        }
        self.channel.close();
    }

    fn attach_and_spawn(self: &Arc<Self>, deliver: impl Fn(Vec<CameraDevice>) + 'static) {
        if !is_surface_supported() || self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let tx = self.channel.clone();
        let subscription = active_backend().subscribe_devices(Arc::new(move |devices| {
            tx.push(devices);
        }));
        {
            let mut slot = self
                .backend_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.cancelled.load(Ordering::Acquire) {
                subscription.cancel();
                return;
            }
            *slot = Some(subscription);
        }
        let guard = TaskCancelGuard(self.clone());
        spawn(async move {
            let guard = guard;
            while let Some(devices) = guard.0.channel.next().await {
                if guard.0.cancelled.load(Ordering::Acquire) {
                    break;
                }
                deliver(devices);
            }
        });
    }
}

struct TaskCancelGuard(Arc<EngineSubscriptionHandle>);

impl Drop for TaskCancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Active thread-local subscription to [`Camera`] or `CameraSession` notifications.
///
/// Inside an NSH engine, notifications are marshaled automatically to the engine thread so
/// callbacks may capture `!Send` NSH signals. Outside an NSH engine, same-thread notifications run
/// immediately while notifications emitted on other threads are buffered in FIFO order until
/// [`CameraSubscription::drain`] is called on the subscribing thread.
///
/// Dropping this handle or calling [`CameraSubscription::unsubscribe`] stops delivery immediately,
/// including for events emitted from other threads.
#[must_use = "dropping a CameraSubscription immediately unsubscribes"]
pub struct CameraSubscription {
    cancel: Option<Box<dyn FnOnce()>>,
    drain: Option<Box<dyn Fn() -> usize>>,
    _not_send: PhantomData<Rc<()>>,
}

impl CameraSubscription {
    pub(crate) fn new(cancel: impl FnOnce() + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
            drain: None,
            _not_send: PhantomData,
        }
    }

    pub(crate) fn with_drain(
        cancel: impl FnOnce() + 'static,
        drain: impl Fn() -> usize + 'static,
    ) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
            drain: Some(Box::new(drain)),
            _not_send: PhantomData,
        }
    }

    pub(crate) fn inert() -> Self {
        Self {
            cancel: None,
            drain: None,
            _not_send: PhantomData,
        }
    }

    /// Delivers any cross-thread notifications buffered for this subscription on the subscribing
    /// thread in FIFO order, returning how many events were delivered.
    ///
    /// Inside an NSH engine, notifications are delivered automatically on the engine thread and
    /// this method returns `0`.
    pub fn drain(&self) -> usize {
        if self.cancel.is_none() {
            return 0;
        }
        self.drain.as_ref().map_or(0, |drain| drain())
    }

    /// Stops receiving notifications immediately.
    pub fn unsubscribe(mut self) {
        self.drain = None;
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

impl Drop for CameraSubscription {
    fn drop(&mut self) {
        self.drain = None;
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

impl fmt::Debug for CameraSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CameraSubscription")
            .field("active", &self.cancel.is_some())
            .finish()
    }
}

/// Active thread-safe subscription to [`Camera`] or `CameraSession` notifications.
///
/// Returned by [`Camera::on_devices_change_sync`] and the `CameraSession::on_*_sync` methods for
/// standalone Rust callers outside an NSH engine. Callbacks run directly on the emitting or
/// backend thread, serialized in order per subscription so concurrent emissions never overlap.
///
/// Dropping this handle or calling [`EventSubscription::unsubscribe`] from any thread stops
/// subsequent notifications immediately and waits for any in-flight callback on another thread to
/// return.
#[must_use = "dropping an EventSubscription immediately unsubscribes"]
pub struct EventSubscription {
    cancel: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl EventSubscription {
    pub(crate) fn new(cancel: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
        }
    }

    pub(crate) fn inert() -> Self {
        Self { cancel: None }
    }

    /// Stops receiving notifications immediately from any thread.
    pub fn unsubscribe(mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

impl Drop for EventSubscription {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

impl fmt::Debug for EventSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventSubscription")
            .field("active", &self.cancel.is_some())
            .finish()
    }
}

/// The camera subsystem entry point for availability, device discovery, hotplug observation, and authorization.
pub struct Camera;

impl Camera {
    /// Resolves with whether live camera capture is available on the current platform.
    ///
    /// Resolves `false` without panicking on unsupported targets (Web, GPUI, TUI, and
    /// headless runs without an active fake camera).
    pub async fn available() -> bool {
        active_backend().available().await
    }

    /// Resolves with all currently available camera devices and their capabilities and formats.
    ///
    /// Resolves with an empty list on unsupported targets or when no camera backend is active.
    pub async fn devices() -> Vec<CameraDevice> {
        active_backend().devices().await
    }

    /// Subscribes a thread-local `listener` to camera hotplug connect/disconnect updates.
    ///
    /// When called inside an NSH engine, notifications are delivered automatically on the engine
    /// thread so listeners can safely update NSH signals. Outside an NSH engine, events emitted on
    /// the subscribing thread run immediately while events emitted on other threads are buffered
    /// in FIFO order until the caller invokes [`CameraSubscription::drain`] on the subscribing
    /// thread. For immediate push delivery on backend threads without driving delivery manually,
    /// use [`Camera::on_devices_change_sync`].
    ///
    /// Dropping the returned [`CameraSubscription`] or calling [`CameraSubscription::unsubscribe`]
    /// stops delivery immediately.
    pub fn on_devices_change(listener: impl Fn(Vec<CameraDevice>) + 'static) -> CameraSubscription {
        if !is_surface_supported() {
            return CameraSubscription::inert();
        }
        if engine_id().is_some() {
            let handle = Arc::new(EngineSubscriptionHandle::new());
            handle.attach_and_spawn(listener);
            return CameraSubscription::new(move || handle.cancel());
        }
        let id = NEXT_DIRECT_ID.fetch_add(1, Ordering::Relaxed);
        let owner_thread = std::thread::current().id();
        let queue = Arc::new(LocalEventQueue::new());
        DIRECT_LISTENERS.with(|listeners| {
            listeners
                .borrow_mut()
                .insert(id, LocalDirectEntry::new(listener));
        });
        let observer_queue = queue.clone();
        let backend_subscription = active_backend().subscribe_devices(Arc::new(move |devices| {
            observer_queue.push(devices);
            if std::thread::current().id() == owner_thread {
                let _ = drain_local_queue(&DIRECT_LISTENERS, id, &observer_queue);
            }
        }));
        let drain_queue = queue.clone();
        CameraSubscription::with_drain(
            move || {
                queue.cancel();
                backend_subscription.cancel();
                DIRECT_LISTENERS.with(|listeners| {
                    listeners.borrow_mut().remove(&id);
                });
            },
            move || drain_local_queue(&DIRECT_LISTENERS, id, &drain_queue),
        )
    }

    /// Subscribes a thread-safe `listener` to camera hotplug connect/disconnect updates.
    ///
    /// `listener` runs directly on whichever backend or caller thread publishes the device list,
    /// serialized per subscription in FIFO order so standalone Rust callers outside an NSH engine
    /// receive hotplug updates immediately without polling or calling `drain`.
    ///
    /// Dropping the returned [`EventSubscription`] or calling [`EventSubscription::unsubscribe`]
    /// from any thread stops subsequent notifications immediately.
    pub fn on_devices_change_sync(
        listener: impl Fn(Vec<CameraDevice>) + Send + Sync + 'static,
    ) -> EventSubscription {
        if !is_surface_supported() {
            return EventSubscription::inert();
        }
        let delivery = Arc::new(SyncDelivery::new(listener));
        let observer_delivery = delivery.clone();
        let backend_subscription = active_backend().subscribe_devices(Arc::new(move |devices| {
            observer_delivery.emit(devices);
        }));
        EventSubscription::new(move || {
            backend_subscription.cancel();
            delivery.cancel();
        })
    }

    /// Resolves with the current camera authorization state without prompting the user.
    ///
    /// Reading authorization never triggers an operating system permission dialog.
    pub async fn authorization() -> Authorization {
        active_backend().authorization().await
    }

    /// Explicitly requests camera authorization from the operating system.
    ///
    /// When the current state is `notDetermined`, prompts and resolves with the resulting state;
    /// terminal states resolve unchanged.
    pub async fn request_authorization() -> Authorization {
        active_backend().request_authorization().await
    }
}

#[derive(Default)]
struct JsDeviceSubscriptions {
    next_id: Cell<u64>,
    active: RefCell<Vec<(u64, CancelCallback)>>,
}

impl Local for JsDeviceSubscriptions {
    fn close(&self) {
        let active = std::mem::take(&mut *self.active.borrow_mut());
        for (_, cancel) in active {
            cancel();
        }
    }
}

/// The camera subsystem entry point for availability, device discovery, hotplug observation, and authorization.
#[module]
pub struct CameraJs;

#[module(name = "Camera")]
impl CameraJs {
    /// Resolves with whether live camera capture is available on the current platform.
    pub async fn available() -> bool {
        Camera::available().await
    }

    /// Resolves with all currently available camera devices and their capabilities and formats.
    pub async fn devices() -> Vec<CameraDevice> {
        Camera::devices().await
    }

    /// Subscribes `listener` to camera hotplug connect/disconnect updates and returns an unsubscribe function.
    pub fn on_devices_change(
        #[args(devices)] listener: Callback<Vec<CameraDevice>>,
        sys: System,
        cx: CallCx<'_>,
    ) -> Stop {
        let subscriptions = sys.locals.get::<JsDeviceSubscriptions>();
        let id = subscriptions.next_id.get();
        subscriptions.next_id.set(id.wrapping_add(1));

        let handle = Arc::new(EngineSubscriptionHandle::new());
        let cancel_inner: CancelCallback = Rc::new({
            let handle = handle.clone();
            move || handle.cancel()
        });
        subscriptions
            .active
            .borrow_mut()
            .push((id, cancel_inner.clone()));

        let start_handle = handle;
        cx.start(async move {
            start_handle.attach_and_spawn(move |devices| {
                listener.post(devices);
            });
        });

        let weak_subscriptions = Rc::downgrade(&subscriptions);
        Stop::new(move || {
            cancel_inner();
            if let Some(subscriptions) = weak_subscriptions.upgrade() {
                subscriptions
                    .active
                    .borrow_mut()
                    .retain(|(entry_id, _)| *entry_id != id);
            }
        })
    }

    /// Resolves with the current camera authorization state without prompting the user.
    pub async fn authorization() -> Authorization {
        Camera::authorization().await
    }

    /// Explicitly requests camera authorization from the operating system.
    pub async fn request_authorization() -> Authorization {
        Camera::request_authorization().await
    }
}
