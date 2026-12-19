use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use nsh_core::element::{CallCx, Callback, Local, Stop, System, engine_id};
use nsh_core::prelude::*;

use crate::backend::{BackendSubscription, active_backend, is_surface_supported};
use crate::types::{Authorization, CameraDevice};

type DirectListener = Rc<dyn Fn(Vec<CameraDevice>)>;

thread_local! {
    static DIRECT_LISTENERS: RefCell<HashMap<u64, DirectListener>> = RefCell::new(HashMap::new());
}

static NEXT_DIRECT_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) struct DeviceChannel {
    state: Mutex<DeviceChannelState>,
}

struct DeviceChannelState {
    queue: VecDeque<Vec<CameraDevice>>,
    closed: bool,
    waker: Option<Waker>,
}

impl DeviceChannel {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(DeviceChannelState {
                queue: VecDeque::new(),
                closed: false,
                waker: None,
            }),
        }
    }

    pub(crate) fn push(&self, devices: Vec<CameraDevice>) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return;
            }
            state.queue.push_back(devices);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) fn close(&self) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            state.queue.clear();
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) async fn next(&self) -> Option<Vec<CameraDevice>> {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(devices) = state.queue.pop_front() {
                return Poll::Ready(Some(devices));
            }
            if state.closed {
                return Poll::Ready(None);
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

struct TaskCancelGuard {
    backend_subscription: Arc<BackendSubscription>,
    channel: Arc<DeviceChannel>,
}

impl Drop for TaskCancelGuard {
    fn drop(&mut self) {
        self.backend_subscription.cancel();
        self.channel.close();
    }
}

/// Active subscription to [`Camera`] device-change notifications.
///
/// Dropping this handle or calling [`CameraSubscription::unsubscribe`] stops delivery immediately.
#[must_use = "dropping a CameraSubscription immediately unsubscribes"]
pub struct CameraSubscription {
    cancel: Option<Box<dyn FnOnce()>>,
    _not_send: PhantomData<Rc<()>>,
}

impl CameraSubscription {
    fn new(cancel: impl FnOnce() + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
            _not_send: PhantomData,
        }
    }

    fn inert() -> Self {
        Self {
            cancel: None,
            _not_send: PhantomData,
        }
    }

    /// Stops receiving device-change notifications immediately.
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

/// The camera subsystem entry point for availability, device discovery, hotplug observation, and authorization.
pub struct Camera;

impl Camera {
    /// Resolves with whether live camera capture is available on the current platform.
    ///
    /// Resolves `false` without panicking on unsupported targets (Web, GPUI, TUI, and
    /// headless runs without an active fake camera).
    pub async fn available() -> bool {
        if !is_surface_supported() {
            return false;
        }
        active_backend().available().await
    }

    /// Resolves with all currently available camera devices and their capabilities and formats.
    ///
    /// Resolves with an empty list on unsupported targets or when no camera backend is active.
    pub async fn devices() -> Vec<CameraDevice> {
        if !is_surface_supported() {
            return Vec::new();
        }
        active_backend().devices().await
    }

    /// Subscribes `listener` to camera hotplug connect/disconnect updates.
    ///
    /// When called inside an NSH engine, notifications are delivered on the engine thread so
    /// listeners can safely update NSH signals. Dropping the returned [`CameraSubscription`] or
    /// calling [`CameraSubscription::unsubscribe`] stops delivery immediately.
    pub fn on_devices_change(listener: impl Fn(Vec<CameraDevice>) + 'static) -> CameraSubscription {
        if !is_surface_supported() {
            return CameraSubscription::inert();
        }
        let backend = active_backend();
        if engine_id().is_some() {
            let channel = Arc::new(DeviceChannel::new());
            let tx = channel.clone();
            let backend_subscription =
                Arc::new(backend.subscribe_devices(Arc::new(move |devices| {
                    tx.push(devices);
                })));
            let task_guard = TaskCancelGuard {
                backend_subscription: backend_subscription.clone(),
                channel: channel.clone(),
            };
            let task = spawn(async move {
                let _guard = task_guard;
                while let Some(devices) = _guard.channel.next().await {
                    listener(devices);
                }
            });
            CameraSubscription::new(move || {
                backend_subscription.cancel();
                channel.close();
                task.cancel();
            })
        } else {
            let id = NEXT_DIRECT_ID.fetch_add(1, Ordering::Relaxed);
            let owner_thread = std::thread::current().id();
            DIRECT_LISTENERS.with(|listeners| {
                listeners.borrow_mut().insert(id, Rc::new(listener));
            });
            let backend_subscription = backend.subscribe_devices(Arc::new(move |devices| {
                if std::thread::current().id() != owner_thread {
                    return;
                }
                let callback =
                    DIRECT_LISTENERS.with(|listeners| listeners.borrow().get(&id).cloned());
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
    }

    /// Resolves with the current camera authorization state without prompting the user.
    ///
    /// Reading authorization never triggers an operating system permission dialog.
    pub async fn authorization() -> Authorization {
        if !is_surface_supported() {
            return Authorization::Unavailable;
        }
        active_backend().authorization().await
    }

    /// Explicitly requests camera authorization from the operating system.
    ///
    /// When the current state is `notDetermined`, prompts and resolves with the resulting state;
    /// terminal states resolve unchanged.
    pub async fn request_authorization() -> Authorization {
        if !is_surface_supported() {
            return Authorization::Unavailable;
        }
        active_backend().request_authorization().await
    }
}

type CancelCallback = Rc<dyn Fn()>;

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

        let cancelled = Arc::new(AtomicBool::new(false));
        let channel = Arc::new(DeviceChannel::new());
        let backend_slot: Arc<Mutex<Option<BackendSubscription>>> = Arc::new(Mutex::new(None));

        let cancel_inner: Rc<dyn Fn()> = Rc::new({
            let cancelled = cancelled.clone();
            let channel = channel.clone();
            let backend_slot = backend_slot.clone();
            move || {
                cancelled.store(true, Ordering::Release);
                let subscription = backend_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(subscription) = subscription {
                    subscription.cancel();
                }
                channel.close();
            }
        });
        subscriptions
            .active
            .borrow_mut()
            .push((id, cancel_inner.clone()));

        let cancelled_start = cancelled.clone();
        let channel_start = channel.clone();
        let backend_slot_start = backend_slot.clone();
        cx.start(async move {
            if !is_surface_supported() || cancelled_start.load(Ordering::Acquire) {
                return;
            }
            let tx = channel_start.clone();
            let subscription = active_backend().subscribe_devices(Arc::new(move |devices| {
                tx.push(devices);
            }));
            {
                let mut slot = backend_slot_start
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if cancelled_start.load(Ordering::Acquire) {
                    subscription.cancel();
                    return;
                }
                *slot = Some(subscription);
            }
            let cancelled_loop = cancelled_start;
            let channel_loop = channel_start;
            spawn(async move {
                while let Some(devices) = channel_loop.next().await {
                    if cancelled_loop.load(Ordering::Acquire) {
                        break;
                    }
                    listener.post(devices);
                }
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
