use std::future::ready;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::preview_registry::{self, CaptureId, PreviewFrame};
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

#[cfg(target_os = "windows")]
pub(crate) const WINDOWS_BACKEND_ID: BackendId = BackendId::new(5);

static NEXT_CAPTURE_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) type StreamFrameCallback = Arc<dyn Fn(&Frame<'_>) + Send + Sync>;

#[derive(Debug, Clone)]
pub(crate) struct WindowsStreamRequest {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) device_id: String,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) format: CameraFormat,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fps: f64,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) preferred_pixel_format: Option<PixelFormatKind>,
}

pub(crate) struct WindowsStreamCallbacks {
    pub(crate) on_frame: StreamFrameCallback,
    pub(crate) on_error: Arc<dyn Fn(CameraError) + Send + Sync>,
}

pub(crate) trait WindowsCaptureStream: Send + Sync {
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

pub(crate) trait WindowsCaptureProvider: Send + Sync {
    fn available(&self) -> bool {
        !self.devices().is_empty()
            || matches!(
                self.authorization(),
                Authorization::Denied | Authorization::Restricted
            )
    }
    fn devices(&self) -> Vec<CameraDevice>;
    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription;
    fn authorization(&self) -> Authorization;
    fn request_authorization(&self) -> BackendFuture<Authorization>;
    fn open_stream(
        &self,
        request: WindowsStreamRequest,
        callbacks: WindowsStreamCallbacks,
    ) -> Result<Box<dyn WindowsCaptureStream>, CameraError>;
}

pub(crate) struct WindowsBackend {
    backend_id: BackendId,
    provider: Arc<dyn WindowsCaptureProvider>,
}

impl WindowsBackend {
    pub(crate) fn with_provider(
        backend_id: BackendId,
        provider: Arc<dyn WindowsCaptureProvider>,
    ) -> Arc<dyn CameraBackend> {
        Arc::new(Self {
            backend_id,
            provider,
        })
    }
}

impl CameraBackend for WindowsBackend {
    fn backend_id(&self) -> BackendId {
        self.backend_id
    }

    fn available(&self) -> BackendFuture<bool> {
        Box::pin(ready(self.provider.available()))
    }

    fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
        Box::pin(ready(self.provider.devices()))
    }

    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
        self.provider.subscribe_devices(observer)
    }

    fn authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(self.provider.authorization()))
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        self.provider.request_authorization()
    }

    fn start_capture(
        &self,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        Box::pin(ready(WindowsCaptureHandle::start(
            self.provider.as_ref(),
            request,
            observer,
            frames,
        )))
    }
}

struct WindowsCaptureHandle {
    capture_id: CaptureId,
    paused: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    previews: Arc<AttachedPreviews>,
    stream: Mutex<Option<Arc<dyn WindowsCaptureStream>>>,
}

impl WindowsCaptureHandle {
    fn start(
        provider: &dyn WindowsCaptureProvider,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> Result<Arc<dyn CaptureHandle>, CameraError> {
        let capture_id = CaptureId::new(NEXT_CAPTURE_ID.fetch_add(1, Ordering::Relaxed));
        let paused = Arc::new(AtomicBool::new(request.paused));
        let stopped = Arc::new(AtomicBool::new(false));
        let initial_preference = request.pixel_format.get();
        let applied_preference = Arc::new(AtomicU8::new(encode_pixel_format_preference(
            initial_preference,
        )));
        let stream_ref: Arc<OnceLock<Weak<dyn WindowsCaptureStream>>> = Arc::new(OnceLock::new());

        let on_frame = build_frame_callback(FrameCallbackContext {
            capture_id,
            paused: paused.clone(),
            stopped: stopped.clone(),
            previews: request.previews.clone(),
            preferred_pixel_format: request.pixel_format.clone(),
            applied_preference,
            stream_ref: stream_ref.clone(),
            sink: frames,
        });
        let stopped_for_err = stopped.clone();
        let on_error: Arc<dyn Fn(CameraError) + Send + Sync> = Arc::new(move |error| {
            if stopped_for_err.load(Ordering::Acquire) {
                return;
            }
            observer(BackendSessionEvent::Error(error));
        });

        let stream_request = WindowsStreamRequest {
            device_id: request.device_id,
            format: request.format,
            fps: request.fps,
            preferred_pixel_format: initial_preference,
        };
        let opened: Arc<dyn WindowsCaptureStream> = Arc::from(provider.open_stream(
            stream_request,
            WindowsStreamCallbacks { on_frame, on_error },
        )?);
        let _ = stream_ref.set(Arc::downgrade(&opened));

        let handle = Arc::new(Self {
            capture_id,
            paused,
            stopped,
            previews: request.previews,
            stream: Mutex::new(Some(opened)),
        });
        handle.sync_previews();
        Ok(handle)
    }

    fn active_stream(&self) -> Result<Arc<dyn WindowsCaptureStream>, CameraError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(stopped_error());
        }
        self.stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(stopped_error)
    }

    fn sync_previews(&self) {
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

    fn stop_internal(&self) {
        self.stopped.store(true, Ordering::Release);
        preview_registry::sync_capture_views(self.capture_id, &[], false);
        let stream = self
            .stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(stream) = stream {
            stream.stop();
        }
    }
}

