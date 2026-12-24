use std::future::ready;
use std::sync::Mutex;

use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeVideo};
use objc2_foundation::{NSBundle, NSString};

use super::mapping::{RawAuthorizationStatus, has_usage_description, resolve_authorization};
use super::worker;
use crate::backend::BackendFuture;
use crate::types::Authorization;

const CAMERA_USAGE_DESCRIPTION_KEY: &str = "NSCameraUsageDescription";

pub(crate) fn camera_usage_description() -> Option<String> {
    let key = NSString::from_str(CAMERA_USAGE_DESCRIPTION_KEY);
    let bundle = NSBundle::mainBundle();
    let value = bundle.objectForInfoDictionaryKey(&key)?;
    value
        .downcast::<NSString>()
        .ok()
        .map(|text| text.to_string())
}

pub(crate) fn current_authorization() -> Authorization {
    let description = camera_usage_description();
    if !has_usage_description(description.as_deref()) {
        return Authorization::Undeclared;
    }
    // SAFETY: `AVMediaTypeVideo` is an immutable framework constant.
    let Some(media_type) = (unsafe { AVMediaTypeVideo }) else {
        return Authorization::Unavailable;
    };
    // SAFETY: `authorizationStatusForMediaType:` is a thread-safe class method taking a valid media type.
    let raw_status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) };
    resolve_authorization(
        description.as_deref(),
        RawAuthorizationStatus::from_raw(raw_status.0),
    )
}

pub(crate) fn request_authorization() -> BackendFuture<Authorization> {
    let status = current_authorization();
    if status != Authorization::NotDetermined {
        return Box::pin(ready(status));
    }
    // SAFETY: `AVMediaTypeVideo` is an immutable framework constant.
    let Some(media_type) = (unsafe { AVMediaTypeVideo }) else {
        return Box::pin(ready(Authorization::Unavailable));
    };
    let (sender, future) = worker::oneshot::<Authorization>();
    let sender = Mutex::new(Some(sender));
    let block = RcBlock::new(move |granted: Bool| {
        let resolved = if granted.as_bool() {
            Authorization::Granted
        } else {
            current_authorization()
        };
        if let Some(tx) = sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            tx.send(resolved);
        }
    });
    // SAFETY: `NSCameraUsageDescription` was verified present above, `media_type` is valid, and `block` is copied by AVFoundation.
    unsafe {
        AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &block);
    }
    Box::pin(async move { future.await.unwrap_or_else(current_authorization) })
}
