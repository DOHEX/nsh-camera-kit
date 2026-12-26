use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::future::ready;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Duration;

use ndk_sys as sys;

use super::cameras::Cameras;
use super::controls::{self, Controls, FocusTrigger};
use super::device::DeviceProfile;
use super::display;
use super::ndk::{
    CaptureRequest, Owned, Registration, YUV_420_888, camera_status, io_error, media_status,
    output_target, session_output,
};
use super::surfaces::{self, PreviewContent, PreviewSurface, PreviewTexture};
use super::worker::Worker;
use crate::backend::{
    AttachedPreviews, BackendFuture, BackendSessionEvent, BackendSubscription, CaptureHandle,
    CaptureStartRequest, FrameSink, SessionEventObserver,
};
use crate::error::{CameraError, CameraErrorKind};
use crate::frame::{ColorRange, Frame, PixelFormat, Plane, Rotation};
use crate::types::{
    CameraFacing, CameraFormat, ExposureMode, FocusMode, InterruptionReason, NormalizedPoint,
    StabilizationMode, TorchMode,
};

const MAX_IMAGES: i32 = 4;
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const DEVICE_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const DETACH_TIMEOUT: Duration = Duration::from_secs(2);
const NO_VIEW: u64 = 0;

static NEXT_CONTEXT: AtomicU64 = AtomicU64::new(1);
static CAPTURES: LazyLock<Mutex<HashMap<u64, Weak<CaptureShared>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static SESSIONS: LazyLock<Mutex<HashMap<u64, Arc<SessionClosed>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static HELD_DEVICES: LazyLock<(Mutex<HashMap<String, u64>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(HashMap::new()), Condvar::new()));

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn next_context() -> u64 {
    NEXT_CONTEXT.fetch_add(1, Ordering::Relaxed)
}

fn context_pointer(id: u64) -> *mut c_void {
    ptr::without_provenance_mut(id as usize)
}

fn context_id(context: *mut c_void) -> u64 {
    context.addr() as u64
}

fn capture_for(context: *mut c_void) -> Option<Arc<CaptureShared>> {
    lock(&CAPTURES)
        .get(&context_id(context))
        .and_then(Weak::upgrade)
}

struct DeviceHold {
    camera_id: String,
    token: u64,
}