impl Drop for WindowsCaptureHandle {
    fn drop(&mut self) {
        self.stop_internal();
    }
}

impl CaptureHandle for WindowsCaptureHandle {
    fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
        if self.stopped.load(Ordering::Acquire) {
            return Box::pin(ready(Err(stopped_error())));
        }
        self.paused.store(paused, Ordering::Release);
        Box::pin(ready(Ok(())))
    }

    fn reconfigure(
        &self,
        format: CameraFormat,
        fps: f64,
        _stabilization: StabilizationMode,
    ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.reconfigure(format, fps))
            .map(|()| StabilizationMode::Off);
        Box::pin(ready(result))
    }

    fn effective_stabilization(&self) -> StabilizationMode {
        StabilizationMode::Off
    }

    fn preview_rotation(&self) -> Rotation {
        Rotation::Upright
    }

    fn on_previews_changed(&self) {
        self.sync_previews();
    }

    fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.set_zoom(zoom));
        Box::pin(ready(result))
    }

    fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.set_torch(mode));
        Box::pin(ready(result))
    }

    fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.set_torch_level(level));
        Box::pin(ready(result))
    }

    fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.set_focus_mode(mode));
        Box::pin(ready(result))
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.set_exposure_mode(mode));
        Box::pin(ready(result))
    }

    fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.focus_at(point));
        Box::pin(ready(result))
    }

    fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.expose_at(point));
        Box::pin(ready(result))
    }

    fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
        let result = self
            .active_stream()
            .and_then(|stream| stream.set_exposure_bias(ev));
        Box::pin(ready(result))
    }

    fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
        self.stop_internal();
        Box::pin(ready(Ok(())))
    }

    fn stop_sync(&self) {
        self.stop_internal();
    }
}

struct FrameCallbackContext {
    capture_id: CaptureId,
    paused: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    previews: Arc<AttachedPreviews>,
    preferred_pixel_format: Arc<PreferredPixelFormat>,
    applied_preference: Arc<AtomicU8>,
    stream_ref: Arc<OnceLock<Weak<dyn WindowsCaptureStream>>>,
    sink: FrameSink,
}

fn build_frame_callback(ctx: FrameCallbackContext) -> StreamFrameCallback {
    Arc::new(move |frame| {
        if ctx.stopped.load(Ordering::Acquire) || ctx.paused.load(Ordering::Acquire) {
            return;
        }
        let delivered = catch_unwind(AssertUnwindSafe(|| {
            let preferred = ctx.preferred_pixel_format.get();
            let encoded = encode_pixel_format_preference(preferred);
            if ctx.applied_preference.swap(encoded, Ordering::AcqRel) != encoded
                && let Some(stream) = ctx.stream_ref.get().and_then(Weak::upgrade)
            {
                stream.set_preferred_pixel_format(preferred);
            }
            let _ = (ctx.sink)(frame);
            if !ctx.previews.snapshot().is_empty()
                && let Some(preview_frame) = build_preview_bgra(frame)
            {
                preview_registry::publish_frame(ctx.capture_id, Arc::new(preview_frame));
            }
        }));
        if delivered.is_err() {
            #[cfg(target_os = "windows")]
            log::error!("nsh-camera-kit: a Frame Consumer panicked on the Windows capture thread");
        }
    })
}

