#[cfg(target_os = "macos")]
mod auth;
#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod discovery;
#[cfg(target_os = "macos")]
mod frames;
pub(crate) mod mapping;
#[cfg(target_os = "macos")]
pub(crate) mod preview_registry;
#[cfg(target_os = "macos")]
mod worker;

#[cfg(target_os = "macos")]
use std::future::ready;
#[cfg(target_os = "macos")]
use std::sync::Arc;

#[cfg(target_os = "macos")]
use self::capture::AppleCapture;
#[cfg(target_os = "macos")]
use self::discovery::Cameras;
#[cfg(target_os = "macos")]
pub(crate) use self::mapping::ApplePlatformPolicy;
#[cfg(target_os = "macos")]
use crate::backend::{
    BackendFuture, BackendId, BackendSubscription, CameraBackend, CaptureHandle,
    CaptureStartRequest, DevicesObserver, FrameSink, SessionEventObserver,
};
#[cfg(target_os = "macos")]
use crate::error::CameraError;
#[cfg(target_os = "macos")]
use crate::types::{Authorization, CameraDevice};

#[cfg(target_os = "macos")]
pub(crate) struct AppleBackend {
    backend_id: BackendId,
    policy: ApplePlatformPolicy,
}

#[cfg(target_os = "macos")]
impl AppleBackend {
    pub(crate) fn backend(
        backend_id: BackendId,
        policy: ApplePlatformPolicy,
    ) -> Arc<dyn CameraBackend> {
        Arc::new(Self { backend_id, policy })
    }
}

#[cfg(target_os = "macos")]
impl CameraBackend for AppleBackend {
    fn backend_id(&self) -> BackendId {
        self.backend_id
    }

    fn available(&self) -> BackendFuture<bool> {
        let available = !Cameras::shared(self.policy).refresh().is_empty();
        Box::pin(ready(available))
    }

    fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
        let devices = Cameras::shared(self.policy).refresh();
        Box::pin(ready(devices))
    }

    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
        Cameras::shared(self.policy).subscribe(observer)
    }

    fn authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(auth::current_authorization()))
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        auth::request_authorization()
    }

    fn start_capture(
        &self,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        AppleCapture::start(request, observer, frames)
    }
}
