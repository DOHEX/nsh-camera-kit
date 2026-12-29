use std::cell::RefCell;
use std::future::{Future, ready};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::task::{Context, Poll};

use super::preview_registry::{self, CaptureId, PreviewFrame, PreviewPixelFormat};
use super::worker::{LinuxWorker, SettleSlot, StopCompletion};
use crate::backend::{
    AttachedPreviews, BackendFuture, BackendId, BackendSessionEvent, BackendSubscription,
    CameraBackend, CaptureHandle, CaptureStartRequest, DevicesObserver, FrameSink,
    PreferredPixelFormat, PreviewViewId, SessionEventObserver,
};
use crate::error::{CameraError, CameraErrorKind};
use crate::frame::{Frame, PixelFormat, PixelFormatKind, Rotation};
use crate::types::{
    Authorization, CameraDevice, CameraFormat, ExposureMode, FocusMode, NormalizedPoint,
    StabilizationMode, TorchMode,
};

#[cfg(target_os = "linux")]
pub(crate) const LINUX_BACKEND_ID: BackendId = BackendId::new(3);

static NEXT_CAPTURE_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) type StreamFrameCallback = Arc<dyn Fn(&Frame<'_>) + Send + Sync>;

#[derive(Debug, Clone)]
pub(crate) struct LinuxStreamRequest {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) device_id: String,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) format: CameraFormat,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fps: f64,
    pub(crate) preferred_pixel_format: Option<PixelFormatKind>,
}

pub(crate) struct LinuxStreamCallbacks {
    pub(crate) on_frame: StreamFrameCallback,
    pub(crate) on_error: Arc<dyn Fn(CameraError) + Send + Sync>,
}

pub(crate) trait LinuxCaptureStream: Send + Sync {
    fn reconfigure(&self, format: CameraFormat, fps: f64) -> Result<(), CameraError>;
    fn set_preferred_pixel_format(&self, preferred: Option<PixelFormatKind>);
    fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError>;
    fn set_torch(&self, mode: TorchMode) -> Result<(), CameraError>;
    fn set_torch_level(&self, _level: f64) -> Result<f64, CameraError> {
        Err(CameraError::new(
            CameraErrorKind::Unsupported,
            "active camera device does not support variable torch level",
        ))
    }
    fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError>;
    fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError>;
    fn focus_at(&self, _point: NormalizedPoint) -> Result<(), CameraError> {
        Err(CameraError::new(
            CameraErrorKind::Unsupported,
            "active camera device does not support point-of-interest focus",
        ))
    }
    fn expose_at(&self, _point: NormalizedPoint) -> Result<(), CameraError> {
        Err(CameraError::new(
            CameraErrorKind::Unsupported,
            "active camera device does not support point-of-interest exposure",
        ))
    }
    fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError>;
    fn stop(&self);
}

pub(crate) trait LinuxCaptureProvider: Send + Sync {
    fn available(&self) -> bool {
        !self.devices().is_empty() || self.authorization() == Authorization::Denied
    }
    fn devices(&self) -> Vec<CameraDevice>;
    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription;
    fn authorization(&self) -> Authorization;
    fn request_authorization(&self) -> BackendFuture<Authorization>;
    fn open_stream(
        &self,
        request: LinuxStreamRequest,
        callbacks: LinuxStreamCallbacks,
    ) -> Result<Box<dyn LinuxCaptureStream>, CameraError>;
}

pub(crate) struct LinuxBackend {
    backend_id: BackendId,
    provider: Arc<dyn LinuxCaptureProvider>,
    query_worker: OnceLock<Option<LinuxWorker>>,
}

impl LinuxBackend {
    pub(crate) fn with_provider(
        backend_id: BackendId,
        provider: Arc<dyn LinuxCaptureProvider>,
    ) -> Arc<dyn CameraBackend> {
        Arc::new(Self {
            backend_id,
            provider,
            query_worker: OnceLock::new(),
        })
    }

    fn query_worker(&self) -> Option<&LinuxWorker> {
        self.query_worker
            .get_or_init(|| match LinuxWorker::spawn("nsh-camera-kit-linux-query") {
                Ok(worker) => Some(worker),
                Err(error) => {
                    #[cfg(target_os = "linux")]
                    log::error!("nsh-camera-kit: {error}");
                    #[cfg(not(target_os = "linux"))]
                    let _ = error;
                    None
                }
            })
            .as_ref()
    }

    fn run_query<T: Send + 'static>(
        &self,
        fallback: T,
        job: impl FnOnce(Arc<dyn LinuxCaptureProvider>) -> T + Send + 'static,
    ) -> BackendFuture<T> {
        let provider = self.provider.clone();
        let Some(worker) = self.query_worker() else {
            return Box::pin(ready(fallback));
        };
        let pending = worker.run(move || job(provider));
        Box::pin(async move { pending.await.unwrap_or(fallback) })
    }
}

impl CameraBackend for LinuxBackend {
    fn backend_id(&self) -> BackendId {
        self.backend_id
    }

    fn available(&self) -> BackendFuture<bool> {
        self.run_query(false, |provider| provider.available())
    }

    fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
        self.run_query(Vec::new(), |provider| provider.devices())
    }

    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
        self.provider.subscribe_devices(observer)
    }

    fn authorization(&self) -> BackendFuture<Authorization> {
        self.run_query(Authorization::Unavailable, |provider| {
            provider.authorization()
        })
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        let provider = self.provider.clone();
        let Some(worker) = self.query_worker() else {
            return Box::pin(ready(Authorization::Unavailable));
        };
        let pending = worker.run(move || provider.request_authorization());
        Box::pin(async move {
            match pending.await {
                Some(future) => future.await,
                None => Authorization::Unavailable,
            }
        })
    }

    fn start_capture(
        &self,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        LinuxCaptureHandle::start(self.provider.clone(), request, observer, frames)
    }
}

thread_local! {
    static ACTIVE_CAPTURE_CALLBACKS: RefCell<Vec<CaptureId>> = const { RefCell::new(Vec::new()) };
}

struct ActiveCallbackGuard(CaptureId);

impl ActiveCallbackGuard {
    fn enter(capture_id: CaptureId) -> Self {
        ACTIVE_CAPTURE_CALLBACKS.with(|active| active.borrow_mut().push(capture_id));
        Self(capture_id)
    }
}

impl Drop for ActiveCallbackGuard {
    fn drop(&mut self) {
        ACTIVE_CAPTURE_CALLBACKS.with(|active| {
            let mut active = active.borrow_mut();
            if let Some(pos) = active.iter().rposition(|id| *id == self.0) {
                active.remove(pos);
            }
        });
    }
}

fn is_in_capture_callback(capture_id: CaptureId) -> bool {
    ACTIVE_CAPTURE_CALLBACKS.with(|active| active.borrow().contains(&capture_id))
}

type PendingWaiter = (u64, Box<dyn FnOnce(CameraError) + Send>);

enum StopState {
    NotStarted,
    InProgress(Arc<StopCompletion>),
    Done,
}

enum StopAction {
    RunNow {
        stream: Arc<dyn LinuxCaptureStream>,
        completion: Arc<StopCompletion>,
    },
    WaitExisting(Arc<StopCompletion>),
    AlreadyDone,
}

struct CaptureState {
    stream: Option<Arc<dyn LinuxCaptureStream>>,
    stopped: bool,
    terminal_error: Option<CameraError>,
    stop_state: StopState,
    next_waiter_id: u64,
    pending_waiters: Vec<PendingWaiter>,
}

impl CaptureState {
    fn new() -> Self {
        Self {
            stream: None,
            stopped: false,
            terminal_error: None,
            stop_state: StopState::NotStarted,
            next_waiter_id: 1,
            pending_waiters: Vec::new(),
        }
    }

    fn terminal_error(&self) -> CameraError {
        self.terminal_error.clone().unwrap_or_else(stopped_error)
    }

    fn register_waiter(&mut self, settle: impl FnOnce(CameraError) + Send + 'static) -> u64 {
        let id = self.next_waiter_id;
        self.next_waiter_id = id.wrapping_add(1);
        self.pending_waiters.push((id, Box::new(settle)));
        id
    }

    fn remove_waiter(&mut self, waiter_id: u64) {
        self.pending_waiters.retain(|(id, _)| *id != waiter_id);
    }
}

struct CaptureShared {
    capture_id: CaptureId,
    paused: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    previews: Arc<AttachedPreviews>,
    observer: SessionEventObserver,
    op_worker: LinuxWorker,
    preview_sync_lock: Mutex<()>,
    state: Mutex<CaptureState>,
}

