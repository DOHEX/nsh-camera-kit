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
        .register::<CameraView>()
        .fake(FAKE_NAME, fake::registered_fake());
}

#[native_components(android)]
fn android_components(components: &nsh::Components) {
    android::register(components);
}

#[native_components(ios)]
fn ios_components(components: &nsh_platform_ios::Components) {
    ios::register(components);
}

#[native_components(linux)]
fn linux_components(components: &nsh_platform_linux::Components) {
    linux::register(components);
}

#[native_components(macos)]
fn macos_components(components: &nsh_platform_macos::Components) {
    macos::register(components);
}
