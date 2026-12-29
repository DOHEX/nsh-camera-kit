use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use crate::backend::BackendFuture;
use crate::error::{CameraError, CameraErrorKind};

type Job = Box<dyn FnOnce() + Send>;

struct SlotState<T> {
    settled: bool,
    value: Option<T>,
    waker: Option<Waker>,
}

pub(crate) struct SettleSlot<T> {
    state: Mutex<SlotState<T>>,
}

impl<T> SettleSlot<T> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SlotState {
                settled: false,
                value: None,
                waker: None,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, SlotState<T>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn resolve(&self, value: T) -> bool {
        let waker = {
            let mut state = self.lock();
            if state.settled {
                return false;
            }
            state.settled = true;
            state.value = Some(value);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    pub(crate) fn poll_wait(&self, cx: &mut Context<'_>) -> Poll<T> {
        let mut state = self.lock();
        if let Some(value) = state.value.take() {
            return Poll::Ready(value);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    pub(crate) fn try_take(&self) -> Option<T> {
        self.lock().value.take()
    }

    pub(crate) async fn wait(&self) -> T {
        poll_fn(|cx| self.poll_wait(cx)).await
    }
}

struct StopCompletionState {
    done: bool,
    next_waiter_id: u64,
    wakers: Vec<(u64, Waker)>,
}

pub(crate) struct StopCompletion {
    state: Mutex<StopCompletionState>,
    notified: Condvar,
}

impl StopCompletion {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(StopCompletionState {
                done: false,
                next_waiter_id: 1,
                wakers: Vec::new(),
            }),
            notified: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, StopCompletionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn complete(&self) {
        let wakers = {
            let mut state = self.lock();
            if state.done {
                return;
            }
            state.done = true;
            self.notified.notify_all();
            std::mem::take(&mut state.wakers)
        };
        for (_, waker) in wakers {
            waker.wake();
        }
    }

    pub(crate) fn wait_sync(&self) {
        let mut state = self.lock();
        while !state.done {
            state = self
                .notified
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub(crate) fn wait_async(self: Arc<Self>) -> BackendFuture<Result<(), CameraError>> {
        Box::pin(StopCompletionFuture {
            completion: self,
            waiter_id: None,
        })
    }
}

struct StopCompletionFuture {
    completion: Arc<StopCompletion>,
    waiter_id: Option<u64>,
}

impl Future for StopCompletionFuture {
    type Output = Result<(), CameraError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut state = this.completion.lock();
        if state.done {
            this.waiter_id = None;
            return Poll::Ready(Ok(()));
        }
        let id = *this.waiter_id.get_or_insert_with(|| {
            let id = state.next_waiter_id;
            state.next_waiter_id = id.wrapping_add(1);
            id
        });
        if let Some((_, existing)) = state
            .wakers
            .iter_mut()
            .find(|(entry_id, _)| *entry_id == id)
        {
            if !existing.will_wake(cx.waker()) {
                existing.clone_from(cx.waker());
            }
        } else {
            state.wakers.push((id, cx.waker().clone()));
        }
        Poll::Pending
    }
}

impl Drop for StopCompletionFuture {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take() {
            let mut state = self.completion.lock();
            state.wakers.retain(|(entry_id, _)| *entry_id != id);
        }
    }
}

struct OptionReply<T> {
    slot: Arc<SettleSlot<Option<T>>>,
}

impl<T> OptionReply<T> {
    fn send(self, value: T) {
        self.slot.resolve(Some(value));
    }
}

impl<T> Drop for OptionReply<T> {
    fn drop(&mut self) {
        self.slot.resolve(None);
    }
}

pub(crate) struct LinuxWorker {
    jobs: Mutex<Option<Sender<Job>>>,
}

impl LinuxWorker {
    pub(crate) fn spawn(name: &str) -> Result<Self, CameraError> {
        let (jobs, received) = channel::<Job>();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                for job in received {
                    if catch_unwind(AssertUnwindSafe(job)).is_err() {
                        #[cfg(target_os = "linux")]
                        log::error!("nsh-camera-kit: a Linux camera worker job panicked");
                    }
                }
            })
            .map_err(|error| {
                CameraError::new(
                    CameraErrorKind::Io,
                    format!("the Linux camera worker thread did not start: {error}"),
                )
            })?;
        Ok(Self {
            jobs: Mutex::new(Some(jobs)),
        })
    }

    pub(crate) fn post(&self, job: impl FnOnce() + Send + 'static) -> bool {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|jobs| jobs.send(Box::new(job)).is_ok())
    }

    pub(crate) fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> BackendFuture<Option<T>> {
        let slot = SettleSlot::new();
        let reply = OptionReply { slot: slot.clone() };
        let _ = self.post(move || {
            let value = job();
            reply.send(value);
        });
        Box::pin(async move { slot.wait().await })
    }

    pub(crate) fn close(&self) {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

impl Drop for LinuxWorker {
    fn drop(&mut self) {
        self.close();
    }
}