impl CaptureShared {
    fn lock(&self) -> MutexGuard<'_, CaptureState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_preview_sync(&self) -> MutexGuard<'_, ()> {
        self.preview_sync_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn terminal_error(&self) -> CameraError {
        self.lock().terminal_error()
    }

    fn clear_previews(&self) {
        let _guard = self.lock_preview_sync();
        preview_registry::sync_capture_views(self.capture_id, &[], false);
    }

    fn sync_previews(&self) {
        let _guard = self.lock_preview_sync();
        if self.stopped.load(Ordering::Acquire) {
            preview_registry::sync_capture_views(self.capture_id, &[], false);
            return;
        }
        let view_ids: Vec<PreviewViewId> = self
            .previews
            .snapshot()
            .into_iter()
            .map(|entry| entry.view_id)
            .collect();
        preview_registry::sync_capture_views(self.capture_id, &view_ids, true);
    }

    fn finish_termination(&self, waiters: Vec<PendingWaiter>, terminal: CameraError) {
        self.op_worker.close();
        self.clear_previews();
        for (_, settle) in waiters {
            settle(terminal.clone());
        }
    }

    fn cancel_before_open(&self, reason: CameraError) {
        let (waiters, terminal) = {
            let mut state = self.lock();
            if state.stream.is_some() {
                return;
            }
            self.stopped.store(true, Ordering::Release);
            state.stopped = true;
            if state.terminal_error.is_none() {
                state.terminal_error = Some(reason);
            }
            (
                std::mem::take(&mut state.pending_waiters),
                state.terminal_error(),
            )
        };
        self.finish_termination(waiters, terminal);
    }

    fn handle_stream_error(&self, error: CameraError) {
        let (waiters, should_emit) = {
            let mut state = self.lock();
            if state.stopped {
                (Vec::new(), false)
            } else {
                self.stopped.store(true, Ordering::Release);
                state.stopped = true;
                state.terminal_error = Some(error.clone());
                (std::mem::take(&mut state.pending_waiters), true)
            }
        };
        if !should_emit {
            return;
        }
        self.finish_termination(waiters, error.clone());
        let _callback_guard = ActiveCallbackGuard::enter(self.capture_id);
        (self.observer)(BackendSessionEvent::Error(error));
    }

    fn prepare_stop(&self, reason: CameraError) -> StopAction {
        self.stopped.store(true, Ordering::Release);
        let (waiters, terminal, action) = {
            let mut state = self.lock();
            state.stopped = true;
            if state.terminal_error.is_none() {
                state.terminal_error = Some(reason);
            }
            let terminal = state.terminal_error();
            let waiters = std::mem::take(&mut state.pending_waiters);
            let action = match &state.stop_state {
                StopState::NotStarted => {
                    if let Some(stream) = state.stream.take() {
                        let completion = StopCompletion::new();
                        state.stop_state = StopState::InProgress(completion.clone());
                        StopAction::RunNow { stream, completion }
                    } else {
                        state.stop_state = StopState::Done;
                        StopAction::AlreadyDone
                    }
                }
                StopState::InProgress(completion) => StopAction::WaitExisting(completion.clone()),
                StopState::Done => StopAction::AlreadyDone,
            };
            (waiters, terminal, action)
        };
        self.finish_termination(waiters, terminal);
        action
    }

    fn finish_stop_run(
        &self,
        stream: Arc<dyn LinuxCaptureStream>,
        completion: Arc<StopCompletion>,
    ) {
        let _ = catch_unwind(AssertUnwindSafe(|| stream.stop()));
        {
            let mut state = self.lock();
            state.stop_state = StopState::Done;
        }
        completion.complete();
    }

    fn stop_async(self: &Arc<Self>) -> BackendFuture<Result<(), CameraError>> {
        match self.prepare_stop(stopped_error()) {
            StopAction::AlreadyDone => Box::pin(ready(Ok(()))),
            StopAction::WaitExisting(completion) => completion.wait_async(),
            StopAction::RunNow { stream, completion } => {
                let shared = self.clone();
                let worker_stream = stream.clone();
                let worker_completion = completion.clone();
                let spawned = std::thread::Builder::new()
                    .name("nsh-camera-kit-linux-stop".to_owned())
                    .spawn(move || {
                        shared.finish_stop_run(worker_stream, worker_completion);
                    });
                if let Err(error) = spawned {
                    #[cfg(target_os = "linux")]
                    log::error!("nsh-camera-kit: Linux stop thread did not start: {error}");
                    #[cfg(not(target_os = "linux"))]
                    let _ = error;
                    self.finish_stop_run(stream, completion.clone());
                }
                completion.wait_async()
            }
        }
    }

    fn stop_sync(&self) {
        match self.prepare_stop(stopped_error()) {
            StopAction::AlreadyDone => {}
            StopAction::RunNow { stream, completion } => {
                self.finish_stop_run(stream, completion);
            }
            StopAction::WaitExisting(completion) => {
                if !is_in_capture_callback(self.capture_id) {
                    completion.wait_sync();
                }
            }
        }
    }

    fn run_stream_op<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&dyn LinuxCaptureStream) -> Result<T, CameraError> + Send + 'static,
    ) -> BackendFuture<Result<T, CameraError>> {
        let waiter = {
            let mut state = self.lock();
            if state.stopped || state.stream.is_none() {
                return Box::pin(ready(Err(state.terminal_error())));
            }
            WaiterBinding::register(self.clone(), &mut state)
        };

        let job_waiter = waiter.clone();
        let sent = self.op_worker.post(move || {
            let mut guard = WorkerJobGuard::new(job_waiter.clone(), false);
            let stream = {
                let state = job_waiter.shared.lock();
                if state.stopped {
                    None
                } else {
                    state.stream.clone()
                }
            };
            let result = match stream {
                Some(stream) => op(stream.as_ref()),
                None => Err(job_waiter.shared.terminal_error()),
            };
            let deliver = {
                let mut state = job_waiter.shared.lock();
                state.remove_waiter(job_waiter.waiter_id);
                if state.stopped {
                    Err(state.terminal_error())
                } else {
                    Ok(result)
                }
            };
            guard.disarm();
            match deliver {
                Ok(result) => {
                    job_waiter.slot.resolve(result);
                }
                Err(terminal) => {
                    job_waiter.slot.resolve(Err(terminal));
                }
            }
        });
        if !sent {
            let terminal = {
                let mut state = self.lock();
                state.remove_waiter(waiter.waiter_id);
                state.terminal_error()
            };
            return Box::pin(ready(Err(terminal)));
        }

        Box::pin(PendingOpFuture::new(waiter))
    }
}

struct WaiterBinding<T> {
    shared: Arc<CaptureShared>,
    slot: Arc<SettleSlot<Result<T, CameraError>>>,
    waiter_id: u64,
}

impl<T> Clone for WaiterBinding<T> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            slot: self.slot.clone(),
            waiter_id: self.waiter_id,
        }
    }
}

impl<T: Send + 'static> WaiterBinding<T> {
    fn register(shared: Arc<CaptureShared>, state: &mut CaptureState) -> Self {
        let slot = SettleSlot::new();
        let cancel_slot = slot.clone();
        let waiter_id = state.register_waiter(move |err| {
            cancel_slot.resolve(Err(err));
        });
        Self {
            shared,
            slot,
            waiter_id,
        }
    }
}

struct WorkerJobGuard<T> {
    waiter: WaiterBinding<T>,
    cancel_open_on_drop: bool,
    settled: bool,
}

impl<T> WorkerJobGuard<T> {
    fn new(waiter: WaiterBinding<T>, cancel_open_on_drop: bool) -> Self {
        Self {
            waiter,
            cancel_open_on_drop,
            settled: false,
        }
    }

    fn disarm(&mut self) {
        self.settled = true;
    }
}

impl<T> Drop for WorkerJobGuard<T> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if self.cancel_open_on_drop {
            let error = CameraError::new(
                CameraErrorKind::Io,
                "Linux camera open worker exited unexpectedly",
            );
            self.waiter.shared.cancel_before_open(error.clone());
            self.waiter
                .shared
                .lock()
                .remove_waiter(self.waiter.waiter_id);
            self.waiter.slot.resolve(Err(error));
        } else {
            let terminal = {
                let mut state = self.waiter.shared.lock();
                state.remove_waiter(self.waiter.waiter_id);
                state.terminal_error()
            };
            self.waiter.slot.resolve(Err(terminal));
        }
    }
}

struct PendingOpFuture<T> {
    waiter: WaiterBinding<T>,
    active: bool,
}

impl<T> PendingOpFuture<T> {
    fn new(waiter: WaiterBinding<T>) -> Self {
        Self {
            waiter,
            active: true,
        }
    }
}

impl<T> Future for PendingOpFuture<T> {
    type Output = Result<T, CameraError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.waiter.slot.poll_wait(cx) {
            Poll::Ready(value) => {
                self.active = false;
                Poll::Ready(value)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T> Drop for PendingOpFuture<T> {
    fn drop(&mut self) {
        if self.active {
            self.waiter
                .shared
                .lock()
                .remove_waiter(self.waiter.waiter_id);
        }
    }
}

struct StartCaptureFuture {
    pending: PendingOpFuture<Arc<dyn CaptureHandle>>,
    open_watch: Option<BackendSubscription>,
}

impl Future for StartCaptureFuture {
    type Output = Result<Arc<dyn CaptureHandle>, CameraError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.pending).poll(cx) {
            Poll::Ready(result) => {
                if let Some(watch) = self.open_watch.take() {
                    watch.cancel();
                }
                Poll::Ready(result)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for StartCaptureFuture {
    fn drop(&mut self) {
        if let Some(watch) = self.open_watch.take() {
            watch.cancel();
        }
        if self.pending.active {
            self.pending
                .waiter
                .shared
                .cancel_before_open(stopped_error());
            self.pending.waiter.slot.resolve(Err(stopped_error()));
            if let Some(Ok(handle)) = self.pending.waiter.slot.try_take() {
                handle.stop_sync();
            }
        }
    }
}

struct LinuxCaptureHandle {
    shared: Arc<CaptureShared>,
}

impl LinuxCaptureHandle {
    fn start(
        provider: Arc<dyn LinuxCaptureProvider>,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        let op_worker = match LinuxWorker::spawn("nsh-camera-kit-linux-capture") {
            Ok(worker) => worker,
            Err(error) => return Box::pin(ready(Err(error))),
        };
        let capture_id = CaptureId::new(NEXT_CAPTURE_ID.fetch_add(1, Ordering::Relaxed));
        let paused = Arc::new(AtomicBool::new(request.paused));
        let stopped = Arc::new(AtomicBool::new(false));
        let initial_preference = request.pixel_format.get();
        let applied_preference = Arc::new(AtomicU8::new(encode_pixel_format_preference(
            initial_preference,
        )));
        let stream_ref: Arc<OnceLock<Weak<dyn LinuxCaptureStream>>> = Arc::new(OnceLock::new());

        let shared = Arc::new(CaptureShared {
            capture_id,
            paused: paused.clone(),
            stopped: stopped.clone(),
            previews: request.previews.clone(),
            observer,
            op_worker,
            preview_sync_lock: Mutex::new(()),
            state: Mutex::new(CaptureState::new()),
        });

        let waiter = {
            let mut state = shared.lock();
            WaiterBinding::register(shared.clone(), &mut state)
        };

        let watch_device_id = request.device_id.clone();
        let watch_shared = shared.clone();
        let open_watch = provider.subscribe_devices(Arc::new(move |devices| {
            if !devices.iter().any(|device| device.id == watch_device_id) {
                let error = CameraError::new(
                    CameraErrorKind::DeviceNotFound,
                    format!("camera device `{watch_device_id}` was unplugged"),
                );
                watch_shared.cancel_before_open(error);
            }
        }));

        let on_frame = build_frame_callback(FrameCallbackContext {
            capture_id,
            paused,
            stopped,
            previews: request.previews,
            preferred_pixel_format: request.pixel_format,
            applied_preference,
            stream_ref: stream_ref.clone(),
            sink: frames,
        });
        let weak_for_err = Arc::downgrade(&shared);
        let on_error: Arc<dyn Fn(CameraError) + Send + Sync> = Arc::new(move |error| {
            if let Some(capture) = weak_for_err.upgrade() {
                capture.handle_stream_error(error);
            }
        });

        let stream_request = LinuxStreamRequest {
            device_id: request.device_id,
            format: request.format,
            fps: request.fps,
            preferred_pixel_format: initial_preference,
        };

        let open_waiter = waiter.clone();
        let sent = shared.op_worker.post(move || {
            let mut guard = WorkerJobGuard::new(open_waiter.clone(), true);
            if open_waiter.shared.stopped.load(Ordering::Acquire) {
                guard.disarm();
                open_waiter.shared.op_worker.close();
                open_waiter
                    .slot
                    .resolve(Err(open_waiter.shared.terminal_error()));
                return;
            }
            match provider.open_stream(stream_request, LinuxStreamCallbacks { on_frame, on_error })
            {
                Ok(stream) => {
                    let opened: Arc<dyn LinuxCaptureStream> = Arc::from(stream);
                    let _ = stream_ref.set(Arc::downgrade(&opened));
                    let accepted = {
                        let mut state = open_waiter.shared.lock();
                        state.remove_waiter(open_waiter.waiter_id);
                        if state.stopped {
                            false
                        } else {
                            state.stream = Some(opened.clone());
                            true
                        }
                    };
                    guard.disarm();
                    if accepted {
                        let handle: Arc<dyn CaptureHandle> = Arc::new(LinuxCaptureHandle {
                            shared: open_waiter.shared.clone(),
                        });
                        if !open_waiter.slot.resolve(Ok(handle)) {
                            open_waiter.shared.stop_sync();
                        }
                    } else {
                        let _ = catch_unwind(AssertUnwindSafe(|| opened.stop()));
                        open_waiter.shared.op_worker.close();
                        open_waiter
                            .slot
                            .resolve(Err(open_waiter.shared.terminal_error()));
                    }
                }
                Err(error) => {
                    guard.disarm();
                    open_waiter.shared.cancel_before_open(error.clone());
                    open_waiter.slot.resolve(Err(error));
                }
            }
        });
        if !sent {
            open_watch.cancel();
            let error = shared.terminal_error();
            return Box::pin(ready(Err(error)));
        }

        Box::pin(StartCaptureFuture {
            pending: PendingOpFuture::new(waiter),
            open_watch: Some(open_watch),
        })
    }
}

impl Drop for LinuxCaptureHandle {
    fn drop(&mut self) {
        self.shared.stop_sync();
    }
}

impl CaptureHandle for LinuxCaptureHandle {
    fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
        let state = self.shared.lock();
        if state.stopped {
            return Box::pin(ready(Err(state.terminal_error())));
        }
        self.shared.paused.store(paused, Ordering::Release);
        Box::pin(ready(Ok(())))
    }

    fn reconfigure(
        &self,
        format: CameraFormat,
        fps: f64,
        _stabilization: StabilizationMode,
    ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
        self.shared.run_stream_op(move |stream| {
            stream
                .reconfigure(format, fps)
                .map(|()| StabilizationMode::Off)
        })
    }

    fn effective_stabilization(&self) -> StabilizationMode {
        StabilizationMode::Off
    }

    fn preview_rotation(&self) -> Rotation {
        Rotation::Upright
    }

    fn on_previews_changed(&self) {
        self.shared.sync_previews();
    }

    fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.set_zoom(zoom))
    }

    fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.set_torch(mode))
    }

    fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.set_torch_level(level))
    }

    fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.set_focus_mode(mode))
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.set_exposure_mode(mode))
    }

    fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.focus_at(point))
    }

    fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.expose_at(point))
    }

    fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.shared
            .run_stream_op(move |stream| stream.set_exposure_bias(ev))
    }

    fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
        self.shared.stop_async()
    }

    fn stop_sync(&self) {
        self.shared.stop_sync();
    }
}

struct FrameCallbackContext {
    capture_id: CaptureId,
    paused: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    previews: Arc<AttachedPreviews>,
    preferred_pixel_format: Arc<PreferredPixelFormat>,
    applied_preference: Arc<AtomicU8>,
    stream_ref: Arc<OnceLock<Weak<dyn LinuxCaptureStream>>>,
    sink: FrameSink,
}

fn build_frame_callback(ctx: FrameCallbackContext) -> StreamFrameCallback {
    Arc::new(move |frame| {
        if ctx.stopped.load(Ordering::Acquire) || ctx.paused.load(Ordering::Acquire) {
            return;
        }
        let delivered = catch_unwind(AssertUnwindSafe(|| {
            let _callback_guard = ActiveCallbackGuard::enter(ctx.capture_id);
            let preferred = ctx.preferred_pixel_format.get();
            let encoded = encode_pixel_format_preference(preferred);
            if ctx.applied_preference.swap(encoded, Ordering::AcqRel) != encoded
                && let Some(stream) = ctx.stream_ref.get().and_then(Weak::upgrade)
            {
                stream.set_preferred_pixel_format(preferred);
            }
            if (ctx.sink)(frame)
                && !ctx.stopped.load(Ordering::Acquire)
                && !ctx.paused.load(Ordering::Acquire)
                && !ctx.previews.snapshot().is_empty()
                && let Some(preview_frame) = build_preview_frame(frame)
                && !ctx.stopped.load(Ordering::Acquire)
            {
                preview_registry::publish_frame(ctx.capture_id, Arc::new(preview_frame));
            }
        }));
        if delivered.is_err() {
            #[cfg(target_os = "linux")]
            log::error!("nsh-camera-kit: a Frame Consumer panicked on the Linux capture thread");
        }
    })
}

fn build_preview_frame(frame: &Frame<'_>) -> Option<PreviewFrame> {
    let width = frame.width();
    let height = frame.height();
    let row_bytes = (width as usize).checked_mul(4)?;
    let byte_len = row_bytes.checked_mul(height as usize)?;

    if let PixelFormat::Bgra(plane) = *frame.pixels()
        && plane.pixel_stride() == 4
    {
        let mut bytes = Vec::with_capacity(byte_len);
        if plane.row_stride() == row_bytes {
            bytes.extend_from_slice(&plane.data()[..byte_len]);
        } else {
            for row in 0..height as usize {
                let start = row * plane.row_stride();
                bytes.extend_from_slice(&plane.data()[start..start + row_bytes]);
            }
        }
        return Some(PreviewFrame {
            width,
            height,
            format: PreviewPixelFormat::Bgra,
            stride: row_bytes,
            bytes: Arc::from(bytes),
        });
    }

    let mut rgba = vec![0u8; byte_len];
    frame.rgba_into(&mut rgba).ok()?;
    Some(PreviewFrame {
        width,
        height,
        format: PreviewPixelFormat::Rgba,
        stride: row_bytes,
        bytes: Arc::from(rgba),
    })
}

const fn encode_pixel_format_preference(preferred: Option<PixelFormatKind>) -> u8 {
    match preferred {
        None => 0,
        Some(PixelFormatKind::Yuv420) => 1,
        Some(PixelFormatKind::Nv12) => 2,
        Some(PixelFormatKind::Bgra) => 3,
        Some(PixelFormatKind::Yuy2) => 4,
    }
}