impl DeviceHold {
    fn acquire(camera_id: &str) -> Self {
        let (held, released) = &*HELD_DEVICES;
        let guard = lock(held);
        let (mut guard, timeout) = released
            .wait_timeout_while(guard, DEVICE_RELEASE_TIMEOUT, |held| {
                held.contains_key(camera_id)
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if timeout.timed_out() {
            log::warn!(
                "nsh-camera-kit: camera {camera_id} is still being released; opening it anyway"
            );
        }
        let token = next_context();
        guard.insert(camera_id.to_owned(), token);
        Self {
            camera_id: camera_id.to_owned(),
            token,
        }
    }
}

impl Drop for DeviceHold {
    fn drop(&mut self) {
        let (held, released) = &*HELD_DEVICES;
        let mut held = lock(held);
        if held.get(&self.camera_id) == Some(&self.token) {
            held.remove(&self.camera_id);
        }
        drop(held);
        released.notify_all();
    }
}

#[derive(Default)]
struct SessionClosed {
    closed: Mutex<bool>,
    signal: Condvar,
}

impl SessionClosed {
    fn mark(&self) {
        *lock(&self.closed) = true;
        self.signal.notify_all();
    }

    fn wait(&self) -> bool {
        let guard = lock(&self.closed);
        let (guard, _) = self
            .signal
            .wait_timeout_while(guard, SESSION_CLOSE_TIMEOUT, |closed| !*closed)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard
    }
}

struct Session {
    session: Option<Owned<sys::ACameraCaptureSession>>,
    _container: Owned<sys::ACaptureSessionOutputContainer>,
    _callbacks: Registration<sys::ACameraCaptureSession_stateCallbacks>,
    closed: Arc<SessionClosed>,
    token: u64,
}

impl Session {
    fn create(
        device: &Owned<sys::ACameraDevice>,
        outputs: &[&Owned<sys::ACaptureSessionOutput>],
    ) -> Result<Self, CameraError> {
        let mut container = ptr::null_mut();
        // SAFETY: `container` receives an owned output container.
        camera_status(
            unsafe { sys::ACaptureSessionOutputContainer_create(&mut container) },
            "ACaptureSessionOutputContainer_create",
        )?;
        // SAFETY: a container the call above returned, freed once by its free function.
        let container = unsafe { Owned::new(container, sys::ACaptureSessionOutputContainer_free) }
            .ok_or_else(|| io_error("ACaptureSessionOutputContainer_create returned null"))?;
        for output in outputs {
            // SAFETY: the container and the output are live.
            camera_status(
                unsafe {
                    sys::ACaptureSessionOutputContainer_add(container.as_ptr(), output.as_ptr())
                },
                "ACaptureSessionOutputContainer_add",
            )?;
        }
        let token = next_context();
        let closed = Arc::new(SessionClosed::default());
        lock(&SESSIONS).insert(token, closed.clone());
        let callbacks = Registration::new(sys::ACameraCaptureSession_stateCallbacks {
            context: context_pointer(token),
            onClosed: Some(session_closed),
            onReady: None,
            onActive: None,
        });
        let mut session = ptr::null_mut();
        // SAFETY: the device and the container are live, and the callbacks carry only a token
        // that `session_closed` looks up, so a late callback reads no freed memory.
        let created = camera_status(
            unsafe {
                sys::ACameraDevice_createCaptureSession(
                    device.as_ptr(),
                    container.as_ptr(),
                    callbacks.as_ptr(),
                    &mut session,
                )
            },
            "ACameraDevice_createCaptureSession",
        );
        if let Err(error) = created {
            lock(&SESSIONS).remove(&token);
            return Err(error);
        }
        // SAFETY: a session the call above returned, closed once by `ACameraCaptureSession_close`.
        let session = unsafe { Owned::new(session, sys::ACameraCaptureSession_close) };
        if session.is_none() {
            lock(&SESSIONS).remove(&token);
            return Err(io_error("ACameraDevice_createCaptureSession returned null"));
        }
        Ok(Self {
            session,
            _container: container,
            _callbacks: callbacks,
            closed,
            token,
        })
    }

    fn as_ptr(&self) -> *mut sys::ACameraCaptureSession {
        self.session.as_ref().map_or(ptr::null_mut(), Owned::as_ptr)
    }

    fn repeat(&self, request: &CaptureRequest) -> Result<(), CameraError> {
        let mut requests = [request.as_ptr()];
        // SAFETY: the session and the request are live; the NDK copies the request list.
        camera_status(
            unsafe {
                sys::ACameraCaptureSession_setRepeatingRequest(
                    self.as_ptr(),
                    ptr::null_mut(),
                    1,
                    requests.as_mut_ptr(),
                    ptr::null_mut(),
                )
            },
            "ACameraCaptureSession_setRepeatingRequest",
        )
    }

    fn capture_once(&self, request: &CaptureRequest) -> Result<(), CameraError> {
        let mut requests = [request.as_ptr()];
        // SAFETY: the session and the request are live; the NDK copies the request list.
        camera_status(
            unsafe {
                sys::ACameraCaptureSession_capture(
                    self.as_ptr(),
                    ptr::null_mut(),
                    1,
                    requests.as_mut_ptr(),
                    ptr::null_mut(),
                )
            },
            "ACameraCaptureSession_capture",
        )
    }

    fn stop_repeating(&self) {
        // SAFETY: the session is live; stopping a session without a repeating request is a no-op.
        unsafe { sys::ACameraCaptureSession_stopRepeating(self.as_ptr()) };
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            // SAFETY: the session is live until it is closed below.
            unsafe { sys::ACameraCaptureSession_stopRepeating(session.as_ptr()) };
            let session = session.into_raw();
            // SAFETY: `into_raw` handed over the only owner of the live session.
            unsafe { sys::ACameraCaptureSession_close(session) };
            if !self.closed.wait() {
                log::warn!("nsh-camera-kit: a capture session did not report onClosed in time");
            }
        }
        lock(&SESSIONS).remove(&self.token);
    }
}

struct PreviewOutput {
    output: Owned<sys::ACaptureSessionOutput>,
    _surface: PreviewSurface,
}

struct PreviewLink {
    view_id: u64,
    generation: u64,
    target: Owned<sys::ACameraOutputTarget>,
    output: PreviewOutput,
}

impl PreviewLink {
    fn new(
        view_id: u64,
        texture: PreviewTexture,
        format: CameraFormat,
    ) -> Result<Self, CameraError> {
        let surface = nsh::with_env(|env| {
            PreviewSurface::new(env, &texture.texture, format.width, format.height)
        })
        .map_err(|error| io_error(format!("the preview surface was not created: {error}")))?;
        let output = session_output(surface.window())?;
        let target = output_target(surface.window())?;
        Ok(Self {
            view_id,
            generation: texture.generation,
            target,
            output: PreviewOutput {
                output,
                _surface: surface,
            },
        })
    }
}

struct ReaderOutput {
    output: Owned<sys::ACaptureSessionOutput>,
    reader: Owned<sys::AImageReader>,
    _listener: Registration<sys::AImageReader_ImageListener>,
}

struct ReleasedStreams {
    _preview: Option<PreviewOutput>,
    _reader: ReaderOutput,
}

struct Streams {
    session: Option<Session>,
    request: CaptureRequest,
    reader_target: Owned<sys::ACameraOutputTarget>,
    preview: Option<PreviewLink>,
    reader: ReaderOutput,
    format: CameraFormat,
}

impl Streams {
    fn build(
        shared: &CaptureShared,
        device: &Owned<sys::ACameraDevice>,
        state: &CaptureState,
    ) -> Result<Self, CameraError> {
        let format = state.format;
        let mut listener = Registration::new(sys::AImageReader_ImageListener {
            context: context_pointer(shared.id),
            onImageAvailable: Some(image_available),
        });
        let mut reader = ptr::null_mut();
        // SAFETY: `reader` receives an owned reader for a size the device lists for YUV_420_888.
        media_status(
            unsafe {
                sys::AImageReader_new(
                    format.width as i32,
                    format.height as i32,
                    YUV_420_888,
                    MAX_IMAGES,
                    &mut reader,
                )
            },
            "AImageReader_new",
        )?;
        // SAFETY: a reader the call above returned, freed once by `AImageReader_delete`.
        let reader = unsafe { Owned::new(reader, sys::AImageReader_delete) }
            .ok_or_else(|| io_error("AImageReader_new returned null"))?;
        // SAFETY: the reader is live and the listener carries only the capture's context id,
        // which `image_available` looks up, so a late callback reads no freed memory.
        media_status(
            unsafe { sys::AImageReader_setImageListener(reader.as_ptr(), listener.as_mut_ptr()) },
            "AImageReader_setImageListener",
        )?;
        let mut reader_window = ptr::null_mut();
        // SAFETY: the reader is live; the window it returns stays owned by the reader.
        media_status(
            unsafe { sys::AImageReader_getWindow(reader.as_ptr(), &mut reader_window) },
            "AImageReader_getWindow",
        )?;
        let reader_output = session_output(reader_window)?;
        let reader_target = output_target(reader_window)?;
        let request = CaptureRequest::new(device.as_ptr())?;
        request.add_target(&reader_target)?;
        let preview = shared.desired_view().and_then(|(view_id, texture)| {
            PreviewLink::new(view_id, texture, format)
                .inspect_err(|error| log::warn!("nsh-camera-kit: {error}"))
                .ok()
        });
        if let Some(link) = &preview {
            request.add_target(&link.target)?;
        }
        controls::apply(
            &request,
            &shared.profile,
            format,
            &state.controls,
            FocusTrigger::Idle,
        )?;
        let mut outputs = vec![&reader_output];
        outputs.extend(preview.as_ref().map(|link| &link.output.output));
        let session = Session::create(device, &outputs)?;
        if !state.paused {
            session.repeat(&request)?;
            hold_focus(&session, &request, &shared.profile, format, &state.controls)?;
        }
        Ok(Self {
            session: Some(session),
            request,
            reader_target,
            preview,
            reader: ReaderOutput {
                output: reader_output,
                reader,
                _listener: listener,
            },
            format,
        })
    }