fn build_preview_bgra(frame: &Frame<'_>) -> Option<PreviewFrame> {
    let width = frame.width();
    let height = frame.height();
    let row_bytes = (width as usize).checked_mul(4)?;
    let byte_len = row_bytes.checked_mul(height as usize)?;

    if let PixelFormat::Bgra(plane) = *frame.pixels()
        && plane.pixel_stride() == 4
    {
        let mut bgra = Vec::with_capacity(byte_len);
        if plane.row_stride() == row_bytes {
            bgra.extend_from_slice(&plane.data()[..byte_len]);
        } else {
            for row in 0..height as usize {
                let start = row * plane.row_stride();
                bgra.extend_from_slice(&plane.data()[start..start + row_bytes]);
            }
        }
        return Some(PreviewFrame {
            width,
            height,
            stride: row_bytes,
            bgra: Arc::from(bgra),
        });
    }

    let mut bgra = vec![0u8; byte_len];
    frame.rgba_into(&mut bgra).ok()?;
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(PreviewFrame {
        width,
        height,
        stride: row_bytes,
        bgra: Arc::from(bgra),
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
    use std::future::{Future, ready};
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use super::*;
    use crate::backend::{
        AttachedPreviews, BackendFuture, BackendId, BackendSessionEvent, BackendSubscription,
        CameraBackend, CaptureStartRequest, DevicesObserver, PreferredPixelFormat,
        PreviewAttachment, PreviewViewId,
    };
    use crate::camera::Camera;
    use crate::error::{CameraError, CameraErrorKind, EACCES, EBUSY, ENOENT, ERR_UNSUPPORTED};
    use crate::format::CameraSessionConfig;
    use crate::frame::{ColorRange, Frame, PixelFormat, PixelFormatKind, Plane};
    use crate::geometry::{CameraViewFit, CameraViewMirror};
    use crate::session::CameraSession;
    use crate::types::{
        Authorization, CameraDevice, CameraFacing, CameraFormat, CameraSessionEvent,
        CameraSessionState, ExposureBiasRange, ExposureMode, FocusMode, Lens, StabilizationMode,
        TorchMode,
    };
    use crate::windows::preview_registry::{
        PreviewUpdate, register_view, take_update, unregister_view,
    };

    fn block_on_ready<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match pin!(future).poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("expected future to resolve immediately"),
        }
    }

    struct StubStreamState {
        reconfigured: Mutex<Vec<(CameraFormat, f64)>>,
        preferred_formats: Mutex<Vec<Option<PixelFormatKind>>>,
        zoom: Mutex<f64>,
        exposure_bias: Mutex<f64>,
        focus_mode: Mutex<FocusMode>,
        exposure_mode: Mutex<ExposureMode>,
        stopped: AtomicBool,
        callbacks: WindowsStreamCallbacks,
    }

    struct StubStream {
        state: Arc<StubStreamState>,
    }

    impl WindowsCaptureStream for StubStream {
        fn reconfigure(&self, format: CameraFormat, fps: f64) -> Result<(), CameraError> {
            self.state.reconfigured.lock().unwrap().push((format, fps));
            Ok(())
        }

        fn set_preferred_pixel_format(&self, preferred: Option<PixelFormatKind>) {
            self.state.preferred_formats.lock().unwrap().push(preferred);
        }

        fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError> {
            let clamped = zoom.clamp(1.0, 4.0);
            *self.state.zoom.lock().unwrap() = clamped;
            Ok(clamped)
        }

        fn set_torch(&self, _mode: TorchMode) -> Result<(), CameraError> {
            Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "torch unsupported",
            ))
        }

        fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
            *self.state.focus_mode.lock().unwrap() = mode;
            Ok(())
        }

        fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
            *self.state.exposure_mode.lock().unwrap() = mode;
            Ok(())
        }

        fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError> {
            let clamped = ev.clamp(-2.0, 2.0);
            *self.state.exposure_bias.lock().unwrap() = clamped;
            Ok(clamped)
        }

        fn stop(&self) {
            self.state.stopped.store(true, Ordering::Release);
        }
    }

    struct StubProvider {
        devices: Mutex<Vec<CameraDevice>>,
        observers: Arc<Mutex<Vec<(u64, DevicesObserver)>>>,
        next_observer_id: Mutex<u64>,
        auth: Mutex<Authorization>,
        next_open_error: Mutex<Option<CameraError>>,
        opened_requests: Mutex<Vec<WindowsStreamRequest>>,
        active_stream: Mutex<Option<Arc<StubStreamState>>>,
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
            })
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

    impl WindowsCaptureProvider for StubProvider {
        fn devices(&self) -> Vec<CameraDevice> {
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
            *self.auth.lock().unwrap()
        }

        fn request_authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(*self.auth.lock().unwrap()))
        }

        fn open_stream(
            &self,
            request: WindowsStreamRequest,
            callbacks: WindowsStreamCallbacks,
        ) -> Result<Box<dyn WindowsCaptureStream>, CameraError> {
            if let Some(error) = self.next_open_error.lock().unwrap().take() {
                return Err(error);
            }
            self.opened_requests.lock().unwrap().push(request);
            let state = Arc::new(StubStreamState {
                reconfigured: Mutex::new(Vec::new()),
                preferred_formats: Mutex::new(Vec::new()),
                zoom: Mutex::new(1.0),
                exposure_bias: Mutex::new(0.0),
                focus_mode: Mutex::new(FocusMode::ContinuousAuto),
                exposure_mode: Mutex::new(ExposureMode::ContinuousAuto),
                stopped: AtomicBool::new(false),
                callbacks,
            });
            *self.active_stream.lock().unwrap() = Some(state.clone());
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
    fn windows_backend_lends_frames_publishes_bgra_preview_and_bridges_controls() {
        let provider = StubProvider::new(vec![sample_device("mf:usb-0")]);
        let backend = WindowsBackend::with_provider(BackendId::new(201), provider.clone());

        assert!(block_on_ready(backend.available()));
        assert_eq!(block_on_ready(backend.devices()).len(), 1);
        assert_eq!(
            block_on_ready(backend.authorization()),
            Authorization::Granted
        );

        let view_id = PreviewViewId::from_raw(920_001);
        let preview_notified = Arc::new(AtomicUsize::new(0));
        let preview_notified_cb = preview_notified.clone();
        register_view(view_id, move || {
            preview_notified_cb.fetch_add(1, Ordering::Relaxed);
        });

        let previews = Arc::new(AttachedPreviews::new());
        previews.attach(PreviewAttachment {
            view_id,
            fit: CameraViewFit::Cover,
            mirror: CameraViewMirror::Auto,
        });
        let preferred = Arc::new(PreferredPixelFormat::new());
        preferred.set(Some(PixelFormatKind::Nv12));

        let received_frames = Arc::new(AtomicUsize::new(0));
        let received_for_sink = received_frames.clone();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_for_obs = errors.clone();

        let handle = block_on_ready(backend.start_capture(
            CaptureStartRequest {
                device_id: "mf:usb-0".to_owned(),
                format: CameraFormat::new(1280, 720, 15.0, 30.0),
                fps: 30.0,
                stabilization: StabilizationMode::Off,
                paused: false,
                pixel_format: preferred.clone(),
                previews,
            },
            Arc::new(move |event| {
                if let BackendSessionEvent::Error(error) = event {
                    errors_for_obs.lock().unwrap().push(error);
                }
            }),
            Arc::new(move |_frame| {
                received_for_sink.fetch_add(1, Ordering::Relaxed);
                true
            }),
        ))
        .expect("capture starts");

        let y = vec![235u8; 4 * 2];
        let uv = vec![128u8; 4];
        let nv12_frame = Frame::new(
            4,
            2,
            PixelFormat::Nv12 {
                y: Plane::new(&y, 4, 1),
                uv: Plane::new(&uv, 4, 2),
            },
        )
        .unwrap()
        .with_color_range(ColorRange::Limited)
        .with_timestamp(Duration::from_millis(16));
        provider.emit_frame(&nv12_frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 1);
        assert_eq!(preview_notified.load(Ordering::Relaxed), 1);
        match take_update(view_id) {
            Some(PreviewUpdate::Frame(preview)) => {
                assert_eq!(preview.width, 4);
                assert_eq!(preview.height, 2);
                assert_eq!(preview.stride, 16);
                assert_eq!(&preview.bgra[0..4], &[255, 255, 255, 255]);
            }
            other => panic!("expected BGRA preview frame, got {other:?}"),
        }

        preferred.set(Some(PixelFormatKind::Yuy2));
        provider.emit_frame(&nv12_frame);
        let stream_state = provider.active_stream.lock().unwrap().clone().unwrap();
        assert_eq!(
            *stream_state.preferred_formats.lock().unwrap(),
            vec![Some(PixelFormatKind::Yuy2)]
        );
        let _ = take_update(view_id);

        block_on_ready(handle.set_paused(true)).unwrap();
        provider.emit_frame(&nv12_frame);
        assert_eq!(received_frames.load(Ordering::Relaxed), 2);
        assert!(take_update(view_id).is_none());

        block_on_ready(handle.set_paused(false)).unwrap();
        assert_eq!(block_on_ready(handle.set_zoom(2.5)).unwrap(), 2.5);
        assert_eq!(block_on_ready(handle.set_exposure_bias(1.0)).unwrap(), 1.0);
        block_on_ready(handle.set_focus_mode(FocusMode::Locked)).unwrap();
        block_on_ready(handle.set_exposure_mode(ExposureMode::Locked)).unwrap();
        assert_eq!(
            block_on_ready(handle.set_torch(TorchMode::On))
                .unwrap_err()
                .code(),
            ERR_UNSUPPORTED
        );
        assert_eq!(
            block_on_ready(handle.reconfigure(
                CameraFormat::new(640, 480, 15.0, 30.0),
                30.0,
                StabilizationMode::Off,
            ))
            .unwrap(),
            StabilizationMode::Off
        );

        provider.emit_stream_error(CameraError::new(
            CameraErrorKind::DeviceNotFound,
            "unplugged",
        ));
        assert_eq!(errors.lock().unwrap()[0].code(), ENOENT);

        block_on_ready(handle.stop()).unwrap();
        assert!(stream_state.stopped.load(Ordering::Acquire));
        unregister_view(view_id);
    }

    #[test]
    fn windows_backend_surfaces_privacy_denial_busy_and_unplug_through_camera_session() {
        let _serial = crate::backend::lock_global_backend_for_test();
        let provider = StubProvider::new(Vec::new());
        let backend = WindowsBackend::with_provider(BackendId::new(202), provider.clone());
        let previous = crate::backend::install_global_backend(Some(backend));
        struct Restore(Option<Arc<dyn CameraBackend>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::backend::install_global_backend(self.0.take());
            }
        }
        let _restore = Restore(previous);

        *provider.auth.lock().unwrap() = Authorization::Denied;
        assert!(block_on_ready(Camera::available()));
        assert_eq!(
            block_on_ready(Camera::authorization()),
            Authorization::Denied
        );
        let denied_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id("mf:usb-1"));
        assert_eq!(
            block_on_ready(denied_session.start()).unwrap_err().code(),
            EACCES
        );

        provider.emit_devices(vec![sample_device("mf:usb-1")]);
        *provider.auth.lock().unwrap() = Authorization::Granted;
        *provider.next_open_error.lock().unwrap() = Some(CameraError::new(
            CameraErrorKind::Busy,
            "camera preempted by another app",
        ));
        let busy_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id("mf:usb-1"));
        assert_eq!(
            block_on_ready(busy_session.start()).unwrap_err().code(),
            EBUSY
        );

        let live_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id("mf:usb-1"));
        let events = live_session.events();
        block_on_ready(live_session.start()).unwrap();
        assert_eq!(live_session.state(), CameraSessionState::Running);

        provider.emit_devices(Vec::new());
        assert_eq!(live_session.state(), CameraSessionState::Idle);
        let mut saw_unplug_error = false;
        while let Some(event) = events.try_recv() {
            if let CameraSessionEvent::Error(err) = event
                && err.code == ENOENT
            {
                saw_unplug_error = true;
            }
        }
        assert!(saw_unplug_error);
    }
}
