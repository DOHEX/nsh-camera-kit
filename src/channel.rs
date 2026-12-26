use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Condvar, Mutex};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

pub(crate) struct EventChannel<T> {
    state: Mutex<EventChannelState<T>>,
    notified: Condvar,
}

struct EventChannelState<T> {
    queue: VecDeque<T>,
    closed: bool,
    wakers: Vec<Waker>,
}

fn register_waker(wakers: &mut Vec<Waker>, waker: &Waker) {
    if !wakers.iter().any(|existing| existing.will_wake(waker)) {
        wakers.push(waker.clone());
    }
}

impl<T> EventChannel<T> {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(EventChannelState {
                queue: VecDeque::new(),
                closed: false,
                wakers: Vec::new(),
            }),
            notified: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, item: T) {
        let wakers = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return;
            }
            state.queue.push_back(item);
            self.notified.notify_one();
            std::mem::take(&mut state.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    pub(crate) fn close(&self) {
        let wakers = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            state.queue.clear();
            self.notified.notify_all();
            std::mem::take(&mut state.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }

    pub(crate) fn try_recv(&self) -> Option<T> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return None;
        }
        state.queue.pop_front()
    }

    pub(crate) fn recv(&self) -> Option<T> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if state.closed {
                return None;
            }
            if let Some(item) = state.queue.pop_front() {
                return Some(item);
            }
            state = self
                .notified
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if state.closed {
                return None;
            }
            if let Some(item) = state.queue.pop_front() {
                return Some(item);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next_state, wait_result) = self
                .notified
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
            if wait_result.timed_out() {
                if state.closed {
                    return None;
                }
                return state.queue.pop_front();
            }
        }
    }

    pub(crate) async fn next(&self) -> Option<T> {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return Poll::Ready(None);
            }
            if let Some(item) = state.queue.pop_front() {
                return Poll::Ready(Some(item));
            }
            register_waker(&mut state.wakers, cx.waker());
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

    pub(crate) fn poll_wait(&self, cx: &mut std::task::Context<'_>) -> Poll<T> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(value) = state.0.take() {
            return Poll::Ready(value);
        }
        state.1 = Some(cx.waker().clone());
        Poll::Pending
    }

    pub(crate) fn try_take(&self) -> Option<T> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0
            .take()
    }

    pub(crate) async fn wait(&self) -> T {
        poll_fn(|cx| self.poll_wait(cx)).await
    }
}
