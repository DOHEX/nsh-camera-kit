use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nsh_core::element::{CallCx, Callback, Local, Stop, System, engine_id};
use nsh_core::prelude::*;

use crate::backend::{BackendSubscription, active_backend, is_surface_supported};
use crate::channel::EventChannel;
use crate::types::{Authorization, CameraDevice};

type DirectListener = Rc<dyn Fn(Vec<CameraDevice>)>;
type CancelCallback = Rc<dyn Fn()>;

thread_local! {
    static DIRECT_LISTENERS: RefCell<HashMap<u64, DirectListener>> = RefCell::new(HashMap::new());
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
/// callbacks may capture `!Send` NSH signals. Outside an NSH engine, thread-local callbacks run
/// only for events emitted on the subscribing thread; use [`Camera::device_events`] or
/// `CameraSession::events` to receive cross-thread backend notifications.
///
/// Dropping this handle or calling [`CameraSubscription::unsubscribe`] stops delivery immediately.
#[must_use = "dropping a CameraSubscription immediately unsubscribes"]
pub struct CameraSubscription {
    cancel: Option<Box<dyn FnOnce()>>,
    _not_send: PhantomData<Rc<()>>,
}

impl CameraSubscription {
    pub(crate) fn new(cancel: impl FnOnce() + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
            _not_send: PhantomData,
        }
    }

    pub(crate) fn inert() -> Self {
        Self {
            cancel: None,
            _not_send: PhantomData,
        }
    }

    /// Stops receiving notifications immediately.
    pub fn unsubscribe(mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

impl Drop for CameraSubscription {
    fn drop(&mut self) {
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

/// Thread-safe FIFO receiver for cross-thread [`Camera`] or `CameraSession` notifications.
///
/// Returned by [`Camera::device_events`] and `CameraSession::events` for standalone Rust callers
/// and downstream `nshm` worker threads running outside an NSH engine. Events emitted from any
/// backend or caller thread are delivered in order through [`EventReceiver::next`],
/// [`EventReceiver::recv`], [`EventReceiver::recv_timeout`], or [`EventReceiver::try_recv`].
///
/// Dropping this handle or calling [`EventReceiver::unsubscribe`] / [`EventReceiver::close`] from
/// any thread immediately stops subsequent notifications and wakes any waiting reader.
#[must_use = "dropping an EventReceiver immediately unsubscribes"]
pub struct EventReceiver<T> {
    channel: Arc<EventChannel<T>>,
    cancel: Mutex<Option<Box<dyn FnOnce() + Send + Sync>>>,
}

impl<T> EventReceiver<T> {
    pub(crate) fn new(
        channel: Arc<EventChannel<T>>,
        cancel: impl FnOnce() + Send + Sync + 'static,
    ) -> Self {
        Self {
            channel,
            cancel: Mutex::new(Some(Box::new(cancel))),
        }
    }

    pub(crate) fn closed() -> Self {
        let channel = Arc::new(EventChannel::new());
        channel.close();
        Self {
            channel,
            cancel: Mutex::new(None),
        }
    }

    /// Asynchronously awaits the next notification in FIFO order, returning `None` once closed.
    pub async fn next(&self) -> Option<T> {
        self.channel.next().await
    }

    /// Returns the next buffered notification without blocking, or `None` if empty or closed.
    pub fn try_recv(&self) -> Option<T> {
        self.channel.try_recv()
    }

    /// Blocks the current thread until the next notification arrives, returning `None` once closed.
    pub fn recv(&self) -> Option<T> {
        self.channel.recv()
    }

    /// Blocks the current thread up to `timeout` waiting for the next notification, returning
    /// `None` on timeout or once closed.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<T> {
        self.channel.recv_timeout(timeout)
    }

    /// Stops receiving notifications immediately from any thread, clears buffered items, and wakes
    /// any waiting readers.
    pub fn close(&self) {
        self.channel.close();
        if let Some(cancel) = self
            .cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            cancel();
        }
    }

    /// Consumes this receiver and stops receiving notifications immediately from any thread.
    pub fn unsubscribe(self) {
        self.close();
    }
}

impl<T> Drop for EventReceiver<T> {
    fn drop(&mut self) {
        self.close();
    }
}

impl<T> fmt::Debug for EventReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventReceiver")
            .field("active", &!self.channel.is_closed())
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
    /// When called inside an NSH engine, notifications are marshaled automatically to the engine
    /// thread so listeners can safely update `!Send` NSH signals. Outside an NSH engine, only
    /// updates emitted on the subscribing thread invoke `listener`; use [`Camera::device_events`]
    /// to receive cross-thread hotplug notifications.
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
        DIRECT_LISTENERS.with(|listeners| {
            listeners.borrow_mut().insert(id, Rc::new(listener));
        });
        let backend_subscription = active_backend().subscribe_devices(Arc::new(move |devices| {
            if std::thread::current().id() != owner_thread {
                return;
            }
            let callback = DIRECT_LISTENERS.with(|listeners| listeners.borrow().get(&id).cloned());
            if let Some(callback) = callback {
                callback(devices);
            }
        }));
        CameraSubscription::new(move || {
            backend_subscription.cancel();
            DIRECT_LISTENERS.with(|listeners| {
                listeners.borrow_mut().remove(&id);
            });
        })
    }

    /// Opens a thread-safe [`EventReceiver`] stream of camera hotplug connect/disconnect updates.
    ///
    /// Works both inside and outside an NSH engine, delivering device-list snapshots published on
    /// any backend thread in FIFO order via [`EventReceiver::next`], [`EventReceiver::recv`],
    /// [`EventReceiver::recv_timeout`], or [`EventReceiver::try_recv`].
    ///
    /// Dropping the returned [`EventReceiver`] or calling [`EventReceiver::unsubscribe`] /
    /// [`EventReceiver::close`] stops subsequent notifications immediately.
    pub fn device_events() -> EventReceiver<Vec<CameraDevice>> {
        if !is_surface_supported() {
            return EventReceiver::closed();
        }
        let channel = Arc::new(EventChannel::new());
        let observer_channel = channel.clone();
        let backend_subscription = active_backend().subscribe_devices(Arc::new(move |devices| {
            observer_channel.push(devices);
        }));
        EventReceiver::new(channel, move || {
            backend_subscription.cancel();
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
