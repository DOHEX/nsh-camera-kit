use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::task::{Poll, Waker};
use std::thread::LocalKey;

pub(crate) struct EventChannel<T> {
    state: Mutex<EventChannelState<T>>,
}

struct EventChannelState<T> {
    queue: VecDeque<T>,
    closed: bool,
    waker: Option<Waker>,
}

impl<T> EventChannel<T> {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(EventChannelState {
                queue: VecDeque::new(),
                closed: false,
                waker: None,
            }),
        }
    }

    pub(crate) fn push(&self, item: T) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return;
            }
            state.queue.push_back(item);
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

    pub(crate) async fn next(&self) -> Option<T> {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(item) = state.queue.pop_front() {
                return Poll::Ready(Some(item));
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

pub(crate) struct StopFlag {
    state: Mutex<(bool, Option<Waker>)>,
}

impl StopFlag {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new((false, None)),
        }
    }

    pub(crate) fn notify(&self) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.0 = true;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) async fn wait(&self) {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.0 {
                return Poll::Ready(());
            }
            state.1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

pub(crate) struct OneShot<T> {
    state: Mutex<(Option<T>, Option<Waker>)>,
}

impl<T> OneShot<T> {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new((None, None)),
        }
    }

    pub(crate) fn resolve(&self, value: T) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.0.is_some() {
                return;
            }
            state.0 = Some(value);
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) async fn wait(&self) -> T {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(value) = state.0.take() {
                return Poll::Ready(value);
            }
            state.1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

thread_local! {
    static ACTIVE_SYNC_DELIVERIES: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

struct ActiveDeliveryGuard(usize);

impl ActiveDeliveryGuard {
    fn enter(token: usize) -> Self {
        ACTIVE_SYNC_DELIVERIES.with(|stack| stack.borrow_mut().push(token));
        Self(token)
    }
}

impl Drop for ActiveDeliveryGuard {
    fn drop(&mut self) {
        ACTIVE_SYNC_DELIVERIES.with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(pos) = stack.iter().rposition(|&entry| entry == self.0) {
                stack.remove(pos);
            }
        });
    }
}

struct SyncDeliveryState<T> {
    queue: VecDeque<T>,
    delivering: bool,
    cancelled: bool,
}

pub(crate) struct SyncDelivery<T> {
    state: Mutex<SyncDeliveryState<T>>,
    idle: Condvar,
    listener: Box<dyn Fn(T) + Send + Sync>,
}

impl<T> SyncDelivery<T> {
    pub(crate) fn new(listener: impl Fn(T) + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::new(SyncDeliveryState {
                queue: VecDeque::new(),
                delivering: false,
                cancelled: false,
            }),
            idle: Condvar::new(),
            listener: Box::new(listener),
        }
    }

    fn token(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    pub(crate) fn emit(&self, item: T) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.cancelled {
                return;
            }
            state.queue.push_back(item);
            if state.delivering {
                return;
            }
            state.delivering = true;
        }
        let _active = ActiveDeliveryGuard::enter(self.token());
        loop {
            let next = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.cancelled {
                    state.queue.clear();
                    state.delivering = false;
                    self.idle.notify_all();
                    return;
                }
                match state.queue.pop_front() {
                    Some(item) => item,
                    None => {
                        state.delivering = false;
                        self.idle.notify_all();
                        return;
                    }
                }
            };
            (self.listener)(next);
        }
    }

    pub(crate) fn cancel(&self) {
        let token = self.token();
        let is_reentrant = ACTIVE_SYNC_DELIVERIES.with(|stack| stack.borrow().contains(&token));
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.cancelled = true;
        state.queue.clear();
        if !is_reentrant {
            while state.delivering {
                state = self
                    .idle
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }
}

pub(crate) struct LocalDirectEntry<T> {
    listener: Rc<dyn Fn(T)>,
    draining: Cell<bool>,
}

impl<T> LocalDirectEntry<T> {
    pub(crate) fn new(listener: impl Fn(T) + 'static) -> Self {
        Self {
            listener: Rc::new(listener),
            draining: Cell::new(false),
        }
    }
}

pub(crate) fn drain_local_queue<T: 'static>(
    table: &'static LocalKey<RefCell<HashMap<u64, LocalDirectEntry<T>>>>,
    id: u64,
    queue: &LocalEventQueue<T>,
) -> usize {
    let mut delivered = 0;
    loop {
        if queue.is_cancelled() {
            break;
        }
        let started = table.with(|listeners| {
            let listeners = listeners.borrow();
            let entry = listeners.get(&id)?;
            if entry.draining.get() {
                return None;
            }
            entry.draining.set(true);
            Some(entry.listener.clone())
        });
        let Some(callback) = started else {
            break;
        };
        let next = queue.pop();
        if let Some(item) = next {
            callback(item);
            delivered += 1;
            table.with(|listeners| {
                if let Some(entry) = listeners.borrow().get(&id) {
                    entry.draining.set(false);
                }
            });
        } else {
            table.with(|listeners| {
                if let Some(entry) = listeners.borrow().get(&id) {
                    entry.draining.set(false);
                }
            });
            break;
        }
    }
    delivered
}

pub(crate) struct LocalEventQueue<T> {
    cancelled: AtomicBool,
    queue: Mutex<VecDeque<T>>,
}

impl<T> LocalEventQueue<T> {
    pub(crate) fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    pub(crate) fn push(&self, item: T) {
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        queue.push_back(item);
    }

    pub(crate) fn pop(&self) -> Option<T> {
        if self.cancelled.load(Ordering::Acquire) {
            return None;
        }
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}
