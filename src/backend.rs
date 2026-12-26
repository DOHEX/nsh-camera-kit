use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use nsh_core::platform::{Idiom, Os};
use nsh_core::prelude::{engine_context, idiom, platform_name, try_os, untracked};

use crate::error::CameraError;
use crate::frame::{Frame, PixelFormatKind, Rotation};
use crate::geometry::{CameraViewFit, CameraViewMirror};
use crate::types::{
    Authorization, CameraDevice, CameraFormat, ExposureMode, FocusMode, InterruptionReason,
    NormalizedPoint, StabilizationMode, TorchMode,
};

pub(crate) type BackendFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
pub(crate) type DevicesObserver = Arc<dyn Fn(Vec<CameraDevice>) + Send + Sync>;
pub(crate) type SessionEventObserver = Arc<dyn Fn(BackendSessionEvent) + Send + Sync>;
pub(crate) type FrameSink = Arc<dyn Fn(&Frame<'_>) -> bool + Send + Sync>;

static NEXT_PREVIEW_VIEW_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PreviewViewId(u64);

impl PreviewViewId {
    pub(crate) fn next() -> Self {
        Self(NEXT_PREVIEW_VIEW_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) const fn as_u64(self) -> u64 {
        self.0
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows",
        test
    ))]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreviewAttachment {
    pub(crate) view_id: PreviewViewId,
    pub(crate) fit: CameraViewFit,
    pub(crate) mirror: CameraViewMirror,
}

pub(crate) struct AttachedPreviews {
    previews: Mutex<Vec<PreviewAttachment>>,
}

impl AttachedPreviews {
    pub(crate) fn new() -> Self {
        Self {
            previews: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn attach(&self, attachment: PreviewAttachment) -> bool {
        let mut previews = self
            .previews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if previews.last() == Some(&attachment) {
            return false;
        }
        previews.retain(|entry| entry.view_id != attachment.view_id);
        previews.push(attachment);
        true
    }

    pub(crate) fn update(&self, attachment: PreviewAttachment) -> bool {
        let mut previews = self
            .previews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = previews
            .iter_mut()
            .find(|entry| entry.view_id == attachment.view_id)
        {
            if *existing == attachment {
                return false;
            }
            *existing = attachment;
            return true;
        }
        false
    }

    pub(crate) fn detach(&self, view_id: PreviewViewId) -> bool {
        let mut previews = self
            .previews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = previews.len();
        previews.retain(|entry| entry.view_id != view_id);
        previews.len() != before
    }

    pub(crate) fn snapshot(&self) -> Vec<PreviewAttachment> {
        self.previews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

pub(crate) struct CaptureStartRequest {
    pub(crate) device_id: String,
    pub(crate) format: CameraFormat,
    pub(crate) fps: f64,
    pub(crate) stabilization: StabilizationMode,
    pub(crate) paused: bool,
    pub(crate) pixel_format: Arc<PreferredPixelFormat>,
    pub(crate) previews: Arc<AttachedPreviews>,
}

pub(crate) struct PreferredPixelFormat {
    format: Mutex<Option<PixelFormatKind>>,
}

impl PreferredPixelFormat {
    pub(crate) fn new() -> Self {
        Self {
            format: Mutex::new(None),
        }
    }

    pub(crate) fn get(&self) -> Option<PixelFormatKind> {
        *self
            .format
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn set(&self, format: Option<PixelFormatKind>) {
        *self
            .format
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = format;
    }
}

#[derive(Debug, Clone)]
pub(crate) enum BackendSessionEvent {
    Interrupted { reason: InterruptionReason },
    InterruptionEnded { reason: InterruptionReason },
    RotationChanged(Rotation),
    Error(CameraError),
}

pub(crate) trait CaptureHandle: Send + Sync {
    fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>>;
    fn reconfigure(
        &self,
        format: CameraFormat,
        fps: f64,
        stabilization: StabilizationMode,
    ) -> BackendFuture<Result<StabilizationMode, CameraError>>;
    fn effective_stabilization(&self) -> StabilizationMode;
    fn preview_rotation(&self) -> Rotation;
    fn on_previews_changed(&self);
    fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>>;
    fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>>;
    fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>>;
    fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>>;
    fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>>;
    fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>>;
    fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>>;
    fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>>;
    fn stop(&self) -> BackendFuture<Result<(), CameraError>>;
    fn stop_sync(&self);
}

pub(crate) struct BackendSubscription {
    cancel: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl BackendSubscription {
    pub(crate) fn new(cancel: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cancel: Mutex::new(Some(Box::new(cancel))),
        }
    }

    pub(crate) fn inert() -> Self {
        Self {
            cancel: Mutex::new(None),
        }
    }

    pub(crate) fn cancel(&self) {
        let cancel = self
            .cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(cancel) = cancel {
            cancel();
        }
    }
}

impl Drop for BackendSubscription {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BackendId(usize);

impl BackendId {
    pub(crate) const fn new(raw: usize) -> Self {
        Self(raw)
    }
}

pub(crate) trait CameraBackend: Send + Sync {
    fn backend_id(&self) -> BackendId;
    fn available(&self) -> BackendFuture<bool>;
    fn devices(&self) -> BackendFuture<Vec<CameraDevice>>;
    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription;
    fn authorization(&self) -> BackendFuture<Authorization>;
    fn request_authorization(&self) -> BackendFuture<Authorization>;
    fn start_capture(
        &self,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>>;
}

pub(crate) struct ScopedBackend {
    backend: Arc<dyn CameraBackend>,
}

impl ScopedBackend {
    pub(crate) fn new(backend: Arc<dyn CameraBackend>) -> Self {
        Self { backend }
    }
}

struct UnavailableBackend;

impl CameraBackend for UnavailableBackend {
    fn backend_id(&self) -> BackendId {
        BackendId::new(0)
    }

    fn available(&self) -> BackendFuture<bool> {
        Box::pin(ready(false))
    }

    fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
        Box::pin(ready(Vec::new()))
    }

    fn subscribe_devices(&self, _observer: DevicesObserver) -> BackendSubscription {
        BackendSubscription::inert()
    }

    fn authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(Authorization::Unavailable))
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(Authorization::Unavailable))
    }

    fn start_capture(
        &self,
        _request: CaptureStartRequest,
        _observer: SessionEventObserver,
        _frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        Box::pin(ready(Err(CameraError::unavailable(
            "live camera capture is unavailable on this platform",
        ))))
    }
}

static GLOBAL_BACKEND: OnceLock<RwLock<Option<Arc<dyn CameraBackend>>>> = OnceLock::new();

fn global_backend_slot() -> &'static RwLock<Option<Arc<dyn CameraBackend>>> {
    GLOBAL_BACKEND.get_or_init(|| RwLock::new(None))
}

fn unavailable_backend() -> Arc<dyn CameraBackend> {
    static UNAVAILABLE: OnceLock<Arc<dyn CameraBackend>> = OnceLock::new();
    UNAVAILABLE
        .get_or_init(|| Arc::new(UnavailableBackend))
        .clone()
}

#[cfg(target_os = "android")]
fn platform_backend() -> Arc<dyn CameraBackend> {
    if matches!(try_os(), Some(os) if os != Os::Android) {
        return unavailable_backend();
    }
    static PLATFORM: OnceLock<Arc<dyn CameraBackend>> = OnceLock::new();
    PLATFORM.get_or_init(crate::android::backend).clone()
}

#[cfg(target_os = "ios")]
fn platform_backend() -> Arc<dyn CameraBackend> {
    if matches!(try_os(), Some(os) if os != Os::Ios) || crate::ios::is_unavailable_runtime() {
        return unavailable_backend();
    }
    static PLATFORM: OnceLock<Arc<dyn CameraBackend>> = OnceLock::new();
    PLATFORM.get_or_init(crate::ios::backend).clone()
}

#[cfg(target_os = "linux")]
fn platform_backend() -> Arc<dyn CameraBackend> {
    if matches!(try_os(), Some(os) if os != Os::Linux) {
        return unavailable_backend();
    }
    static PLATFORM: OnceLock<Arc<dyn CameraBackend>> = OnceLock::new();
    PLATFORM.get_or_init(crate::linux::backend).clone()
}

#[cfg(target_os = "macos")]
fn platform_backend() -> Arc<dyn CameraBackend> {
    if matches!(try_os(), Some(os) if os != Os::MacOs) {
        return unavailable_backend();
    }
    static PLATFORM: OnceLock<Arc<dyn CameraBackend>> = OnceLock::new();
    PLATFORM.get_or_init(crate::macos::backend).clone()
}

#[cfg(target_os = "windows")]
fn platform_backend() -> Arc<dyn CameraBackend> {
    if matches!(try_os(), Some(os) if os != Os::Windows) {
        return unavailable_backend();
    }
    static PLATFORM: OnceLock<Arc<dyn CameraBackend>> = OnceLock::new();
    PLATFORM.get_or_init(crate::windows::backend).clone()
}

#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
)))]
fn platform_backend() -> Arc<dyn CameraBackend> {
    unavailable_backend()
}

pub(crate) fn install_global_backend(
    backend: Option<Arc<dyn CameraBackend>>,
) -> Option<Arc<dyn CameraBackend>> {
    let mut slot = global_backend_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::replace(&mut *slot, backend)
}

#[cfg(test)]
pub(crate) fn lock_global_backend_for_test() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn active_backend() -> Arc<dyn CameraBackend> {
    if !is_surface_supported() {
        return unavailable_backend();
    }
    if let Some(scoped) = engine_context::<ScopedBackend>() {
        return scoped.backend.clone();
    }
    if let Some(installed) = global_backend_slot()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        return installed;
    }
    platform_backend()
}

pub(crate) fn is_surface_supported() -> bool {
    let Some(os) = try_os() else {
        return true;
    };
    if os == Os::Web {
        return false;
    }
    if platform_name() == "gpui" {
        return false;
    }
    if untracked(idiom) == Idiom::Terminal {
        return false;
    }
    true
}