    fn linked_view(&self) -> Option<(u64, u64)> {
        self.preview
            .as_ref()
            .map(|link| (link.view_id, link.generation))
    }

    fn replace_preview(
        &mut self,
        device: &Owned<sys::ACameraDevice>,
        next: Option<PreviewLink>,
        paused: bool,
    ) -> Result<(), CameraError> {
        if let Some(session) = &self.session {
            session.stop_repeating();
        }
        let mut outputs = vec![&self.reader.output];
        outputs.extend(next.as_ref().map(|link| &link.output.output));
        let session = Session::create(device, &outputs)?;
        drop(self.session.replace(session));
        let previous = std::mem::replace(&mut self.preview, next);
        if let Some(previous) = &previous {
            self.request.remove_target(&previous.target);
        }
        if let Some(link) = &self.preview {
            self.request.add_target(&link.target)?;
        }
        drop(previous);
        if !paused && let Some(session) = &self.session {
            session.repeat(&self.request)?;
        }
        Ok(())
    }

    fn close(self) -> ReleasedStreams {
        // SAFETY: the reader is live; a null listener unregisters the image callback.
        unsafe { sys::AImageReader_setImageListener(self.reader.reader.as_ptr(), ptr::null_mut()) };
        let Self {
            session,
            request,
            reader_target,
            preview,
            reader,
            ..
        } = self;
        drop(session);
        drop(request);
        drop(reader_target);
        ReleasedStreams {
            _preview: preview.map(|link| link.output),
            _reader: reader,
        }
    }
}

struct Hardware {
    streams: Option<Streams>,
    device: Owned<sys::ACameraDevice>,
    _callbacks: Registration<sys::ACameraDevice_StateCallbacks>,
    released: Option<ReleasedStreams>,
    _hold: DeviceHold,
}

impl Hardware {
    fn open(shared: &CaptureShared, state: &CaptureState) -> Result<Self, CameraError> {
        let hold = DeviceHold::acquire(&shared.camera_id);
        let mut callbacks = Registration::new(sys::ACameraDevice_StateCallbacks {
            context: context_pointer(shared.id),
            onDisconnected: Some(device_disconnected),
            onError: Some(device_error),
        });
        let mut device = ptr::null_mut();
        // SAFETY: the manager is live, the id is NUL-terminated, and the callbacks carry only
        // the capture's context id, which the callbacks look up.
        camera_status(
            unsafe {
                sys::ACameraManager_openCamera(
                    shared.cameras.manager().as_ptr(),
                    shared.profile.id.as_ptr(),
                    callbacks.as_mut_ptr(),
                    &mut device,
                )
            },
            "ACameraManager_openCamera",
        )?;
        // SAFETY: a device the call above opened, closed once by `close_device`.
        let device = unsafe { Owned::new(device, close_device) }
            .ok_or_else(|| io_error("ACameraManager_openCamera returned null"))?;
        let streams = Streams::build(shared, &device, state)?;
        Ok(Self {
            streams: Some(streams),
            device,
            _callbacks: callbacks,
            released: None,
            _hold: hold,
        })
    }

