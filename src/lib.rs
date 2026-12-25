#![doc = include_str!("../README.md")]

#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "macos", target_os = "ios", test))]
mod apple;
mod backend;
mod camera;
mod channel;
mod error;
mod fake;
mod format;
mod frame;
mod geometry;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod session;
mod types;
mod view;

use nsh_core::prelude::*;

pub use crate::{
    camera::{Camera, CameraSubscription},
    error::{
        CameraError, CameraErrorCodes, CameraErrorKind, EACCES, EBUSY, EINVAL, EIO, ENOENT,
        ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_PERMISSION_UNDECLARED, ERR_UNSUPPORTED,
    },
    fake::{FAKE_NAME, FakeActiveCapture, FakeAttachedPreview, FakeCamera, FakeCameraGuard},
    format::{CameraSessionConfig, Resolution, ResolvedCaptureConfig, select_camera_format},
    frame::{ColorRange, Frame, FrameRect, PixelFormat, PixelFormatKind, Plane, Rotation},
    geometry::{
        CameraViewFit, CameraViewMirror, FramePoint, ViewPoint, ViewRect, ViewfinderGeometry,
    },
    session::{CameraSession, FrameConsumerOptions, FrameSubscription},
    types::{
        Authorization, CameraControlsEvent, CameraDevice, CameraErrorEvent, CameraFacing,
        CameraFormat, CameraInterruptedEvent, CameraSessionEvent, CameraSessionState,
        CameraStateEvent, ExposureBiasRange, ExposureMode, FocusMode, InterruptionReason, Lens,
        NormalizedPoint, StabilizationMode, TorchMode,
    },
    view::{CameraView, CameraViewElement, CameraViewEvent, CameraViewProps, camera_view},
};

#[native_module("nsh-camera-kit")]
fn native(registry: &mut Registry) {
    registry
        .module::<camera::CameraJs>()
        .module::<CameraErrorCodes>()
        .class::<session::js::CameraSession>()
        .class::<geometry::js::ViewfinderGeometry>()
        .register::<CameraView>()
        .fake(FAKE_NAME, fake::registered_fake());
}

/// Registers `nsh-camera-kit`'s Android native preview component so downstream `nshm` crates
/// can forward `#[native_components(android)]` when apps depend only on the downstream crate.
#[cfg(target_os = "android")]
pub fn register_android_components(components: &nsh::Components) {
    android::register(components);
}

/// Registers `nsh-camera-kit`'s iOS native preview component so downstream `nshm` crates
/// can forward `#[native_components(ios)]` when apps depend only on the downstream crate.
#[cfg(target_os = "ios")]
pub fn register_ios_components(components: &nsh_platform_ios::Components) {
    ios::register(components);
}

/// Registers `nsh-camera-kit`'s Linux native preview component so downstream `nshm` crates
/// can forward `#[native_components(linux)]` when apps depend only on the downstream crate.
#[cfg(target_os = "linux")]
pub fn register_linux_components(components: &nsh_platform_linux::Components) {
    linux::register(components);
}

/// Registers `nsh-camera-kit`'s macOS native preview component so downstream `nshm` crates
/// can forward `#[native_components(macos)]` when apps depend only on the downstream crate.
#[cfg(target_os = "macos")]
pub fn register_macos_components(components: &nsh_platform_macos::Components) {
    macos::register(components);
}

#[native_components(android)]
fn android_components(components: &nsh::Components) {
    register_android_components(components);
}

#[native_components(ios)]
fn ios_components(components: &nsh_platform_ios::Components) {
    register_ios_components(components);
}

#[native_components(linux)]
fn linux_components(components: &nsh_platform_linux::Components) {
    register_linux_components(components);
}

#[native_components(macos)]
fn macos_components(components: &nsh_platform_macos::Components) {
    register_macos_components(components);
}
