pub(crate) mod mapping;
#[cfg(target_os = "windows")]
pub(crate) mod mf;
#[cfg(target_os = "windows")]
mod preview;
pub(crate) mod preview_registry;
pub(crate) mod provider;

#[cfg(target_os = "windows")]
use std::sync::Arc;

#[cfg(target_os = "windows")]
use nsh_platform_windows::Components;

#[cfg(target_os = "windows")]
use crate::backend::CameraBackend;

#[cfg(target_os = "windows")]
pub(crate) fn register(components: &Components) {
    preview::register(components);
}

#[cfg(target_os = "windows")]
pub(crate) fn backend() -> Arc<dyn CameraBackend> {
    provider::WindowsBackend::with_provider(
        provider::WINDOWS_BACKEND_ID,
        mf::provider::MfCaptureProvider::shared(),
    )
}