    fn release_streams(&mut self) {
        if let Some(streams) = self.streams.take() {
            drop(streams.close());
        }
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        self.released = self.streams.take().map(Streams::close);
    }
}

struct CaptureState {
    format: CameraFormat,
    controls: Controls,
    paused: bool,
    stopped: bool,
    hardware: Option<Hardware>,
    recovery: Option<BackendSubscription>,
    watches: Vec<BackendSubscription>,
}

impl CaptureState {
    fn streams(&self) -> Option<&Streams> {
        self.hardware
            .as_ref()
            .and_then(|hardware| hardware.streams.as_ref())
    }
}

pub(crate) struct CaptureShared {
    id: u64,
    camera_id: String,
    cameras: &'static Cameras,
    profile: Arc<DeviceProfile>,
    observer: SessionEventObserver,
    frames: FrameSink,
    previews: Arc<AttachedPreviews>,
    worker: Worker,
    rotation: AtomicU8,
    linked_view: AtomicU64,
    invalid_reported: AtomicBool,
    state: Mutex<CaptureState>,
}

impl CaptureShared {
    fn lock(&self) -> MutexGuard<'_, CaptureState> {
        lock(&self.state)
    }

    fn rotation(&self) -> Rotation {
        rotation_of(self.rotation.load(Ordering::Acquire))
    }

    fn display_rotated(&self, display_degrees: i32) {
        let next = frame_quarter_turns(&self.profile, display_degrees);
        if self.rotation.swap(next, Ordering::AcqRel) != next {
            (self.observer)(BackendSessionEvent::RotationChanged(rotation_of(next)));
        }
    }

    fn desired_view(&self) -> Option<(u64, PreviewTexture)> {
        self.previews
            .snapshot()
            .iter()
            .rev()
            .find_map(|attachment| {
                let view_id = attachment.view_id.as_u64();
                surfaces::texture(view_id).map(|texture| (view_id, texture))
            })
    }

    fn content(&self, format: CameraFormat) -> PreviewContent {
        PreviewContent {
            width: format.width,
            height: format.height,
            sensor_orientation: self.profile.sensor_orientation,
            facing: self.profile.facing,
        }
    }

    fn publish_link(&self, state: &CaptureState) {
        let linked = state.streams().and_then(|streams| {
            streams
                .linked_view()
                .map(|(view_id, _)| (view_id, streams.format))
        });
        self.linked_view.store(
            linked.map_or(NO_VIEW, |(view_id, _)| view_id),
            Ordering::Release,
        );
        if let Some((view_id, format)) = linked {
            surfaces::show(view_id, self.content(format));
        }
    }

    fn sync_preview(&self) {
        let mut state = self.lock();
        if state.stopped {
            return;
        }
        let paused = state.paused;
        let Some(hardware) = state.hardware.as_mut() else {
            return;
        };
        let Some(streams) = hardware.streams.as_mut() else {
            return;
        };
        let desired = self.desired_view();
        let wanted = desired
            .as_ref()
            .map(|(view_id, texture)| (*view_id, texture.generation));
        if wanted == streams.linked_view() {
            return;
        }
        let format = streams.format;
        let next = desired.and_then(|(view_id, texture)| {
            PreviewLink::new(view_id, texture, format)
                .inspect_err(|error| log::warn!("nsh-camera-kit: {error}"))
                .ok()
        });
        let switched = streams.replace_preview(&hardware.device, next, paused);
        self.publish_link(&state);
        drop(state);
        if let Err(error) = switched {
            (self.observer)(BackendSessionEvent::Error(error));
        }
    }

    fn texture_changed(self: &Arc<Self>, view_id: u64) {
        let showing = self.linked_view.load(Ordering::Acquire) == view_id;
        let attached = self
            .previews
            .snapshot()
            .iter()
            .any(|attachment| attachment.view_id.as_u64() == view_id);
        if !showing && !attached {
            return;
        }
        let shared = self.clone();
        if showing && surfaces::texture(view_id).is_none() {
            let switched = self
                .worker
                .run_blocking(DETACH_TIMEOUT, move || shared.sync_preview());
            if switched.is_none() {
                log::warn!(
                    "nsh-camera-kit: the preview did not detach from a destroyed view in time"
                );
            }
            return;
        }
        self.worker.post(move || shared.sync_preview());
    }

