#![doc = include_str!("../README.md")]

#[cfg(target_os = "android")]
mod android;
mod backend;
mod camera;
mod channel;
mod error;
mod fake;
mod format;
mod frame;
mod session;
mod types;

use nsh_core::prelude::*;

pub use crate::{
    camera::{Camera, CameraSubscription},
    error::{
        CameraError, CameraErrorCodes, CameraErrorKind, EACCES, EBUSY, EINVAL, EIO, ENOENT,
        ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_PERMISSION_UNDECLARED, ERR_UNSUPPORTED,
    },
    fake::{FAKE_NAME, FakeActiveCapture, FakeCamera, FakeCameraGuard},
    format::{CameraSessionConfig, Resolution, ResolvedCaptureConfig, select_camera_format},
    frame::{ColorRange, Frame, FrameRect, PixelFormat, PixelFormatKind, Plane, Rotation},
    session::{CameraSession, FrameConsumerOptions, FrameSubscription},
    types::{
        Authorization, CameraControlsEvent, CameraDevice, CameraErrorEvent, CameraFacing,
        CameraFormat, CameraInterruptedEvent, CameraSessionEvent, CameraSessionState,
        CameraStateEvent, ExposureBiasRange, ExposureMode, FocusMode, InterruptionReason, Lens,
        NormalizedPoint, StabilizationMode, TorchMode,
    },
};

#[native_module("nsh-camera-kit")]
fn native(registry: &mut Registry) {
    registry
        .module::<camera::CameraJs>()
        .module::<CameraErrorCodes>()
        .class::<session::js::CameraSession>()
        .fake(FAKE_NAME, fake::registered_fake());
}

#[native_components(android)]
fn android_components(components: &nsh::Components) {
    android::register(components);
}
