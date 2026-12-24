use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_av_foundation::{
    AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceFormat,
    AVCaptureDevicePosition, AVCaptureDeviceType, AVCaptureDeviceTypeBuiltInWideAngleCamera,
    AVCaptureDeviceWasConnectedNotification, AVCaptureDeviceWasDisconnectedNotification,
    AVCaptureTorchMode, AVCaptureVideoStabilizationMode, AVMediaTypeVideo,
};
use objc2_core_media::CMVideoFormatDescriptionGetDimensions;
use objc2_foundation::{NSArray, NSNotification, NSNotificationCenter, NSString};

use super::mapping::{
    AppleDeviceKind, ApplePlatformPolicy, ApplePosition, DefaultCandidate, RawDeviceFormat,
    classify_device, classify_device_type_name, discover_formats, select_default_indices,
};
use crate::backend::{BackendSubscription, DevicesObserver};
use crate::types::{CameraDevice, ExposureBiasRange, StabilizationMode};

static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);

struct NotificationTokens {
    _connected: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    _disconnected: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

// SAFETY: `NSNotificationCenter` observer tokens are opaque immutable handles retained for the process lifetime.
unsafe impl Send for NotificationTokens {}
// SAFETY: `NSNotificationCenter` observer tokens are never mutated after creation.
unsafe impl Sync for NotificationTokens {}

#[derive(Default)]
struct CamerasState {
    devices: Vec<CameraDevice>,
    observers: Vec<(u64, DevicesObserver)>,
}

pub(crate) struct Cameras {
    policy: ApplePlatformPolicy,
    state: Mutex<CamerasState>,
    tokens: OnceLock<NotificationTokens>,
}

impl Cameras {
    pub(crate) fn shared(policy: ApplePlatformPolicy) -> &'static Self {
        static SHARED: OnceLock<&'static Cameras> = OnceLock::new();
        SHARED.get_or_init(|| {
            let cameras: &'static Cameras = Box::leak(Box::new(Cameras {
                policy,
                state: Mutex::new(CamerasState::default()),
                tokens: OnceLock::new(),
            }));
            cameras.refresh();
            cameras.listen();
            cameras
        })
    }

    fn lock(&self) -> MutexGuard<'_, CamerasState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn listen(&'static self) {
        let _ = self.tokens.get_or_init(|| {
            let center = NSNotificationCenter::defaultCenter();
            let make_observer = || {
                RcBlock::new(move |_notification: NonNull<NSNotification>| {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.refresh();
                    }));
                })
            };
            let connected_block = make_observer();
            let disconnected_block = make_observer();
            // SAFETY: framework notification names are valid static `NSNotificationName` constants and the blocks are retained by the center.
            let connected = unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(AVCaptureDeviceWasConnectedNotification),
                    None,
                    None,
                    &connected_block,
                )
            };
            // SAFETY: as above for device disconnection notifications.
            let disconnected = unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(AVCaptureDeviceWasDisconnectedNotification),
                    None,
                    None,
                    &disconnected_block,
                )
            };
            NotificationTokens {
                _connected: connected,
                _disconnected: disconnected,
            }
        });
    }

    pub(crate) fn refresh(&self) -> Vec<CameraDevice> {
        let discovered = discover_devices(self.policy);
        let notified = {
            let mut state = self.lock();
            let changed = state.devices != discovered;
            state.devices = discovered.clone();
            if changed {
                state
                    .observers
                    .iter()
                    .map(|(_, observer)| observer.clone())
                    .collect()
            } else {
                Vec::new()
            }
        };
        for observer in notified {
            observer(discovered.clone());
        }
        discovered
    }

    pub(crate) fn subscribe(&'static self, observer: DevicesObserver) -> BackendSubscription {
        let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
        self.lock().observers.push((id, observer));
        BackendSubscription::new(move || self.lock().observers.retain(|(entry, _)| *entry != id))
    }
}

pub(crate) fn read_raw_formats(device: &AVCaptureDevice) -> Vec<RawDeviceFormat> {
    // SAFETY: `formats` returns an array of `AVCaptureDeviceFormat` objects supported by `device`.
    let formats = unsafe { device.formats() };
    let mut raw = Vec::with_capacity(formats.count());
    for index in 0..formats.count() {
        let format = formats.objectAtIndex(index);
        raw.push(read_raw_format(&format));
    }
    raw
}

