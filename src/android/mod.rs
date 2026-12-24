mod cameras;
mod capture;
mod controls;
mod device;
mod display;
mod ndk;
mod preview;
mod surfaces;
mod worker;

use std::future::ready;
use std::sync::Arc;

use nsh::Components;
use nsh::permissions::{self, Permission};

use self::cameras::Cameras;
use self::capture::AndroidCapture;
use crate::backend::{
    BackendFuture, BackendId, BackendSubscription, CameraBackend, CaptureHandle,
    CaptureStartRequest, DevicesObserver, FrameSink, SessionEventObserver,
};
use crate::error::CameraError;
use crate::types::{Authorization, CameraDevice};

const CAMERA_PERMISSION: &str = "android.permission.CAMERA";
const ANDROID_BACKEND: BackendId = BackendId::new(1);

pub(crate) fn register(components: &Components) {
    preview::register(components);
}

pub(crate) fn backend() -> Arc<dyn CameraBackend> {
    Arc::new(AndroidBackend)
}

struct AndroidBackend;

fn authorization_of(permission: Permission) -> Authorization {
    match permission {
        Permission::Granted => Authorization::Granted,
        Permission::Denied => Authorization::Denied,
        Permission::Undeclared => Authorization::Undeclared,
        _ => Authorization::NotDetermined,
    }
}

fn current_authorization() -> Authorization {
    match permissions::state(CAMERA_PERMISSION) {
        Ok(permission) => authorization_of(permission),
        Err(error) => {
            log::warn!("nsh-camera-kit: the camera permission was not read: {error}");
            Authorization::NotDetermined
        }
    }
}

fn unavailable(error: &CameraError) -> bool {
    log::warn!("nsh-camera-kit: the Android camera service is unavailable: {error}");
    false
}

impl CameraBackend for AndroidBackend {
    fn backend_id(&self) -> BackendId {
        ANDROID_BACKEND
    }

    fn available(&self) -> BackendFuture<bool> {
        let available = Cameras::shared()
            .map(|cameras| !cameras.refresh().is_empty())
            .unwrap_or_else(|error| unavailable(&error));
        Box::pin(ready(available))
    }

    fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
        let devices = Cameras::shared().map(Cameras::refresh).unwrap_or_default();
        Box::pin(ready(devices))
    }

    fn subscribe_devices(&self, observer: DevicesObserver) -> BackendSubscription {
        match Cameras::shared() {
            Ok(cameras) => cameras.subscribe(observer),
            Err(_) => BackendSubscription::inert(),
        }
    }

    fn authorization(&self) -> BackendFuture<Authorization> {
        Box::pin(ready(current_authorization()))
    }

    fn request_authorization(&self) -> BackendFuture<Authorization> {
        let answer = permissions::request(&[CAMERA_PERMISSION]);
        Box::pin(async move {
            match answer.await {
                Ok(states) => states
                    .first()
                    .copied()
                    .map_or(Authorization::NotDetermined, authorization_of),
                Err(error) => {
                    log::warn!("nsh-camera-kit: the camera permission was not requested: {error}");
                    current_authorization()
                }
            }
        })
    }

    fn start_capture(
        &self,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        match Cameras::shared() {
            Ok(cameras) => AndroidCapture::start(cameras, request, observer, frames),
            Err(error) => Box::pin(ready(Err(error))),
        }
    }
}
