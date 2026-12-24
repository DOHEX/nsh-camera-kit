#[cfg(any(target_os = "macos", target_os = "ios"))]
mod auth;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod capture;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod discovery;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod frames;
pub(crate) mod mapping;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) mod preview_registry;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod worker;

#[cfg(any(target_os = "macos", target_os = "ios"))]
use std::future::ready;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use std::sync::Arc;

#[cfg(any(target_os = "macos", target_os = "ios"))]
use self::capture::AppleCapture;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use self::discovery::Cameras;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) use self::mapping::ApplePlatformPolicy;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use crate::backend::{
    BackendFuture, BackendId, BackendSubscription, CameraBackend, CaptureHandle,
    CaptureStartRequest, DevicesObserver, FrameSink, SessionEventObserver,
};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use crate::error::CameraError;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use crate::types::{Authorization, CameraDevice};

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) struct AppleBackend {
    backend_id: BackendId,
    policy: ApplePlatformPolicy,
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl AppleBackend {
    pub(crate) fn backend(
        backend_id: BackendId,
        policy: ApplePlatformPolicy,
    ) -> Arc<dyn CameraBackend> {
        Arc::new(Self { backend_id, policy })
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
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
        AppleCapture::start(self.policy, request, observer, frames)
    }
}
