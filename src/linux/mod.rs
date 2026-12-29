#[cfg(target_os = "linux")]
mod preview;
pub(crate) mod preview_registry;
pub(crate) mod provider;
pub(crate) mod v4l2;
mod worker;

#[cfg(target_os = "linux")]
use std::sync::Arc;

#[cfg(target_os = "linux")]
use nsh_platform_linux::Components;

#[cfg(target_os = "linux")]
use crate::backend::CameraBackend;

#[cfg(target_os = "linux")]
pub(crate) fn register(components: &Components) {
    preview::register(components);
}

#[cfg(target_os = "linux")]
pub(crate) fn backend() -> Arc<dyn CameraBackend> {
    provider::LinuxBackend::with_provider(
        provider::LINUX_BACKEND_ID,
        v4l2::provider::V4l2CaptureProvider::shared(),
    )
}
