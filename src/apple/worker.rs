use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Poll, Waker};
use std::time::Duration;

use crate::backend::BackendFuture;
use crate::error::{CameraError, CameraErrorKind};

type Job = Box<dyn FnOnce() + Send>;
type SharedSlot<T> = Arc<(Mutex<Slot<T>>, Condvar)>;

struct Slot<T> {
    value: Option<Option<T>>,
    waker: Option<Waker>,
}

pub(crate) struct OneshotSender<T> {
    slot: SharedSlot<T>,
}

impl<T> OneshotSender<T> {
    fn lock(&self) -> MutexGuard<'_, Slot<T>> {
        self.slot
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn send(self, value: T) {
        self.settle(Some(value));
    }

    fn settle(&self, value: Option<T>) {
        let waker = {
            let mut slot = self.lock();
            if slot.value.is_some() {
                return;
            }
            slot.value = Some(value);
            slot.waker.take()
        };
        self.slot.1.notify_all();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Drop for OneshotSender<T> {
    fn drop(&mut self) {
        self.settle(None);
    }
}

fn new_slot<T>() -> SharedSlot<T> {
    Arc::new((
        Mutex::new(Slot {
            value: None,
            waker: None,
        }),
        Condvar::new(),
    ))
}

async fn wait_slot<T>(slot: SharedSlot<T>) -> Option<T> {
    poll_fn(|cx| {
        let mut guard = slot
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(value) = guard.value.take() {
            return Poll::Ready(value);
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    })
    .await
}

pub(crate) fn oneshot<T: Send + 'static>() -> (OneshotSender<T>, BackendFuture<Option<T>>) {
    let slot = new_slot();
    let sender = OneshotSender { slot: slot.clone() };
    (sender, Box::pin(wait_slot(slot)))
}

pub(crate) struct Worker {
    jobs: Mutex<Option<Sender<Job>>>,
}

impl Worker {
    pub(crate) fn spawn(name: &str) -> Result<Self, CameraError> {
        let (jobs, received) = channel::<Job>();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                for job in received {
                    if catch_unwind(AssertUnwindSafe(job)).is_err() {
                        log::error!("nsh-camera-kit: an Apple camera worker job panicked");
                    }
                }
            })
            .map_err(|error| {
                CameraError::new(
                    CameraErrorKind::Io,
                    format!("the Apple camera worker thread did not start: {error}"),
                )
            })?;
        Ok(Self {
            jobs: Mutex::new(Some(jobs)),
        })
    }

    fn submit<T: Send + 'static>(&self, job: impl FnOnce() -> T + Send + 'static) -> SharedSlot<T> {
        let slot = new_slot();
        let sender = OneshotSender { slot: slot.clone() };
        let sent = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|jobs| {
                jobs.send(Box::new(move || {
                    let value = job();
                    sender.settle(Some(value));
                }))
            });
        drop(sent);
        slot
    }

    pub(crate) fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, CameraError> + Send + 'static,
    ) -> BackendFuture<Result<T, CameraError>> {
        let slot = self.submit(job);
        Box::pin(async move { wait_slot(slot).await.unwrap_or_else(|| Err(stopped())) })
    }

    pub(crate) fn run_blocking<T: Send + 'static>(
        &self,
        timeout: Duration,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let slot = self.submit(job);
        let guard = slot
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut guard, _) = slot
            .1
            .wait_timeout_while(guard, timeout, |slot| slot.value.is_none())
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.value.take().flatten()
    }

    pub(crate) fn post(&self, job: impl FnOnce() + Send + 'static) {
        drop(self.submit(job));
    }

    pub(crate) fn close(&self) {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

fn stopped() -> CameraError {
    CameraError::new(CameraErrorKind::Io, "the camera capture has stopped")
}