    fn commit(&self, state: &mut CaptureState, trigger: FocusTrigger) -> Result<(), CameraError> {
        let paused = state.paused;
        let controls = state.controls;
        let Some(streams) = state.streams() else {
            return Ok(());
        };
        controls::apply(
            &streams.request,
            &self.profile,
            streams.format,
            &controls,
            FocusTrigger::Idle,
        )?;
        let Some(session) = streams.session.as_ref().filter(|_| !paused) else {
            return Ok(());
        };
        session.repeat(&streams.request)?;
        trigger_focus(
            session,
            &streams.request,
            &self.profile,
            streams.format,
            &controls,
            trigger,
        )
    }

    fn control<T: Send + 'static>(
        self: &Arc<Self>,
        update: impl FnOnce(&CaptureShared, &mut CaptureState) -> Result<(T, FocusTrigger), CameraError>
        + Send
        + 'static,
    ) -> BackendFuture<Result<T, CameraError>> {
        let shared = self.clone();
        self.worker.run(move || {
            let mut state = shared.lock();
            let (value, trigger) = update(&shared, &mut state)?;
            shared.commit(&mut state, trigger)?;
            Ok(value)
        })
    }

    fn set_paused(&self, paused: bool) -> Result<(), CameraError> {
        let mut state = self.lock();
        state.paused = paused;
        let Some(streams) = state.streams() else {
            return Ok(());
        };
        let Some(session) = streams.session.as_ref() else {
            return Ok(());
        };
        if paused {
            session.stop_repeating();
            return Ok(());
        }
        session.repeat(&streams.request)?;
        hold_focus(
            session,
            &streams.request,
            &self.profile,
            streams.format,
            &state.controls,
        )
    }

    fn reconfigure(
        &self,
        format: CameraFormat,
        fps: f64,
        stabilization: StabilizationMode,
    ) -> Result<StabilizationMode, CameraError> {
        let mut state = self.lock();
        state.controls.fps = fps;
        state.controls.stabilization = stabilization;
        let effective = state.controls.effective_stabilization(&self.profile);
        let resized = state.format.width != format.width || state.format.height != format.height;
        state.format = format;
        if !resized {
            self.commit(&mut state, FocusTrigger::Idle)?;
            return Ok(effective);
        }
        if let Some(hardware) = state.hardware.as_mut() {
            hardware.release_streams();
        }
        let rebuilt = state
            .hardware
            .as_ref()
            .map(|hardware| Streams::build(self, &hardware.device, &state))
            .transpose();
        match rebuilt {
            Ok(streams) => {
                if let Some(hardware) = state.hardware.as_mut() {
                    hardware.streams = streams;
                }
                self.publish_link(&state);
                Ok(effective)
            }
            Err(error) => {
                self.linked_view.store(NO_VIEW, Ordering::Release);
                let hardware = state.hardware.take();
                drop(state);
                drop(hardware);
                (self.observer)(BackendSessionEvent::Error(error.clone()));
                Err(error)
            }
        }
    }

    fn interrupt(self: &Arc<Self>, reason: InterruptionReason) {
        let hardware = {
            let mut state = self.lock();
            if state.stopped || state.hardware.is_none() {
                return;
            }
            self.linked_view.store(NO_VIEW, Ordering::Release);
            state.hardware.take()
        };
        drop(hardware);
        (self.observer)(BackendSessionEvent::Interrupted { reason });
        let weak = Arc::downgrade(self);
        let recovery = self.cameras.when_available(&self.camera_id, move || {
            if let Some(shared) = weak.upgrade() {
                let recovering = shared.clone();
                shared.worker.post(move || recovering.recover(reason));
            }
        });
        let available = self.cameras.is_available(&self.camera_id);
        let mut state = self.lock();
        if state.stopped {
            return;
        }
        state.recovery = Some(recovery);
        drop(state);
        if available {
            let shared = self.clone();
            self.worker.post(move || shared.recover(reason));
        }
    }

    fn recover(&self, reason: InterruptionReason) {
        let mut state = self.lock();
        if state.stopped || state.hardware.is_some() {
            return;
        }
        match Hardware::open(self, &state) {
            Ok(hardware) => {
                state.hardware = Some(hardware);
                state.recovery = None;
                self.publish_link(&state);
                drop(state);
                (self.observer)(BackendSessionEvent::InterruptionEnded { reason });
            }
            Err(error)
                if matches!(
                    error.kind(),
                    CameraErrorKind::Busy | CameraErrorKind::Unavailable
                ) =>
            {
                log::info!(
                    "nsh-camera-kit: camera {} is not free yet: {error}",
                    self.camera_id
                );
            }
            Err(error) => {
                state.recovery = None;
                drop(state);
                (self.observer)(BackendSessionEvent::Error(error));
            }
        }
    }

    fn fail(&self, error: CameraError) {
        let hardware = {
            let mut state = self.lock();
            if state.stopped {
                return;
            }
            self.linked_view.store(NO_VIEW, Ordering::Release);
            state.hardware.take()
        };
        drop(hardware);
        (self.observer)(BackendSessionEvent::Error(error));
    }

    fn shutdown(&self) {
        let (hardware, recovery, watches) = {
            let mut state = self.lock();
            state.stopped = true;
            self.linked_view.store(NO_VIEW, Ordering::Release);
            (
                state.hardware.take(),
                state.recovery.take(),
                std::mem::take(&mut state.watches),
            )
        };
        drop(watches);
        drop(recovery);
        drop(hardware);
        lock(&CAPTURES).remove(&self.id);
    }

    fn lend(&self, image: &Owned<sys::AImage>) {
        match image_frame(image, self.rotation()) {
            Ok(frame) => {
                (self.frames)(&frame);
            }
            Err(reason) => {
                if !self.invalid_reported.swap(true, Ordering::AcqRel) {
                    log::warn!("nsh-camera-kit: a camera image was not lent: {reason}");
                }
            }
        }
    }
}