fn read_raw_format(format: &AVCaptureDeviceFormat) -> RawDeviceFormat {
    // SAFETY: `formatDescription` returns a valid `CMFormatDescription` for the capture device format.
    let description = unsafe { format.formatDescription() };
    // SAFETY: `description` is a live video `CMFormatDescription` owned by this scope.
    let dimensions = unsafe { CMVideoFormatDescriptionGetDimensions(&description) };
    // SAFETY: `description` is a live `CMFormatDescription` owned by this scope.
    let media_sub_type = unsafe { description.media_sub_type() };
    // SAFETY: `videoSupportedFrameRateRanges` returns valid `AVFrameRateRange` entries.
    let ranges = unsafe { format.videoSupportedFrameRateRanges() };
    let mut fps_ranges = Vec::with_capacity(ranges.count());
    for index in 0..ranges.count() {
        let range = ranges.objectAtIndex(index);
        // SAFETY: `minFrameRate` and `maxFrameRate` are plain getters on `AVFrameRateRange`.
        let (min_fps, max_fps) = unsafe { (range.minFrameRate(), range.maxFrameRate()) };
        fps_ranges.push((min_fps, max_fps));
    }
    RawDeviceFormat {
        width: dimensions.width,
        height: dimensions.height,
        media_sub_type,
        fps_ranges,
    }
}

pub(crate) fn supported_stabilization_modes(
    format: &AVCaptureDeviceFormat,
) -> Vec<StabilizationMode> {
    if !format.respondsToSelector(sel!(isVideoStabilizationModeSupported:)) {
        return Vec::new();
    }
    let candidates = [
        (
            StabilizationMode::Auto,
            AVCaptureVideoStabilizationMode::Auto,
        ),
        (
            StabilizationMode::Standard,
            AVCaptureVideoStabilizationMode::Standard,
        ),
        (
            StabilizationMode::Cinematic,
            AVCaptureVideoStabilizationMode::Cinematic,
        ),
    ];
    let mut supported = Vec::new();
    for (mode, av_mode) in candidates {
        // SAFETY: selector availability was checked above.
        if unsafe { format.isVideoStabilizationModeSupported(av_mode) } {
            supported.push(mode);
        }
    }
    supported
}

pub(crate) fn device_zoom_bounds(device: &AVCaptureDevice) -> (f64, f64) {
    let has_available_bounds = device.respondsToSelector(sel!(minAvailableVideoZoomFactor))
        && device.respondsToSelector(sel!(maxAvailableVideoZoomFactor));
    if has_available_bounds {
        // SAFETY: selectors verified above.
        let min_zoom = unsafe { device.minAvailableVideoZoomFactor() };
        // SAFETY: selectors verified above.
        let max_zoom = unsafe { device.maxAvailableVideoZoomFactor() };
        if min_zoom.is_finite() && max_zoom.is_finite() && min_zoom > 0.0 && max_zoom >= min_zoom {
            return (min_zoom, max_zoom);
        }
    }
    if device.respondsToSelector(sel!(setVideoZoomFactor:)) {
        // SAFETY: `activeFormat` returns the device's current capture format.
        let active = unsafe { device.activeFormat() };
        if active.respondsToSelector(sel!(videoMaxZoomFactor)) {
            // SAFETY: selector verified above.
            let max_zoom = unsafe { active.videoMaxZoomFactor() };
            if max_zoom.is_finite() && max_zoom >= 1.0 {
                return (1.0, max_zoom);
            }
        }
    }
    (1.0, 1.0)
}

pub(crate) fn device_exposure_bias_range(device: &AVCaptureDevice) -> Option<ExposureBiasRange> {
    let supported = device.respondsToSelector(sel!(minExposureTargetBias))
        && device.respondsToSelector(sel!(maxExposureTargetBias))
        && device.respondsToSelector(sel!(setExposureTargetBias:completionHandler:));
    if !supported {
        return None;
    }
    // SAFETY: selectors verified above.
    let min = f64::from(unsafe { device.minExposureTargetBias() });
    // SAFETY: selectors verified above.
    let max = f64::from(unsafe { device.maxExposureTargetBias() });
    (min.is_finite() && max.is_finite() && max > min).then_some(ExposureBiasRange::new(min, max))
}

