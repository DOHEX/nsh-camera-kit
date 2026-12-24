mod preview;

use std::sync::Arc;

use nsh_platform_macos::Components;

use crate::apple::{AppleBackend, ApplePlatformPolicy};
use crate::backend::{BackendId, CameraBackend};

const MACOS_BACKEND: BackendId = BackendId::new(2);

pub(crate) fn register(components: &Components) {
    preview::register(components);
}

pub(crate) fn backend() -> Arc<dyn CameraBackend> {
    AppleBackend::backend(MACOS_BACKEND, ApplePlatformPolicy::MacOs)
}