pub(crate) struct AndroidCapture {
    shared: Arc<CaptureShared>,
}

impl AndroidCapture {
    pub(crate) fn start(
        cameras: &'static Cameras,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        let Some(profile) = cameras.profile(&request.device_id) else {
            return Box::pin(ready(Err(CameraError::new(
                CameraErrorKind::DeviceNotFound,
                format!("camera device `{}` is not available", request.device_id),
            ))));
        };
        let worker = match Worker::spawn("nsh-camera") {
            Ok(worker) => worker,
            Err(error) => return Box::pin(ready(Err(error))),
        };
        let id = next_context();
        let shared = Arc::new(CaptureShared {
            id,
            camera_id: request.device_id,
            cameras,
            rotation: AtomicU8::new(0),
            observer,
            frames,
            previews: request.previews,
            worker,
            linked_view: AtomicU64::new(NO_VIEW),
            invalid_reported: AtomicBool::new(false),
            state: Mutex::new(CaptureState {
                format: request.format,
                controls: Controls::new(request.fps, request.stabilization),
                paused: request.paused,
                stopped: false,
                hardware: None,
                recovery: None,
                watches: Vec::new(),
            }),
            profile,
        });
        lock(&CAPTURES).insert(id, Arc::downgrade(&shared));
        shared.rotation.store(
            frame_quarter_turns(&shared.profile, display::rotation_degrees()),
            Ordering::Release,
        );
        let rotated = Arc::downgrade(&shared);
        let textured = Arc::downgrade(&shared);
        let watches = vec![
            display::watch(move |degrees| {
                if let Some(shared) = rotated.upgrade() {
                    shared.display_rotated(degrees);
                }
            }),
            surfaces::watch_textures(move |view_id| {
                if let Some(shared) = textured.upgrade() {
                    shared.texture_changed(view_id);
                }
            }),
        ];
        shared.lock().watches = watches;
        let capture = Self { shared };
        let opening = capture.shared.clone();
        let opened = capture.shared.worker.run(move || {
            let mut state = opening.lock();
            let hardware = Hardware::open(&opening, &state)?;
            state.hardware = Some(hardware);
            opening.publish_link(&state);
            Ok(())
        });
        Box::pin(async move {
            opened.await?;
            Ok(Arc::new(capture) as Arc<dyn CaptureHandle>)
        })
    }

    fn shutdown(&self) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        let stopped = self.shared.worker.run(move || {
            shared.shutdown();
            Ok(())
        });
        self.shared.worker.close();
        stopped
    }
}

impl Drop for AndroidCapture {
    fn drop(&mut self) {
        drop(self.shutdown());
    }
}

