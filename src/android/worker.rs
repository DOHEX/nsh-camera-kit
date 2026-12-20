use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Poll, Waker};
use std::time::Duration;

use crate::backend::BackendFuture;
use crate::error::{CameraError, CameraErrorKind};

type Job = Box<dyn FnOnce() + Send>;

struct Slot<T> {
    value: Option<Option<T>>,
    waker: Option<Waker>,
}

struct Reply<T> {
    slot: Arc<(Mutex<Slot<T>>, Condvar)>,
}

impl<T> Reply<T> {
    fn lock(&self) -> MutexGuard<'_, Slot<T>> {
        self.slot
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        self.settle(None);
    }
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
                        log::error!("nsh-camera-kit: a camera thread job panicked");
                    }
                }
            })
            .map_err(|error| {
                CameraError::new(
                    CameraErrorKind::Io,
                    format!("the camera thread did not start: {error}"),
                )
            })?;
        Ok(Self {
            jobs: Mutex::new(Some(jobs)),
        })
    }

    fn submit<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Arc<(Mutex<Slot<T>>, Condvar)> {
        let slot = Arc::new((
            Mutex::new(Slot {
                value: None,
                waker: None,
            }),
            Condvar::new(),
        ));
        let reply = Reply { slot: slot.clone() };
        let sent = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|jobs| {
                jobs.send(Box::new(move || {
                    let value = job();
                    reply.settle(Some(value));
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
        Box::pin(async move {
            let value = poll_fn(|cx| {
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
            .await;
            value.unwrap_or_else(|| Err(stopped()))
        })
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
