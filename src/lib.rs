#![doc = include_str!("../README.md")]

mod backend;
mod camera;
mod error;
mod fake;
mod types;

use nsh_core::prelude::*;

pub use crate::{
    camera::{Camera, CameraSubscription},
    error::{
        CameraError, CameraErrorCodes, CameraErrorKind, EACCES, EBUSY, EIO, ENOENT,
        ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_PERMISSION_UNDECLARED, ERR_UNSUPPORTED,
    },
    fake::{FAKE_NAME, FakeCamera, FakeCameraGuard},
    types::{Authorization, CameraDevice, CameraFacing, CameraFormat, ExposureBiasRange, Lens},
};

#[native_module("nsh-camera-kit")]
fn native(registry: &mut Registry) {
    registry
        .module::<camera::CameraJs>()
        .module::<CameraErrorCodes>()
        .fake(FAKE_NAME, fake::registered_fake());
}