impl CaptureHandle for AndroidCapture {
    fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || shared.set_paused(paused))
    }

    fn reconfigure(
        &self,
        format: CameraFormat,
        fps: f64,
        stabilization: StabilizationMode,
    ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
        let shared = self.shared.clone();
        self.shared
            .worker
            .run(move || shared.reconfigure(format, fps, stabilization))
    }

    fn effective_stabilization(&self) -> StabilizationMode {
        self.shared
            .lock()
            .controls
            .effective_stabilization(&self.shared.profile)
    }

    fn preview_rotation(&self) -> Rotation {
        self.shared.rotation()
    }

    fn on_previews_changed(&self) {
        let shared = self.shared.clone();
        self.shared.worker.post(move || shared.sync_preview());
    }

    fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.shared.control(move |shared, state| {
            Ok((
                state.controls.set_zoom(&shared.profile, zoom),
                FocusTrigger::Idle,
            ))
        })
    }

    fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
        self.shared.control(move |shared, state| {
            if !shared.profile.has_flash {
                return Err(unsupported("torch"));
            }
            state.controls.torch = mode;
            state.controls.torch_level = 1.0;
            Ok(((), FocusTrigger::Idle))
        })
    }

    fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.shared.control(move |shared, state| {
            if !shared.profile.supports_torch_level() {
                return Err(unsupported("variable torch level"));
            }
            Ok((state.controls.set_torch_level(level), FocusTrigger::Idle))
        })
    }

    fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
        self.shared.control(move |shared, state| {
            if mode == FocusMode::Locked && !shared.profile.controls_focus() {
                return Err(unsupported("focus lock"));
            }
            state.controls.focus_locked = mode == FocusMode::Locked;
            if state.controls.focus_locked {
                return Ok(((), FocusTrigger::Start));
            }
            state.controls.focus_point = None;
            Ok(((), FocusTrigger::Cancel))
        })
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
        self.shared.control(move |shared, state| {
            if mode == ExposureMode::Locked && !shared.profile.supports_exposure_lock() {
                return Err(unsupported("exposure lock"));
            }
            state.controls.exposure_locked = mode == ExposureMode::Locked;
            if !state.controls.exposure_locked {
                state.controls.exposure_point = None;
            }
            Ok(((), FocusTrigger::Idle))
        })
    }

    fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        self.shared.control(move |shared, state| {
            if !shared.profile.supports_focus_point() {
                return Err(unsupported("point-of-interest focus"));
            }
            state.controls.focus_point = Some(point);
            Ok(((), FocusTrigger::Start))
        })
    }

    fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        self.shared.control(move |shared, state| {
            if !shared.profile.supports_exposure_point() {
                return Err(unsupported("point-of-interest exposure"));
            }
            state.controls.exposure_point = Some(point);
            Ok(((), FocusTrigger::Idle))
        })
    }

    fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
        self.shared.control(move |shared, state| {
            if shared.profile.exposure_compensation.is_none() {
                return Err(unsupported("exposure bias"));
            }
            Ok((
                state.controls.set_exposure_bias(&shared.profile, ev),
                FocusTrigger::Idle,
            ))
        })
    }

    fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
        let stopped = self.shutdown();
        Box::pin(async move {
            let _ = stopped.await;
            Ok(())
        })
    }

    fn stop_sync(&self) {
        drop(self.shutdown());
    }
}

fn trigger_focus(
    session: &Session,
    request: &CaptureRequest,
    profile: &DeviceProfile,
    format: CameraFormat,
    controls: &Controls,
    trigger: FocusTrigger,
) -> Result<(), CameraError> {
    if trigger == FocusTrigger::Idle || !profile.controls_focus() {
        return Ok(());
    }
    controls::apply(request, profile, format, controls, trigger)?;
    let triggered = session.capture_once(request);
    controls::apply(request, profile, format, controls, FocusTrigger::Idle)?;
    triggered
}

fn hold_focus(
    session: &Session,
    request: &CaptureRequest,
    profile: &DeviceProfile,
    format: CameraFormat,
    controls: &Controls,
) -> Result<(), CameraError> {
    trigger_focus(
        session,
        request,
        profile,
        format,
        controls,
        controls.held_focus_trigger(),
    )
}

fn unsupported(control: &str) -> CameraError {
    CameraError::new(
        CameraErrorKind::Unsupported,
        format!("the camera device does not support {control}"),
    )
}

fn frame_quarter_turns(profile: &DeviceProfile, display_degrees: i32) -> u8 {
    let degrees = if profile.facing == CameraFacing::Front {
        profile.sensor_orientation + display_degrees
    } else {
        profile.sensor_orientation - display_degrees
    };
    (degrees.rem_euclid(360) / 90) as u8
}

fn rotation_of(quarter_turns: u8) -> Rotation {
    match quarter_turns {
        1 => Rotation::Clockwise90,
        2 => Rotation::Clockwise180,
        3 => Rotation::Clockwise270,
        _ => Rotation::Upright,
    }
}

fn image_value(
    what: &str,
    read: impl FnOnce(*mut i32) -> sys::media_status_t,
) -> Result<i32, String> {
    let mut value = 0;
    if read(&mut value) == sys::media_status_t::AMEDIA_OK {
        Ok(value)
    } else {
        Err(format!("AImage_get{what} failed"))
    }
}

fn image_plane(image: &Owned<sys::AImage>, index: c_int) -> Result<Plane<'_>, String> {
    let raw = image.as_ptr().cast_const();
    // SAFETY: the image is live, `index` is below its plane count and the getter writes one integer.
    let row_stride = image_value("PlaneRowStride", |out| unsafe {
        sys::AImage_getPlaneRowStride(raw, index, out)
    })?;
    // SAFETY: as above.
    let pixel_stride = image_value("PlanePixelStride", |out| unsafe {
        sys::AImage_getPlanePixelStride(raw, index, out)
    })?;
    let mut data = ptr::null_mut();
    let mut length = 0;
    // SAFETY: the image is live and `index` is below its plane count.
    let found = unsafe { sys::AImage_getPlaneData(raw, index, &mut data, &mut length) };
    if found != sys::media_status_t::AMEDIA_OK || data.is_null() || length <= 0 {
        return Err(format!("plane {index} has no data"));
    }
    if row_stride <= 0 || pixel_stride <= 0 {
        return Err(format!(
            "plane {index} reports row stride {row_stride} and pixel stride {pixel_stride}"
        ));
    }
    // SAFETY: the plane's `length` bytes stay valid while the image is live, and the returned
    // plane borrows `image`, so it cannot outlive the `AImage_delete` that frees them.
    let bytes = unsafe { std::slice::from_raw_parts(data.cast_const(), length as usize) };
    Ok(Plane::new(
        bytes,
        row_stride as usize,
        pixel_stride as usize,
    ))
}

