pub(crate) mod orientation;
mod preview;

use std::sync::Arc;

use nsh_platform_ios::Components;
use objc2::sel;
use objc2_foundation::{NSObjectProtocol, NSProcessInfo};

use crate::apple::mapping::is_ios_capture_environment_supported;
use crate::apple::{AppleBackend, ApplePlatformPolicy};
use crate::backend::{BackendId, CameraBackend};

const IOS_BACKEND: BackendId = BackendId::new(4);

pub(crate) fn is_unavailable_runtime() -> bool {
    let is_simulator = cfg!(target_abi = "sim");
    let is_mac_catalyst = cfg!(target_abi = "macabi") || is_mac_catalyst_process();
    !is_ios_capture_environment_supported(is_simulator, is_mac_catalyst)
}

fn is_mac_catalyst_process() -> bool {
    let info = NSProcessInfo::processInfo();
    info.respondsToSelector(sel!(isMacCatalystApp)) && info.isMacCatalystApp()
}

pub(crate) fn register(components: &Components) {
    preview::register(components);
}

pub(crate) fn backend() -> Arc<dyn CameraBackend> {
    AppleBackend::backend(IOS_BACKEND, ApplePlatformPolicy::Ios)
}