fn device_switch_factors(device: &AVCaptureDevice) -> Vec<f64> {
    if !device.respondsToSelector(sel!(virtualDeviceSwitchOverVideoZoomFactors)) {
        return Vec::new();
    }
    // SAFETY: selector verified above.
    let factors = unsafe { device.virtualDeviceSwitchOverVideoZoomFactors() };
    let mut values = Vec::with_capacity(factors.count());
    for index in 0..factors.count() {
        let factor = factors.objectAtIndex(index).doubleValue();
        if factor.is_finite() && factor > 0.0 {
            values.push(factor);
        }
    }
    values
}

#[cfg(target_os = "ios")]
fn discovery_device_types(_policy: ApplePlatformPolicy) -> Retained<NSArray<AVCaptureDeviceType>> {
    use objc2_av_foundation::{
        AVCaptureDeviceTypeBuiltInDualCamera, AVCaptureDeviceTypeBuiltInDualWideCamera,
        AVCaptureDeviceTypeBuiltInTelephotoCamera, AVCaptureDeviceTypeBuiltInTripleCamera,
        AVCaptureDeviceTypeBuiltInUltraWideCamera,
    };
    // SAFETY: iOS AVFoundation device type constants live for the process lifetime.
    let types = unsafe {
        [
            AVCaptureDeviceTypeBuiltInTripleCamera,
            AVCaptureDeviceTypeBuiltInDualWideCamera,
            AVCaptureDeviceTypeBuiltInDualCamera,
            AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVCaptureDeviceTypeBuiltInUltraWideCamera,
            AVCaptureDeviceTypeBuiltInTelephotoCamera,
        ]
    };
    NSArray::from_slice(&types)
}

#[cfg(target_os = "macos")]
fn discovery_device_types(_policy: ApplePlatformPolicy) -> Retained<NSArray<AVCaptureDeviceType>> {
    use objc2_av_foundation::{
        AVCaptureDeviceTypeContinuityCamera, AVCaptureDeviceTypeDeskViewCamera,
        AVCaptureDeviceTypeExternal,
    };
    // SAFETY: macOS AVFoundation device type constants live for the process lifetime.
    let types = unsafe {
        [
            AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVCaptureDeviceTypeExternal,
            AVCaptureDeviceTypeContinuityCamera,
            AVCaptureDeviceTypeDeskViewCamera,
        ]
    };
    NSArray::from_slice(&types)
}

fn classify_device_type(device_type: &AVCaptureDeviceType) -> AppleDeviceKind {
    classify_device_type_name(&device_type.to_string())
}

fn classify_position(position: AVCaptureDevicePosition) -> ApplePosition {
    match position {
        AVCaptureDevicePosition::Back => ApplePosition::Back,
        AVCaptureDevicePosition::Front => ApplePosition::Front,
        _ => ApplePosition::Unspecified,
    }
}

#[cfg(target_os = "ios")]
pub(crate) fn device_facing(
    policy: ApplePlatformPolicy,
    device: &AVCaptureDevice,
) -> crate::types::CameraFacing {
    // SAFETY: `deviceType` and `position` are immutable descriptors on `AVCaptureDevice`.
    let (device_type, position) = unsafe { (device.deviceType(), device.position()) };
    let kind = classify_device_type(&device_type);
    classify_device(policy, kind, classify_position(position)).0
}