fn stopped_error() -> CameraError {
    CameraError::new(CameraErrorKind::Io, "camera capture has stopped")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::{self, Thread, ThreadId};
    use std::time::{Duration, Instant};

    use nsh_core::element::EngineContext;
    use nsh_core::prelude::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;

    use crate::backend::{AttachedPreviews, PreferredPixelFormat, PreviewViewId, ScopedBackend};
    use crate::camera::Camera;
    use crate::error::{EACCES, EBUSY, EIO, ENOENT, ERR_UNSUPPORTED};
    use crate::format::CameraSessionConfig;
    use crate::frame::{PixelFormat, Plane};
    use crate::geometry::{CameraViewFit, CameraViewMirror};
    use crate::session::CameraSession;
    use crate::types::{
        CameraFacing, CameraSessionEvent, CameraSessionState, ExposureBiasRange, Lens,
        StabilizationMode,
    };

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return value;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for async Linux backend operation"
            );
            thread::park_timeout(remaining);
        }
    }

    #[derive(Default)]
    struct GateState {
        entered: usize,
        released: usize,
        caller_threads: Vec<ThreadId>,
        entry_waiters: Vec<(usize, Thread)>,
    }

    struct SyncGate {
        state: Mutex<GateState>,
        changed: Condvar,
    }

    impl SyncGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(GateState::default()),
                changed: Condvar::new(),
            })
        }

        fn pause(&self) {
            let mut state = self.state.lock().unwrap();
            state.entered += 1;
            let ticket = state.entered;
            state.caller_threads.push(thread::current().id());
            let mut remaining_waiters = Vec::new();
            let mut wake_threads = Vec::new();
            for (target, thread) in state.entry_waiters.drain(..) {
                if ticket >= target {
                    wake_threads.push(thread);
                } else {
                    remaining_waiters.push((target, thread));
                }
            }
            state.entry_waiters = remaining_waiters;
            self.changed.notify_all();
            for thread in wake_threads {
                thread.unpark();
            }
            let deadline = Instant::now() + TEST_TIMEOUT;
            while state.released < ticket {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for SyncGate release"
                );
                let (next, _) = self.changed.wait_timeout(state, remaining).unwrap();
                state = next;
            }
        }

        fn entered(&self) -> usize {
            self.state.lock().unwrap().entered
        }

        fn register_entry_wakeup(&self, target: usize, waiter: Thread) -> bool {
            let mut state = self.state.lock().unwrap();
            if state.entered >= target {
                return true;
            }
            state.entry_waiters.push((target, waiter));
            false
        }

        fn wait_entered(&self, expected: usize) {
            let mut state = self.state.lock().unwrap();
            let deadline = Instant::now() + TEST_TIMEOUT;
            while state.entered < expected {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for SyncGate entry #{expected} (saw {})",
                    state.entered
                );
                let (next, _) = self.changed.wait_timeout(state, remaining).unwrap();
                state = next;
            }
        }

        fn release(&self, count: usize) {
            let mut state = self.state.lock().unwrap();
            state.released += count;
            self.changed.notify_all();
        }

        fn caller_threads(&self) -> Vec<ThreadId> {
            self.state.lock().unwrap().caller_threads.clone()
        }
    }

    #[derive(Default, Clone)]
    struct StreamGates {
        reconfigure: Option<Arc<SyncGate>>,
        zoom: Option<Arc<SyncGate>>,
        torch: Option<Arc<SyncGate>>,
        focus_mode: Option<Arc<SyncGate>>,
        exposure_mode: Option<Arc<SyncGate>>,
        exposure_bias: Option<Arc<SyncGate>>,
        stop: Option<Arc<SyncGate>>,
    }

    struct StubStreamState {
        reconfigured: Mutex<Vec<(CameraFormat, f64)>>,
        preferred_formats: Mutex<Vec<Option<PixelFormatKind>>>,
        zoom: Mutex<f64>,
        exposure_bias: Mutex<f64>,
        focus_mode: Mutex<FocusMode>,
        exposure_mode: Mutex<ExposureMode>,
        stopped: AtomicBool,
        stop_calls: AtomicUsize,
        stop_signal: (Mutex<bool>, Condvar),
        gates: Mutex<StreamGates>,
        callbacks: LinuxStreamCallbacks,
    }

    struct StubStream {
        state: Arc<StubStreamState>,
    }

    impl StubStream {
        fn pause_gate(&self, pick: impl FnOnce(&StreamGates) -> Option<Arc<SyncGate>>) {
            let gate = {
                let gates = self.state.gates.lock().unwrap();
                pick(&gates)
            };
            if let Some(gate) = gate {
                gate.pause();
            }
        }
    }

    impl LinuxCaptureStream for StubStream {
        fn reconfigure(&self, format: CameraFormat, fps: f64) -> Result<(), CameraError> {
            self.pause_gate(|gates| gates.reconfigure.clone());
            self.state.reconfigured.lock().unwrap().push((format, fps));
            Ok(())
        }

        fn set_preferred_pixel_format(&self, preferred: Option<PixelFormatKind>) {
            self.state.preferred_formats.lock().unwrap().push(preferred);
        }

        fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError> {
            self.pause_gate(|gates| gates.zoom.clone());
            let clamped = zoom.clamp(1.0, 4.0);
            *self.state.zoom.lock().unwrap() = clamped;
            Ok(clamped)
        }

        fn set_torch(&self, _mode: TorchMode) -> Result<(), CameraError> {
            self.pause_gate(|gates| gates.torch.clone());
            Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "torch unsupported",
            ))
        }

        fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
            self.pause_gate(|gates| gates.focus_mode.clone());
            *self.state.focus_mode.lock().unwrap() = mode;
            Ok(())
        }

        fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
            self.pause_gate(|gates| gates.exposure_mode.clone());
            *self.state.exposure_mode.lock().unwrap() = mode;
            Ok(())
        }

        fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError> {
            self.pause_gate(|gates| gates.exposure_bias.clone());
            let clamped = ev.clamp(-2.0, 2.0);
            *self.state.exposure_bias.lock().unwrap() = clamped;
            Ok(clamped)
        }

        fn stop(&self) {
            self.pause_gate(|gates| gates.stop.clone());
            self.state.stop_calls.fetch_add(1, Ordering::AcqRel);
            self.state.stopped.store(true, Ordering::Release);
            *self.state.stop_signal.0.lock().unwrap() = true;
            self.state.stop_signal.1.notify_all();
        }
    }

    struct StubProvider {
        devices: Mutex<Vec<CameraDevice>>,
        observers: Arc<Mutex<Vec<(u64, DevicesObserver)>>>,
        next_observer_id: Mutex<u64>,
        auth: Mutex<Authorization>,
        next_open_error: Mutex<Option<CameraError>>,
        opened_requests: Mutex<Vec<LinuxStreamRequest>>,
        active_stream: Mutex<Option<Arc<StubStreamState>>>,
        opened_streams: Mutex<Vec<Arc<StubStreamState>>>,
        opened_signal: Condvar,
        available_gate: Mutex<Option<Arc<SyncGate>>>,
        devices_gate: Mutex<Option<Arc<SyncGate>>>,
        auth_gate: Mutex<Option<Arc<SyncGate>>>,
        request_auth_gate: Mutex<Option<Arc<SyncGate>>>,
        open_gate: Mutex<Option<Arc<SyncGate>>>,
        next_stream_gates: Mutex<StreamGates>,
    }

    impl StubProvider {
        fn new(devices: Vec<CameraDevice>) -> Arc<Self> {
            Arc::new(Self {
                devices: Mutex::new(devices),
                observers: Arc::new(Mutex::new(Vec::new())),
                next_observer_id: Mutex::new(1),
                auth: Mutex::new(Authorization::Granted),
                next_open_error: Mutex::new(None),
                opened_requests: Mutex::new(Vec::new()),
                active_stream: Mutex::new(None),
                opened_streams: Mutex::new(Vec::new()),
                opened_signal: Condvar::new(),
                available_gate: Mutex::new(None),
                devices_gate: Mutex::new(None),
                auth_gate: Mutex::new(None),
                request_auth_gate: Mutex::new(None),
                open_gate: Mutex::new(None),
                next_stream_gates: Mutex::new(StreamGates::default()),
            })
        }

        fn pause_if_armed(slot: &Mutex<Option<Arc<SyncGate>>>) {
            let gate = slot.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.pause();
            }
        }

        fn emit_devices(&self, devices: Vec<CameraDevice>) {
            *self.devices.lock().unwrap() = devices.clone();
            let observers: Vec<DevicesObserver> = self
                .observers
                .lock()
                .unwrap()
                .iter()
                .map(|(_, obs)| obs.clone())
                .collect();
            for observer in observers {
                observer(devices.clone());
            }
        }

        fn emit_frame(&self, frame: &Frame<'_>) {
            let stream = self.active_stream.lock().unwrap().clone().unwrap();
            (stream.callbacks.on_frame)(frame);
        }

        fn emit_stream_error(&self, error: CameraError) {
            let stream = self.active_stream.lock().unwrap().clone().unwrap();
            (stream.callbacks.on_error)(error);
        }
    }

    impl LinuxCaptureProvider for StubProvider {
        fn available(&self) -> bool {
            Self::pause_if_armed(&self.available_gate);
            !self.devices.lock().unwrap().is_empty()
                || *self.auth.lock().unwrap() == Authorization::Denied
        }

        fn devices(&self) -> Vec<CameraDevice> {
            Self::pause_if_armed(&self.devices_gate);
            self.devices.lock().unwrap().clone()
        }

        fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
            let mut next = self.next_observer_id.lock().unwrap();
            let id = *next;
            *next += 1;
            self.observers.lock().unwrap().push((id, observer));
            let observers = self.observers.clone();
            BackendSubscription::new(move || {
                observers.lock().unwrap().retain(|(entry, _)| *entry != id);
            })
        }

        fn authorization(&self) -> Authorization {
            Self::pause_if_armed(&self.auth_gate);
            *self.auth.lock().unwrap()
        }

        fn request_authorization(&self) -> BackendFuture<Authorization> {
            Self::pause_if_armed(&self.request_auth_gate);
            Box::pin(ready(*self.auth.lock().unwrap()))
        }

        fn open_stream(
            &self,
            request: LinuxStreamRequest,
            callbacks: LinuxStreamCallbacks,
        ) -> Result<Box<dyn LinuxCaptureStream>, CameraError> {
            Self::pause_if_armed(&self.open_gate);
            if let Some(error) = self.next_open_error.lock().unwrap().take() {
                return Err(error);
            }
            self.opened_requests.lock().unwrap().push(request);
            let gates = self.next_stream_gates.lock().unwrap().clone();
            let state = Arc::new(StubStreamState {
                reconfigured: Mutex::new(Vec::new()),
                preferred_formats: Mutex::new(Vec::new()),
                zoom: Mutex::new(1.0),
                exposure_bias: Mutex::new(0.0),
                focus_mode: Mutex::new(FocusMode::ContinuousAuto),
                exposure_mode: Mutex::new(ExposureMode::ContinuousAuto),
                stopped: AtomicBool::new(false),
                stop_calls: AtomicUsize::new(0),
                stop_signal: (Mutex::new(false), Condvar::new()),
                gates: Mutex::new(gates),
                callbacks,
            });
            *self.active_stream.lock().unwrap() = Some(state.clone());
            self.opened_streams.lock().unwrap().push(state.clone());
            self.opened_signal.notify_all();
            Ok(Box::new(StubStream { state }))
        }
    }

    fn sample_device(id: &str) -> CameraDevice {
        CameraDevice::new(id, "USB Webcam", CameraFacing::External, Lens::External)
            .with_default(true)
            .with_zoom_range(1.0, 4.0)
            .with_exposure_bias_range(Some(ExposureBiasRange::new(-2.0, 2.0)))
            .with_formats(vec![
                CameraFormat::new(1280, 720, 15.0, 30.0),
                CameraFormat::new(640, 480, 15.0, 30.0),
            ])
    }

    #[test]
    fn linux_backend_bridges_provider_discovery_auth_stream_lending_pause_and_controls() {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let backend = LinuxBackend::with_provider(BackendId::new(101), provider.clone());

        assert!(block_on(backend.available()));
        assert_eq!(block_on(backend.devices()).len(), 1);
        assert_eq!(block_on(backend.authorization()), Authorization::Granted);
        assert_eq!(
            block_on(backend.request_authorization()),
            Authorization::Granted
        );

        let previews = Arc::new(AttachedPreviews::new());
        previews.attach(crate::backend::PreviewAttachment {
            view_id: PreviewViewId::from_raw(7),
            fit: CameraViewFit::Cover,
            mirror: CameraViewMirror::Auto,
        });
        let preferred = Arc::new(PreferredPixelFormat::new());
        preferred.set(Some(PixelFormatKind::Nv12));

        let received_frames = Arc::new(AtomicUsize::new(0));
        let received_for_sink = received_frames.clone();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_for_obs = errors.clone();

        let handle = block_on(backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: preferred.clone(),
                previews,
            },
            Arc::new(move |event| {
                if let crate::backend::BackendSessionEvent::Error(error) = event {
                    errors_for_obs.lock().unwrap().push(error);
                }
            }),
            Arc::new(move |_frame| {
                received_for_sink.fetch_add(1, Ordering::Relaxed);
                true
            }),
        ))
        .expect("capture starts");

        assert_eq!(provider.opened_requests.lock().unwrap().len(), 1);
        assert_eq!(
            provider.opened_requests.lock().unwrap()[0].preferred_pixel_format,
            Some(PixelFormatKind::Nv12)
        );

        let bgra = vec![0u8; 4 * 2 * 4];
        let frame = Frame::new(4, 2, PixelFormat::Bgra(Plane::new(&bgra, 16, 4)))
            .unwrap()
            .with_timestamp(Duration::from_millis(16));
        provider.emit_frame(&frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 1);

        preferred.set(Some(PixelFormatKind::Yuy2));
        provider.emit_frame(&frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 2);
        let stream_state = provider.active_stream.lock().unwrap().clone().unwrap();
        assert_eq!(
            *stream_state.preferred_formats.lock().unwrap(),
            vec![Some(PixelFormatKind::Yuy2)]
        );

        block_on(handle.set_paused(true)).unwrap();
        provider.emit_frame(&frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 2);

        block_on(handle.set_paused(false)).unwrap();
        provider.emit_frame(&frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 3);

        assert_eq!(block_on(handle.set_zoom(2.5)).unwrap(), 2.5);
        assert_eq!(*stream_state.zoom.lock().unwrap(), 2.5);
        assert_eq!(block_on(handle.set_exposure_bias(1.5)).unwrap(), 1.5);
        assert_eq!(*stream_state.exposure_bias.lock().unwrap(), 1.5);
        block_on(handle.set_focus_mode(FocusMode::Locked)).unwrap();
        assert_eq!(*stream_state.focus_mode.lock().unwrap(), FocusMode::Locked);
        block_on(handle.set_exposure_mode(ExposureMode::Locked)).unwrap();
        assert_eq!(
            *stream_state.exposure_mode.lock().unwrap(),
            ExposureMode::Locked
        );
        assert_eq!(
            block_on(handle.set_torch(TorchMode::On))
                .unwrap_err()
                .code(),
            ERR_UNSUPPORTED
        );
        assert_eq!(
            block_on(handle.reconfigure(
                CameraFormat::new(640, 480, 15.0, 30.0),
                30.0,
                StabilizationMode::Off,
            ))
            .unwrap(),
            StabilizationMode::Off
        );
        assert_eq!(
            *stream_state.reconfigured.lock().unwrap(),
            vec![(CameraFormat::new(640, 480, 15.0, 30.0), 30.0)]
        );

        provider.emit_stream_error(CameraError::new(
            CameraErrorKind::DeviceNotFound,
            "unplugged",
        ));
        assert_eq!(errors.lock().unwrap().len(), 1);
        assert_eq!(errors.lock().unwrap()[0].code(), ENOENT);

        block_on(handle.stop()).unwrap();
        assert!(stream_state.stopped.load(Ordering::Acquire));
    }

    #[test]
    fn linux_backend_maps_ebusy_and_eacces_and_hotplug_unplug_through_session() {
        let _serial = crate::backend::lock_global_backend_for_test();
        let provider = StubProvider::new(Vec::new());
        let backend = LinuxBackend::with_provider(BackendId::new(102), provider.clone());
        let previous = crate::backend::install_global_backend(Some(backend));
        struct Restore(Option<Arc<dyn CameraBackend>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::backend::install_global_backend(self.0.take());
            }
        }
        let _restore = Restore(previous);

        *provider.auth.lock().unwrap() = Authorization::Denied;
        assert!(block_on(Camera::available()));
        assert_eq!(block_on(Camera::authorization()), Authorization::Denied);
        let denied_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-1"));
        assert_eq!(block_on(denied_session.start()).unwrap_err().code(), EACCES);

        provider.emit_devices(vec![sample_device("v4l2:usb-1")]);
        *provider.auth.lock().unwrap() = Authorization::Granted;
        *provider.next_open_error.lock().unwrap() = Some(CameraError::new(
            CameraErrorKind::Busy,
            "device held by another client",
        ));
        let busy_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-1"));
        assert_eq!(block_on(busy_session.start()).unwrap_err().code(), EBUSY);

        let session = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-1"));
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_obs = events.clone();
        let _sub = session.on_event(move |event| {
            events_obs.lock().unwrap().push(event);
        });
        block_on(session.start()).unwrap();
        assert_eq!(session.state(), CameraSessionState::Running);

        provider.emit_devices(Vec::new());
        assert_eq!(session.state(), CameraSessionState::Idle);
        let saw_enoent = events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, CameraSessionEvent::Error(err) if err.code == ENOENT));
        assert!(saw_enoent, "expected ENOENT error event on hotplug unplug");
    }

    #[test]
    fn linux_capture_starts_paused_without_delivering_frames() {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let backend = LinuxBackend::with_provider(BackendId::new(102), provider.clone());
        let previews = Arc::new(AttachedPreviews::new());
        let preferred = Arc::new(PreferredPixelFormat::new());
        let received_frames = Arc::new(AtomicUsize::new(0));
        let received_for_sink = received_frames.clone();

        let handle = block_on(backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: true,
                pixel_format: preferred,
                previews,
            },
            Arc::new(|_| {}),
            Arc::new(move |_frame| {
                received_for_sink.fetch_add(1, Ordering::Relaxed);
                true
            }),
        ))
        .expect("paused capture starts");

        let bgra = vec![0u8; 4 * 2 * 4];
        let frame = Frame::new(4, 2, PixelFormat::Bgra(Plane::new(&bgra, 16, 4)))
            .unwrap()
            .with_timestamp(Duration::from_millis(16));
        provider.emit_frame(&frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 0);

        block_on(handle.set_paused(false)).unwrap();
        provider.emit_frame(&frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 1);

        block_on(handle.stop()).unwrap();
    }

    #[component]
    fn DiscoveryResponsivenessProbe() -> impl IntoElement {
        let clicks = signal(0u32);
        let status = signal(SharedString::from("idle"));

        nsh_core::element::desktop::window()
            .id("main")
            .content(move || {
                view()
                    .flex_1()
                    .child(text(move || {
                        format!("clicks:{};status:{}", clicks.get(), status.get())
                    }))
                    .child(
                        view()
                            .test_id("tick")
                            .on_press(move || clicks.update(|n| *n += 1))
                            .child(text("Tick")),
                    )
                    .child(
                        view()
                            .test_id("discover")
                            .on_press(move || {
                                status.set(SharedString::from("pending"));
                                spawn(async move {
                                    let available = Camera::available().await;
                                    let auth = Camera::authorization().await;
                                    let requested = Camera::request_authorization().await;
                                    let devices = Camera::devices().await;
                                    status.set(SharedString::from(format!(
                                        "done:{available}:{auth:?}:{requested:?}:{}",
                                        devices.len()
                                    )));
                                });
                            })
                            .child(text("Discover")),
                    )
            })
    }

    #[test]
    fn linux_discovery_and_auth_run_off_calling_thread_and_allow_engine_progress()
    -> Result<(), String> {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let available_gate = SyncGate::new();
        let auth_gate = SyncGate::new();
        let request_auth_gate = SyncGate::new();
        let devices_gate = SyncGate::new();
        *provider.available_gate.lock().unwrap() = Some(available_gate.clone());
        *provider.auth_gate.lock().unwrap() = Some(auth_gate.clone());
        *provider.request_auth_gate.lock().unwrap() = Some(request_auth_gate.clone());
        *provider.devices_gate.lock().unwrap() = Some(devices_gate.clone());

        let backend = LinuxBackend::with_provider(BackendId::new(103), provider.clone());
        let caller_thread = thread::current().id();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        let mut avail_fut = backend.available();
        assert!(matches!(avail_fut.as_mut().poll(&mut cx), Poll::Pending));
        available_gate.wait_entered(1);
        assert_ne!(available_gate.caller_threads()[0], caller_thread);
        available_gate.release(1);
        assert!(block_on(avail_fut));

        let mut auth_fut = backend.authorization();
        assert!(matches!(auth_fut.as_mut().poll(&mut cx), Poll::Pending));
        auth_gate.wait_entered(1);
        assert_ne!(auth_gate.caller_threads()[0], caller_thread);
        auth_gate.release(1);
        assert_eq!(block_on(auth_fut), Authorization::Granted);

        let mut req_fut = backend.request_authorization();
        assert!(matches!(req_fut.as_mut().poll(&mut cx), Poll::Pending));
        request_auth_gate.wait_entered(1);
        assert_ne!(request_auth_gate.caller_threads()[0], caller_thread);
        request_auth_gate.release(1);
        assert_eq!(block_on(req_fut), Authorization::Granted);

        let mut dev_fut = backend.devices();
        assert!(matches!(dev_fut.as_mut().poll(&mut cx), Poll::Pending));
        devices_gate.wait_entered(1);
        assert_ne!(devices_gate.caller_threads()[0], caller_thread);
        devices_gate.release(1);
        assert_eq!(block_on(dev_fut).len(), 1);

        let mut app = Headless::start(EngineConfig {
            context: EngineContext::default().with(ScopedBackend::new(backend)),
            ..EngineConfig::new(Root::of::<DiscoveryResponsivenessProbe>())
        })
        .map_err(|error| error.to_string())?;

        app.wait_for("text:clicks:0;status:idle")?;
        app.press("id:discover")?;

        available_gate.wait_entered(2);
        app.press("id:tick")?;
        app.wait_for("text:clicks:1;status:pending")?;
        available_gate.release(1);

        auth_gate.wait_entered(2);
        app.press("id:tick")?;
        app.wait_for("text:clicks:2;status:pending")?;
        auth_gate.release(1);

        request_auth_gate.wait_entered(2);
        app.press("id:tick")?;
        app.wait_for("text:clicks:3;status:pending")?;
        request_auth_gate.release(1);

        devices_gate.wait_entered(2);
        app.press("id:tick")?;
        app.wait_for("text:clicks:4;status:pending")?;
        devices_gate.release(1);

        app.wait_for("text:clicks:4;status:done:true:Granted:Granted:1")?;
        Ok(())
    }

    #[component]
    fn SessionResponsivenessProbe() -> impl IntoElement {
        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("v4l2:usb-0")
                .with_format(CameraFormat::new(1280, 720, 15.0, 30.0)),
        );
        let clicks = signal(0u32);
        let status = signal(SharedString::from("idle"));

        let start_session = session.clone();
        let reconf_session = session.clone();
        let zoom_session = session.clone();
        let focus_session = session.clone();
        let exposure_mode_session = session.clone();
        let exposure_bias_session = session.clone();
        let stop_session = session.clone();
        let _keep_session = stored(session);

        nsh_core::element::desktop::window()
            .id("main")
            .content(move || {
                let start_session = start_session.clone();
                let reconf_session = reconf_session.clone();
                let zoom_session = zoom_session.clone();
                let focus_session = focus_session.clone();
                let exposure_mode_session = exposure_mode_session.clone();
                let exposure_bias_session = exposure_bias_session.clone();
                let stop_session = stop_session.clone();
                view()
                    .flex_1()
                    .child(text(move || {
                        format!("clicks:{};status:{}", clicks.get(), status.get())
                    }))
                    .child(
                        view()
                            .test_id("tick")
                            .on_press(move || clicks.update(|n| *n += 1))
                            .child(text("Tick")),
                    )
                    .child(
                        view()
                            .test_id("start")
                            .on_press(move || {
                                let session = start_session.clone();
                                status.set(SharedString::from("starting"));
                                spawn(async move {
                                    session.start().await.unwrap();
                                    status.set(SharedString::from(format!(
                                        "running:{:?}",
                                        session.format().map(|f| (f.width, f.height))
                                    )));
                                });
                            })
                            .child(text("Start")),
                    )
                    .child(
                        view()
                            .test_id("reconfigure")
                            .on_press(move || {
                                let session = reconf_session.clone();
                                status.set(SharedString::from("reconfiguring"));
                                spawn(async move {
                                    session
                                        .configure(
                                            CameraSessionConfig::new()
                                                .with_device_id("v4l2:usb-0")
                                                .with_format(CameraFormat::new(
                                                    640, 480, 15.0, 30.0,
                                                )),
                                        )
                                        .await
                                        .unwrap();
                                    status.set(SharedString::from(format!(
                                        "reconfigured:{:?}",
                                        session.format().map(|f| (f.width, f.height))
                                    )));
                                });
                            })
                            .child(text("Reconfigure")),
                    )
                    .child(
                        view()
                            .test_id("controls")
                            .on_press(move || {
                                let zoom_session = zoom_session.clone();
                                let focus_session = focus_session.clone();
                                let exposure_mode_session = exposure_mode_session.clone();
                                let exposure_bias_session = exposure_bias_session.clone();
                                status.set(SharedString::from("controlling"));
                                spawn(async move {
                                    let z = zoom_session.set_zoom(2.5).await.unwrap();
                                    focus_session
                                        .set_focus_mode(FocusMode::Locked)
                                        .await
                                        .unwrap();
                                    exposure_mode_session
                                        .set_exposure_mode(ExposureMode::Locked)
                                        .await
                                        .unwrap();
                                    let ev =
                                        exposure_bias_session.set_exposure_bias(1.5).await.unwrap();
                                    status.set(SharedString::from(format!("controlled:{z}:{ev}")));
                                });
                            })
                            .child(text("Controls")),
                    )
                    .child(
                        view()
                            .test_id("stop")
                            .on_press(move || {
                                let session = stop_session.clone();
                                status.set(SharedString::from("stopping"));
                                spawn(async move {
                                    session.stop().await.unwrap();
                                    status.set(SharedString::from("stopped"));
                                });
                            })
                            .child(text("Stop")),
                    )
            })
    }

    #[test]
    fn linux_open_reconfigure_controls_and_stop_run_off_engine_thread_while_engine_progresses()
    -> Result<(), String> {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let open_gate = SyncGate::new();
        let reconfigure_gate = SyncGate::new();
        let zoom_gate = SyncGate::new();
        let focus_gate = SyncGate::new();
        let exposure_mode_gate = SyncGate::new();
        let exposure_bias_gate = SyncGate::new();
        let stop_gate = SyncGate::new();
        *provider.open_gate.lock().unwrap() = Some(open_gate.clone());

        let backend = LinuxBackend::with_provider(BackendId::new(104), provider.clone());
        let mut app = Headless::start(EngineConfig {
            context: EngineContext::default().with(ScopedBackend::new(backend)),
            ..EngineConfig::new(Root::of::<SessionResponsivenessProbe>())
        })
        .map_err(|error| error.to_string())?;

        app.wait_for("text:clicks:0;status:idle")?;

        app.press("id:start")?;
        open_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:1;status:starting")?;
        open_gate.release(1);
        app.wait_for("text:clicks:1;status:running:Some((1280, 720))")?;

        let stream_state = provider.active_stream.lock().unwrap().clone().unwrap();
        *stream_state.gates.lock().unwrap() = StreamGates {
            reconfigure: Some(reconfigure_gate.clone()),
            zoom: Some(zoom_gate.clone()),
            torch: None,
            focus_mode: Some(focus_gate.clone()),
            exposure_mode: Some(exposure_mode_gate.clone()),
            exposure_bias: Some(exposure_bias_gate.clone()),
            stop: Some(stop_gate.clone()),
        };

        app.press("id:reconfigure")?;
        reconfigure_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:2;status:reconfiguring")?;
        reconfigure_gate.release(1);
        app.wait_for("text:clicks:2;status:reconfigured:Some((640, 480))")?;

        app.press("id:controls")?;
        zoom_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:3;status:controlling")?;
        zoom_gate.release(1);

        focus_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:4;status:controlling")?;
        focus_gate.release(1);

        exposure_mode_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:5;status:controlling")?;
        exposure_mode_gate.release(1);

        exposure_bias_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:6;status:controlling")?;
        exposure_bias_gate.release(1);
        app.wait_for("text:clicks:6;status:controlled:2.5:1.5")?;

        app.press("id:stop")?;
        stop_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:7;status:stopping")?;
        stop_gate.release(1);
        app.wait_for("text:clicks:7;status:stopped")?;

        assert!(stream_state.stopped.load(Ordering::Acquire));
        assert_eq!(stream_state.stop_calls.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[test]
    fn linux_explicit_disposal_and_last_handle_drop_preserve_synchronous_cleanup() {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let backend = LinuxBackend::with_provider(BackendId::new(105), provider.clone());
        let _guard = EngineContext::default()
            .with(ScopedBackend::new(backend.clone()))
            .enter();

        let dispose_stop_gate = SyncGate::new();
        provider.next_stream_gates.lock().unwrap().stop = Some(dispose_stop_gate.clone());
        let session = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        block_on(session.start()).unwrap();
        let stream_after_dispose = provider.active_stream.lock().unwrap().clone().unwrap();

        let release_thread = thread::spawn({
            let gate = dispose_stop_gate.clone();
            move || {
                gate.wait_entered(1);
                gate.release(1);
            }
        });
        session.close_sync();
        assert!(stream_after_dispose.stopped.load(Ordering::Acquire));
        assert_eq!(stream_after_dispose.stop_calls.load(Ordering::Acquire), 1);
        release_thread.join().unwrap();

        let drop_stop_gate = SyncGate::new();
        provider.next_stream_gates.lock().unwrap().stop = Some(drop_stop_gate.clone());
        let session_for_drop =
            CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        block_on(session_for_drop.start()).unwrap();
        let stream_after_drop = provider.active_stream.lock().unwrap().clone().unwrap();

        let drop_release = thread::spawn({
            let gate = drop_stop_gate.clone();
            move || {
                gate.wait_entered(1);
                gate.release(1);
            }
        });
        drop(session_for_drop);
        assert!(stream_after_drop.stopped.load(Ordering::Acquire));
        assert_eq!(stream_after_drop.stop_calls.load(Ordering::Acquire), 1);
        drop_release.join().unwrap();

        let overlap_stop_gate = SyncGate::new();
        provider.next_stream_gates.lock().unwrap().stop = Some(overlap_stop_gate.clone());
        let handle = block_on(backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: Arc::new(PreferredPixelFormat::new()),
                previews: Arc::new(AttachedPreviews::new()),
            },
            Arc::new(|_| {}),
            Arc::new(|_| true),
        ))
        .unwrap();
        let overlap_stream = provider.active_stream.lock().unwrap().clone().unwrap();

        let mut async_stop = handle.stop();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(async_stop.as_mut().poll(&mut cx), Poll::Pending));
        overlap_stop_gate.wait_entered(1);
        assert!(!overlap_stream.stopped.load(Ordering::Acquire));

        let overlap_release = thread::spawn({
            let gate = overlap_stop_gate.clone();
            move || {
                gate.release(1);
            }
        });
        handle.stop_sync();
        assert!(overlap_stream.stopped.load(Ordering::Acquire));
        assert_eq!(overlap_stream.stop_calls.load(Ordering::Acquire), 1);
        block_on(async_stop).unwrap();
        overlap_release.join().unwrap();
    }

    fn tagged_bgra_frame(tag: u8) -> Vec<u8> {
        vec![tag; 4 * 2 * 4]
    }

    fn emit_tagged_frame(stream: &StubStreamState, tag: u8) {
        let bgra = tagged_bgra_frame(tag);
        let frame = Frame::new(4, 2, PixelFormat::Bgra(Plane::new(&bgra, 16, 4)))
            .unwrap()
            .with_timestamp(Duration::from_millis(16));
        (stream.callbacks.on_frame)(&frame);
    }

    #[test]
    fn linux_stop_failure_and_unplug_settle_waiting_ops_and_ignore_stale_replies() {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let backend = LinuxBackend::with_provider(BackendId::new(106), provider.clone());

        let handle = block_on(backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: Arc::new(PreferredPixelFormat::new()),
                previews: Arc::new(AttachedPreviews::new()),
            },
            Arc::new(|_| {}),
            Arc::new(|_| true),
        ))
        .unwrap();
        let stream = provider.active_stream.lock().unwrap().clone().unwrap();

        let reconfigure_gate = SyncGate::new();
        stream.gates.lock().unwrap().reconfigure = Some(reconfigure_gate.clone());
        let mut reconf_fut = handle.reconfigure(
            CameraFormat::new(640, 480, 15.0, 30.0),
            30.0,
            StabilizationMode::Off,
        );
        let mut zoom_fut = handle.set_zoom(2.5);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(reconf_fut.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(zoom_fut.as_mut().poll(&mut cx), Poll::Pending));
        reconfigure_gate.wait_entered(1);

        block_on(handle.stop()).unwrap();
        assert!(stream.stopped.load(Ordering::Acquire));
        assert_eq!(stream.stop_calls.load(Ordering::Acquire), 1);
        assert_eq!(block_on(reconf_fut).unwrap_err().code(), EIO);
        assert_eq!(block_on(zoom_fut).unwrap_err().code(), EIO);
        assert_eq!(block_on(handle.set_paused(true)).unwrap_err().code(), EIO);

        reconfigure_gate.release(1);
        assert_eq!(*stream.zoom.lock().unwrap(), 1.0);
        block_on(handle.stop()).unwrap();
        assert_eq!(stream.stop_calls.load(Ordering::Acquire), 1);

        let view_id = PreviewViewId::from_raw(930_001);
        preview_registry::register_view(view_id, || {});
        let previews = Arc::new(AttachedPreviews::new());
        previews.attach(crate::backend::PreviewAttachment {
            view_id,
            fit: CameraViewFit::Cover,
            mirror: CameraViewMirror::Auto,
        });
        let seen_errors = Arc::new(Mutex::new(Vec::new()));
        let seen_errors_obs = seen_errors.clone();
        let fail_handle = block_on(backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: Arc::new(PreferredPixelFormat::new()),
                previews,
            },
            Arc::new(move |event| {
                if let BackendSessionEvent::Error(error) = event {
                    seen_errors_obs.lock().unwrap().push(error);
                }
            }),
            Arc::new(|_| true),
        ))
        .unwrap();
        fail_handle.on_previews_changed();
        let fail_stream = provider.active_stream.lock().unwrap().clone().unwrap();
        let fail_reconf_gate = SyncGate::new();
        fail_stream.gates.lock().unwrap().reconfigure = Some(fail_reconf_gate.clone());
        let mut fail_reconf = fail_handle.reconfigure(
            CameraFormat::new(640, 480, 15.0, 30.0),
            30.0,
            StabilizationMode::Off,
        );
        assert!(matches!(fail_reconf.as_mut().poll(&mut cx), Poll::Pending));
        fail_reconf_gate.wait_entered(1);

        (fail_stream.callbacks.on_error)(CameraError::new(CameraErrorKind::Io, "stream failed"));
        assert_eq!(block_on(fail_reconf).unwrap_err().code(), EIO);
        assert_eq!(seen_errors.lock().unwrap().len(), 1);
        assert!(matches!(
            preview_registry::take_update(view_id),
            Some(preview_registry::PreviewUpdate::Clear)
        ));

        fail_handle.on_previews_changed();
        emit_tagged_frame(&fail_stream, 7);
        assert!(preview_registry::take_update(view_id).is_none());
        fail_reconf_gate.release(1);
        block_on(fail_handle.stop()).unwrap();
        assert!(fail_stream.stopped.load(Ordering::Acquire));

        let _guard = EngineContext::default()
            .with(ScopedBackend::new(backend.clone()))
            .enter();
        let session = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        let session_errors = Arc::new(Mutex::new(Vec::new()));
        let session_errors_cb = session_errors.clone();
        let _err_sub = session.on_error(move |err| {
            session_errors_cb.lock().unwrap().push(err.code);
        });
        block_on(session.start()).unwrap();
        let unplug_stream = provider.active_stream.lock().unwrap().clone().unwrap();
        let unplug_zoom_gate = SyncGate::new();
        unplug_stream.gates.lock().unwrap().zoom = Some(unplug_zoom_gate.clone());

        let mut pending_zoom = Box::pin(session.set_zoom(3.0));
        assert!(matches!(pending_zoom.as_mut().poll(&mut cx), Poll::Pending));
        unplug_zoom_gate.wait_entered(1);

        (unplug_stream.callbacks.on_error)(CameraError::new(
            CameraErrorKind::DeviceNotFound,
            "unplugged during control",
        ));
        assert_eq!(block_on(pending_zoom).unwrap_err().code(), ENOENT);
        assert_eq!(session.state(), CameraSessionState::Idle);
        assert_eq!(*session_errors.lock().unwrap(), vec![ENOENT]);
        assert!(unplug_stream.stopped.load(Ordering::Acquire));
        unplug_zoom_gate.release(1);

        let reentrant_stop_gate = SyncGate::new();
        let observer_gate = SyncGate::new();
        provider.next_stream_gates.lock().unwrap().stop = Some(reentrant_stop_gate.clone());
        let handle_slot: Arc<Mutex<Option<Arc<dyn CaptureHandle>>>> = Arc::new(Mutex::new(None));
        let handle_slot_obs = handle_slot.clone();
        let observer_gate_cb = observer_gate.clone();
        let observer_called = Arc::new(AtomicBool::new(false));
        let observer_called_cb = observer_called.clone();
        let reentrant_handle = block_on(backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: Arc::new(PreferredPixelFormat::new()),
                previews: Arc::new(AttachedPreviews::new()),
            },
            Arc::new(move |_| {
                observer_gate_cb.pause();
                if let Some(handle) = handle_slot_obs.lock().unwrap().clone() {
                    handle.stop_sync();
                }
                observer_called_cb.store(true, Ordering::Release);
            }),
            Arc::new(|_| true),
        ))
        .unwrap();
        *handle_slot.lock().unwrap() = Some(reentrant_handle.clone());
        let reentrant_stream = provider.active_stream.lock().unwrap().clone().unwrap();

        let callback_thread = thread::spawn({
            let stream = reentrant_stream.clone();
            move || {
                (stream.callbacks.on_error)(CameraError::new(
                    CameraErrorKind::Io,
                    "error racing with async stop",
                ));
            }
        });
        observer_gate.wait_entered(1);

        let async_stop_future = reentrant_handle.stop();
        reentrant_stop_gate.wait_entered(1);

        observer_gate.release(1);
        callback_thread.join().unwrap();
        assert!(observer_called.load(Ordering::Acquire));
        assert!(!reentrant_stream.stopped.load(Ordering::Acquire));

        reentrant_stop_gate.release(1);
        block_on(async_stop_future).unwrap();
        assert!(reentrant_stream.stopped.load(Ordering::Acquire));
        assert_eq!(reentrant_stream.stop_calls.load(Ordering::Acquire), 1);

        preview_registry::unregister_view(view_id);
    }

    fn poll_until_gate_entered<F: Future + Unpin>(
        future: &mut F,
        gate: &SyncGate,
        expected: usize,
    ) {
        let current = thread::current();
        let waker = Waker::from(Arc::new(ThreadWaker(current.clone())));
        let mut cx = Context::from_waker(&waker);
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            if gate.entered() >= expected {
                return;
            }
            match Pin::new(&mut *future).poll(&mut cx) {
                Poll::Pending => {}
                Poll::Ready(_) => panic!(
                    "future resolved before SyncGate entry #{expected} (saw {})",
                    gate.entered()
                ),
            }
            if gate.register_entry_wakeup(expected, current.clone()) {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out driving future to SyncGate entry #{expected} (saw {})",
                gate.entered()
            );
            thread::park_timeout(remaining);
        }
    }

    #[test]
    fn linux_unplug_and_cancelled_or_superseded_start_settle_and_never_reattach_preview() {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let backend = LinuxBackend::with_provider(BackendId::new(107), provider.clone());
        let _guard = EngineContext::default()
            .with(ScopedBackend::new(backend.clone()))
            .enter();

        let unplug_open_gate = SyncGate::new();
        *provider.open_gate.lock().unwrap() = Some(unplug_open_gate.clone());
        let session = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        let session_errors = Arc::new(Mutex::new(Vec::new()));
        let session_errors_cb = session_errors.clone();
        let _err_sub = session.on_error(move |err| {
            session_errors_cb.lock().unwrap().push(err.code);
        });
        let lent_frames = Arc::new(AtomicUsize::new(0));
        let lent_frames_cb = lent_frames.clone();
        let _frame_sub = session.on_frame(move |_| {
            lent_frames_cb.fetch_add(1, Ordering::Relaxed);
        });

        let mut start_fut = Box::pin(session.start());
        poll_until_gate_entered(&mut start_fut, &unplug_open_gate, 1);
        assert_eq!(session.state(), CameraSessionState::Starting);

        provider.emit_devices(Vec::new());
        assert_eq!(session.state(), CameraSessionState::Idle);
        assert_eq!(*session_errors.lock().unwrap(), vec![ENOENT]);
        assert!(block_on(start_fut).is_err());

        unplug_open_gate.release(1);
        let stale_unplugged = wait_for_opened_stream(&provider, 0);
        wait_for_stream_stopped(&stale_unplugged);
        emit_tagged_frame(&stale_unplugged, 9);
        assert_eq!(lent_frames.load(Ordering::Relaxed), 0);
        assert_eq!(session.state(), CameraSessionState::Idle);
        assert_eq!(*session_errors.lock().unwrap(), vec![ENOENT]);

        provider.emit_devices(vec![sample_device("v4l2:usb-0")]);
        let view_id = PreviewViewId::from_raw(930_002);
        preview_registry::register_view(view_id, || {});
        let previews = Arc::new(AttachedPreviews::new());
        previews.attach(crate::backend::PreviewAttachment {
            view_id,
            fit: CameraViewFit::Cover,
            mirror: CameraViewMirror::Auto,
        });

        let drop_open_gate = SyncGate::new();
        *provider.open_gate.lock().unwrap() = Some(drop_open_gate.clone());
        let mut dropped_start = backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: Arc::new(PreferredPixelFormat::new()),
                previews: previews.clone(),
            },
            Arc::new(|_| {}),
            Arc::new(|_| true),
        );
        poll_until_gate_entered(&mut dropped_start, &drop_open_gate, 1);
        drop(dropped_start);

        *provider.open_gate.lock().unwrap() = None;
        let active_handle = block_on(backend.start_capture(
            CaptureStartRequest {
                device_id: "v4l2:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: Arc::new(PreferredPixelFormat::new()),
                previews: previews.clone(),
            },
            Arc::new(|_| {}),
            Arc::new(|_| true),
        ))
        .unwrap();
        active_handle.on_previews_changed();
        let active_stream = provider.active_stream.lock().unwrap().clone().unwrap();
        emit_tagged_frame(&active_stream, 2);
        match preview_registry::take_update(view_id) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 2),
            other => panic!("expected active frame 2, got {other:?}"),
        }

        let count_before_stale = provider.opened_streams.lock().unwrap().len();
        drop_open_gate.release(1);
        let stale_dropped = wait_for_opened_stream(&provider, count_before_stale);
        wait_for_stream_stopped(&stale_dropped);
        emit_tagged_frame(&stale_dropped, 9);
        assert!(preview_registry::take_update(view_id).is_none());

        emit_tagged_frame(&active_stream, 3);
        match preview_registry::take_update(view_id) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 3),
            other => panic!("expected active frame 3 after stale open settled, got {other:?}"),
        }
        block_on(active_handle.stop()).unwrap();
        let _ = preview_registry::take_update(view_id);

        let superseded_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        let (_, _, preview_handle) = superseded_session.attach_preview(
            view_id,
            CameraViewFit::Cover,
            CameraViewMirror::Auto,
        );

        let superseded_open_gate = SyncGate::new();
        *provider.open_gate.lock().unwrap() = Some(superseded_open_gate.clone());
        let mut stale_start = Box::pin(superseded_session.start());
        poll_until_gate_entered(&mut stale_start, &superseded_open_gate, 1);
        assert_eq!(superseded_session.state(), CameraSessionState::Starting);

        block_on(superseded_session.stop()).unwrap();
        assert_eq!(superseded_session.state(), CameraSessionState::Idle);

        *provider.open_gate.lock().unwrap() = None;
        block_on(superseded_session.start()).unwrap();
        assert_eq!(superseded_session.state(), CameraSessionState::Running);
        let current_stream = provider.active_stream.lock().unwrap().clone().unwrap();
        emit_tagged_frame(&current_stream, 4);
        match preview_registry::take_update(view_id) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 4),
            other => panic!("expected current frame 4, got {other:?}"),
        }

        let count_before_superseded = provider.opened_streams.lock().unwrap().len();
        superseded_open_gate.release(1);
        assert!(block_on(stale_start).is_err());
        let stale_superseded = wait_for_opened_stream(&provider, count_before_superseded);
        wait_for_stream_stopped(&stale_superseded);

        assert_eq!(superseded_session.state(), CameraSessionState::Running);
        assert!(preview_registry::take_update(view_id).is_none());
        emit_tagged_frame(&current_stream, 5);
        match preview_registry::take_update(view_id) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 5),
            other => panic!("expected current frame 5 after superseded start, got {other:?}"),
        }

        block_on(superseded_session.close());
        preview_handle.detach();
        preview_registry::unregister_view(view_id);
    }

    fn wait_for_opened_stream(provider: &StubProvider, index: usize) -> Arc<StubStreamState> {
        let deadline = Instant::now() + TEST_TIMEOUT;
        let mut opened = provider.opened_streams.lock().unwrap();
        loop {
            if let Some(stream) = opened.get(index).cloned() {
                return stream;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for opened stream #{index}"
            );
            let (next, _) = provider
                .opened_signal
                .wait_timeout(opened, remaining)
                .unwrap();
            opened = next;
        }
    }

    fn wait_for_stream_stopped(stream: &StubStreamState) {
        let deadline = Instant::now() + TEST_TIMEOUT;
        let mut done = stream.stop_signal.0.lock().unwrap();
        while !*done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for stale stream stop"
            );
            let (next, _) = stream.stop_signal.1.wait_timeout(done, remaining).unwrap();
            done = next;
        }
    }

    #[test]
    fn linux_ebusy_enoent_retry_reopen_view_handoff_and_frame_lending() {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let backend = LinuxBackend::with_provider(BackendId::new(108), provider.clone());
        let _guard = EngineContext::default()
            .with(ScopedBackend::new(backend))
            .enter();

        let missing =
            CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-missing"));
        assert_eq!(block_on(missing.start()).unwrap_err().code(), ENOENT);
        assert_eq!(missing.state(), CameraSessionState::Idle);

        provider.emit_devices(vec![
            sample_device("v4l2:usb-0"),
            sample_device("v4l2:usb-missing"),
        ]);
        block_on(missing.start()).unwrap();
        assert_eq!(missing.state(), CameraSessionState::Running);
        block_on(missing.close());

        *provider.next_open_error.lock().unwrap() = Some(CameraError::new(
            CameraErrorKind::Busy,
            "camera device busy",
        ));
        let primary = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        assert_eq!(block_on(primary.start()).unwrap_err().code(), EBUSY);
        assert_eq!(primary.state(), CameraSessionState::Idle);

        block_on(primary.start()).unwrap();
        assert_eq!(primary.state(), CameraSessionState::Running);

        let opens_before_competing = provider.opened_requests.lock().unwrap().len();
        let competing = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        assert_eq!(block_on(competing.start()).unwrap_err().code(), EBUSY);
        assert_eq!(
            provider.opened_requests.lock().unwrap().len(),
            opens_before_competing
        );
        assert_eq!(primary.state(), CameraSessionState::Running);

        let view_a = PreviewViewId::from_raw(930_003);
        let view_b = PreviewViewId::from_raw(930_004);
        preview_registry::register_view(view_a, || {});
        preview_registry::register_view(view_b, || {});
        let (_, _, handle_a) =
            primary.attach_preview(view_a, CameraViewFit::Cover, CameraViewMirror::Auto);

        let lent = Arc::new(AtomicUsize::new(0));
        let lent_cb = lent.clone();
        let frame_sub = primary.on_frame_with(
            crate::FrameConsumerOptions::new().with_pixel_format(PixelFormatKind::Nv12),
            move |frame| {
                assert_eq!(frame.width(), 4);
                assert_eq!(frame.height(), 2);
                lent_cb.fetch_add(1, Ordering::Relaxed);
            },
        );
        let stream = provider.active_stream.lock().unwrap().clone().unwrap();
        emit_tagged_frame(&stream, 11);
        assert_eq!(lent.load(Ordering::Relaxed), 1);
        assert_eq!(
            *stream.preferred_formats.lock().unwrap(),
            vec![Some(PixelFormatKind::Nv12)]
        );
        match preview_registry::take_update(view_a) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 11),
            other => panic!("expected preview frame 11 on view_a, got {other:?}"),
        }

        let (_, _, handle_b) =
            primary.attach_preview(view_b, CameraViewFit::Contain, CameraViewMirror::Auto);
        match preview_registry::take_update(view_b) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 11),
            other => panic!("expected warm handoff frame 11 on view_b, got {other:?}"),
        }

        handle_a.detach();
        assert!(matches!(
            preview_registry::take_update(view_a),
            Some(preview_registry::PreviewUpdate::Clear)
        ));
        emit_tagged_frame(&stream, 12);
        match preview_registry::take_update(view_b) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 12),
            other => panic!("expected live frame 12 on view_b, got {other:?}"),
        }

        block_on(primary.pause()).unwrap();
        emit_tagged_frame(&stream, 13);
        assert_eq!(lent.load(Ordering::Relaxed), 2);
        assert!(preview_registry::take_update(view_b).is_none());

        block_on(primary.resume()).unwrap();
        emit_tagged_frame(&stream, 14);
        assert_eq!(lent.load(Ordering::Relaxed), 3);
        match preview_registry::take_update(view_b) {
            Some(preview_registry::PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 14),
            other => panic!("expected resumed frame 14 on view_b, got {other:?}"),
        }

        provider.emit_devices(Vec::new());
        assert_eq!(primary.state(), CameraSessionState::Idle);
        assert!(stream.stopped.load(Ordering::Acquire));

        provider.emit_devices(vec![sample_device("v4l2:usb-0")]);
        block_on(primary.start()).unwrap();
        assert_eq!(primary.state(), CameraSessionState::Running);

        block_on(primary.stop()).unwrap();
        assert_eq!(primary.state(), CameraSessionState::Idle);

        block_on(competing.start()).unwrap();
        assert_eq!(competing.state(), CameraSessionState::Running);
        block_on(competing.close());

        let reopened = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        block_on(reopened.start()).unwrap();
        reopened.close_sync();

        let final_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        block_on(final_session.start()).unwrap();
        drop(final_session);

        block_on(primary.start()).unwrap();
        block_on(primary.close());

        drop(frame_sub);
        handle_b.detach();
        preview_registry::unregister_view(view_a);
        preview_registry::unregister_view(view_b);
    }

    #[component]
    fn SupersededDiscardProbe() -> impl IntoElement {
        let session = CameraSession::new(CameraSessionConfig::new().with_device_id("v4l2:usb-0"));
        let clicks = signal(0u32);
        let outcome = signal(SharedString::from("idle"));

        let start_session = session.clone();
        let stop_session = session.clone();
        let _keep_session = stored(session);

        nsh_core::element::desktop::window()
            .id("main")
            .content(move || {
                let start_session = start_session.clone();
                let stop_session = stop_session.clone();
                view()
                    .flex_1()
                    .child(text(move || {
                        format!("clicks:{};outcome:{}", clicks.get(), outcome.get())
                    }))
                    .child(
                        view()
                            .test_id("tick")
                            .on_press(move || clicks.update(|n| *n += 1))
                            .child(text("Tick")),
                    )
                    .child(
                        view()
                            .test_id("start")
                            .on_press(move || {
                                let session = start_session.clone();
                                outcome.set(SharedString::from("starting"));
                                spawn(async move {
                                    let next = match session.start().await {
                                        Ok(()) => "started",
                                        Err(_) => "discarded",
                                    };
                                    outcome.set(SharedString::from(next));
                                });
                            })
                            .child(text("Start")),
                    )
                    .child(
                        view()
                            .test_id("stop")
                            .on_press(move || {
                                let session = stop_session.clone();
                                spawn(async move {
                                    let _ = session.stop().await;
                                });
                            })
                            .child(text("Stop")),
                    )
            })
    }

    #[test]
    fn linux_superseded_start_discard_stops_stale_stream_off_engine_thread() -> Result<(), String> {
        let provider = StubProvider::new(vec![sample_device("v4l2:usb-0")]);
        let open_gate = SyncGate::new();
        let stale_stop_gate = SyncGate::new();
        *provider.open_gate.lock().unwrap() = Some(open_gate.clone());
        provider.next_stream_gates.lock().unwrap().stop = Some(stale_stop_gate.clone());

        let backend = LinuxBackend::with_provider(BackendId::new(109), provider.clone());
        let mut app = Headless::start(EngineConfig {
            context: EngineContext::default().with(ScopedBackend::new(backend)),
            ..EngineConfig::new(Root::of::<SupersededDiscardProbe>())
        })
        .map_err(|error| error.to_string())?;

        app.wait_for("text:clicks:0;outcome:idle")?;
        app.press("id:start")?;
        open_gate.wait_entered(1);

        app.press("id:stop")?;
        app.press("id:tick")?;
        app.wait_for("text:clicks:1;outcome:starting")?;

        open_gate.release(1);
        stale_stop_gate.wait_entered(1);
        app.press("id:tick")?;
        app.wait_for("text:clicks:2;outcome:starting")?;

        stale_stop_gate.release(1);
        app.wait_for("text:clicks:2;outcome:discarded")?;

        let stale_stream = provider.opened_streams.lock().unwrap()[0].clone();
        assert!(stale_stream.stopped.load(Ordering::Acquire));
        assert_eq!(stale_stream.stop_calls.load(Ordering::Acquire), 1);
        Ok(())
    }
}
