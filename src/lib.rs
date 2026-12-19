#![doc = include_str!("../README.md")]

mod camera;
mod error;

use nsh_core::prelude::*;

pub use crate::{
    camera::Camera,
    error::{
        CameraError, CameraErrorCodes, CameraErrorKind, EACCES, EBUSY, EIO, ENOENT,
        ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_PERMISSION_UNDECLARED, ERR_UNSUPPORTED,
    },
};

#[native_module("nsh-camera-kit")]
fn native(registry: &mut Registry) {
    registry.module::<Camera>().module::<CameraErrorCodes>();
}