fn describe_device(
    policy: ApplePlatformPolicy,
    device: &AVCaptureDevice,
) -> Option<(CameraDevice, DefaultCandidate)> {
    let raw_formats = read_raw_formats(device);
    let formats = discover_formats(&raw_formats);
    if formats.is_empty() {
        return None;
    }
    // SAFETY: `uniqueID`, `localizedName`, `deviceType`, and `position` are immutable descriptors on `AVCaptureDevice`.
    let (id, label, device_type, position) = unsafe {
        (
            device.uniqueID().to_string(),
            device.localizedName().to_string(),
            device.deviceType(),
            device.position(),
        )
    };
    let kind = classify_device_type(&device_type);
    let (facing, lens) = classify_device(policy, kind, classify_position(position));
    // SAFETY: capability getters on `AVCaptureDevice`.
    let has_torch =
        unsafe { device.hasTorch() && device.isTorchModeSupported(AVCaptureTorchMode::On) };
    let supports_torch_level =
        has_torch && device.respondsToSelector(sel!(setTorchModeOnWithLevel:error:));
    let (min_zoom, max_zoom) = device_zoom_bounds(device);
    let switch_factors = device_switch_factors(device);
    // SAFETY: point-of-interest capability getters on `AVCaptureDevice`.
    let supports_focus_point = unsafe { device.isFocusPointOfInterestSupported() };
    // SAFETY: point-of-interest capability getters on `AVCaptureDevice`.
    let supports_exposure_point = unsafe { device.isExposurePointOfInterestSupported() };
    let exposure_bias_range = device_exposure_bias_range(device);
    // SAFETY: `formats` returns supported device formats.
    let av_formats = unsafe { device.formats() };
    let supports_stabilization = (0..av_formats.count())
        .any(|index| !supported_stabilization_modes(&av_formats.objectAtIndex(index)).is_empty());

    let described = CameraDevice::new(id.clone(), label, facing, lens)
        .with_torch(has_torch)
        .with_torch_level(supports_torch_level)
        .with_zoom_range(min_zoom, max_zoom)
        .with_optical_zoom_switch_factors(switch_factors)
        .with_focus_point(supports_focus_point)
        .with_exposure_point(supports_exposure_point)
        .with_exposure_bias_range(exposure_bias_range)
        .with_stabilization(supports_stabilization)
        .with_formats(formats);
    let candidate = DefaultCandidate { id, kind, facing };
    Some((described, candidate))
}

fn discover_devices(policy: ApplePlatformPolicy) -> Vec<CameraDevice> {
    // SAFETY: `AVMediaTypeVideo` is an immutable framework constant.
    let Some(media_type) = (unsafe { AVMediaTypeVideo }) else {
        return Vec::new();
    };
    let device_types = discovery_device_types(policy);
    // SAFETY: creating a discovery session with valid device types and video media type.
    let session = unsafe {
        AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &device_types,
            Some(media_type),
            AVCaptureDevicePosition::Unspecified,
        )
    };
    // SAFETY: `devices` returns the currently connected matching capture devices.
    let found = unsafe { session.devices() };
    let mut devices = Vec::with_capacity(found.count());
    let mut candidates = Vec::with_capacity(found.count());
    for index in 0..found.count() {
        let device = found.objectAtIndex(index);
        if let Some((described, candidate)) = describe_device(policy, &device) {
            devices.push(described);
            candidates.push(candidate);
        }
    }
    // SAFETY: querying the platform default video device without opening capture hardware.
    let system_default_id = unsafe { AVCaptureDevice::defaultDeviceWithMediaType(media_type) }
        // SAFETY: `uniqueID` is a plain getter on the retained `AVCaptureDevice`.
        .map(|device| unsafe { device.uniqueID().to_string() });
    let front_default_id = if policy == ApplePlatformPolicy::Ios {
        // SAFETY: querying the default front wide-angle device without opening capture hardware.
        unsafe {
            AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(
                AVCaptureDeviceTypeBuiltInWideAngleCamera,
                Some(media_type),
                AVCaptureDevicePosition::Front,
            )
        }
        // SAFETY: `uniqueID` is a plain getter on the retained `AVCaptureDevice`.
        .map(|device| unsafe { device.uniqueID().to_string() })
    } else {
        None
    };
    let defaults = select_default_indices(
        policy,
        &candidates,
        system_default_id.as_deref(),
        front_default_id.as_deref(),
    );
    for index in defaults {
        if let Some(device) = devices.get_mut(index) {
            device.is_default = true;
        }
    }
    devices
}

pub(crate) fn find_device_by_id(device_id: &str) -> Option<Retained<AVCaptureDevice>> {
    let id = NSString::from_str(device_id);
    // SAFETY: `deviceWithUniqueID:` returns a retained device or nil.
    unsafe { AVCaptureDevice::deviceWithUniqueID(&id) }
}