fn image_frame(image: &Owned<sys::AImage>, rotation: Rotation) -> Result<Frame<'_>, String> {
    let raw = image.as_ptr().cast_const();
    // SAFETY: the image is live and each getter writes one integer.
    let format = image_value("Format", |out| unsafe { sys::AImage_getFormat(raw, out) })?;
    // SAFETY: as above.
    let width = image_value("Width", |out| unsafe { sys::AImage_getWidth(raw, out) })?;
    // SAFETY: as above.
    let height = image_value("Height", |out| unsafe { sys::AImage_getHeight(raw, out) })?;
    // SAFETY: as above.
    let planes = image_value("NumberOfPlanes", |out| unsafe {
        sys::AImage_getNumberOfPlanes(raw, out)
    })?;
    if format != YUV_420_888 {
        return Err(format!("format {format:#x} is not YUV_420_888"));
    }
    if planes != 3 {
        return Err(format!("{planes} planes instead of 3"));
    }
    let mut timestamp = 0_i64;
    // SAFETY: the image is live and the getter writes one integer.
    unsafe { sys::AImage_getTimestamp(raw, &mut timestamp) };
    let pixels = PixelFormat::Yuv420 {
        y: image_plane(image, 0)?,
        u: image_plane(image, 1)?,
        v: image_plane(image, 2)?,
    };
    let frame = Frame::new(width.max(0) as u32, height.max(0) as u32, pixels)
        .map_err(|error| error.to_string())?;
    Ok(frame
        .with_color_range(ColorRange::Full)
        .with_rotation(rotation)
        .with_timestamp(Duration::from_nanos(timestamp.max(0) as u64)))
}

unsafe extern "C" fn close_device(device: *mut sys::ACameraDevice) {
    // SAFETY: the caller passes a device it owns and never uses again.
    let closed = unsafe { sys::ACameraDevice_close(device) };
    if closed != sys::camera_status_t::ACAMERA_OK {
        log::warn!(
            "nsh-camera-kit: ACameraDevice_close failed with {}",
            closed.0
        );
    }
}

unsafe extern "C" fn image_available(context: *mut c_void, reader: *mut sys::AImageReader) {
    let lent = catch_unwind(AssertUnwindSafe(|| {
        let mut image = ptr::null_mut();
        // SAFETY: the reader is live while its listener runs.
        let acquired = unsafe { sys::AImageReader_acquireLatestImage(reader, &mut image) };
        if acquired != sys::media_status_t::AMEDIA_OK {
            return;
        }
        // SAFETY: an image the call above acquired, returned once by `AImage_delete`.
        let Some(image) = (unsafe { Owned::new(image, sys::AImage_delete) }) else {
            return;
        };
        if let Some(shared) = capture_for(context) {
            shared.lend(&image);
        }
    }));
    if lent.is_err() {
        log::error!("nsh-camera-kit: the image listener panicked");
    }
}

unsafe extern "C" fn device_disconnected(context: *mut c_void, _device: *mut sys::ACameraDevice) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(shared) = capture_for(context) {
            let interrupted = shared.clone();
            shared
                .worker
                .post(move || interrupted.interrupt(InterruptionReason::InUseByAnotherClient));
        }
    }));
}

unsafe extern "C" fn device_error(
    context: *mut c_void,
    _device: *mut sys::ACameraDevice,
    error: c_int,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(shared) = capture_for(context) else {
            return;
        };
        let handled = shared.clone();
        match u32::try_from(error).unwrap_or(u32::MAX) {
            sys::ERROR_CAMERA_IN_USE | sys::ERROR_MAX_CAMERAS_IN_USE => shared
                .worker
                .post(move || handled.interrupt(InterruptionReason::InUseByAnotherClient)),
            sys::ERROR_CAMERA_DISABLED => shared
                .worker
                .post(move || handled.interrupt(InterruptionReason::System)),
            _ => shared.worker.post(move || {
                handled.fail(CameraError::new(
                    CameraErrorKind::Io,
                    format!("the camera device reported error {error}"),
                ));
            }),
        }
    }));
}

unsafe extern "C" fn session_closed(
    context: *mut c_void,
    _session: *mut sys::ACameraCaptureSession,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let closed = lock(&SESSIONS).get(&context_id(context)).cloned();
        if let Some(closed) = closed {
            closed.mark();
        }
    }));
}
