use std::ffi::{CStr, CString, c_char};
use std::sync::{Arc, OnceLock};

use ndk_sys as sys;

use super::ndk::{CameraManager, Metadata, YUV_420_888};
use crate::error::CameraError;
use crate::types::{CameraDevice, CameraFacing, CameraFormat, ExposureBiasRange, Lens};

type Tag = sys::acamera_metadata_tag;

const PRIVATE: i32 = sys::AIMAGE_FORMATS::AIMAGE_FORMAT_PRIVATE.0 as i32;
const STREAM_OUTPUT: i32 =
    sys::acamera_metadata_enum_acamera_scaler_available_stream_configurations::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS_OUTPUT.0 as i32;
const FACING_FRONT: u8 =
    sys::acamera_metadata_enum_acamera_lens_facing::ACAMERA_LENS_FACING_FRONT.0 as u8;
const FACING_BACK: u8 =
    sys::acamera_metadata_enum_acamera_lens_facing::ACAMERA_LENS_FACING_BACK.0 as u8;
const FACING_EXTERNAL: u8 =
    sys::acamera_metadata_enum_acamera_lens_facing::ACAMERA_LENS_FACING_EXTERNAL.0 as u8;
const HARDWARE_LEVEL_LEGACY: u8 =
    sys::acamera_metadata_enum_acamera_info_supported_hardware_level::ACAMERA_INFO_SUPPORTED_HARDWARE_LEVEL_LEGACY.0 as u8;
const CAPABILITY_BACKWARD_COMPATIBLE: u8 =
    sys::acamera_metadata_enum_acamera_request_available_capabilities::ACAMERA_REQUEST_AVAILABLE_CAPABILITIES_BACKWARD_COMPATIBLE.0 as u8;
const CAPABILITY_LOGICAL_MULTI_CAMERA: u8 =
    sys::acamera_metadata_enum_acamera_request_available_capabilities::ACAMERA_REQUEST_AVAILABLE_CAPABILITIES_LOGICAL_MULTI_CAMERA.0 as u8;
const FLASH_AVAILABLE: u8 =
    sys::acamera_metadata_enum_acamera_flash_info_available::ACAMERA_FLASH_INFO_AVAILABLE_TRUE.0
        as u8;
const AF_MODE_OFF: u8 =
    sys::acamera_metadata_enum_acamera_control_af_mode::ACAMERA_CONTROL_AF_MODE_OFF.0 as u8;
pub(crate) const AF_MODE_AUTO: u8 =
    sys::acamera_metadata_enum_acamera_control_af_mode::ACAMERA_CONTROL_AF_MODE_AUTO.0 as u8;
const AF_MODE_CONTINUOUS_VIDEO: u8 =
    sys::acamera_metadata_enum_acamera_control_af_mode::ACAMERA_CONTROL_AF_MODE_CONTINUOUS_VIDEO.0
        as u8;
const AF_MODE_CONTINUOUS_PICTURE: u8 =
    sys::acamera_metadata_enum_acamera_control_af_mode::ACAMERA_CONTROL_AF_MODE_CONTINUOUS_PICTURE.0
        as u8;
const VIDEO_STABILIZATION_ON: u8 =
    sys::acamera_metadata_enum_acamera_control_video_stabilization_mode::ACAMERA_CONTROL_VIDEO_STABILIZATION_MODE_ON.0 as u8;
const OPTICAL_STABILIZATION_ON: u8 =
    sys::acamera_metadata_enum_acamera_lens_optical_stabilization_mode::ACAMERA_LENS_OPTICAL_STABILIZATION_MODE_ON.0 as u8;
const AE_LOCK_AVAILABLE: u8 =
    sys::acamera_metadata_enum_acamera_control_ae_lock_available::ACAMERA_CONTROL_AE_LOCK_AVAILABLE_TRUE.0 as u8;
const MAX_FORMAT_EDGE: i32 = 1920;
const FULL_FRAME_DIAGONAL_MM: f64 = 43.27;
const ULTRA_WIDE_BELOW_MM: f64 = 20.0;
const TELEPHOTO_FROM_MM: f64 = 45.0;
const NANOS_PER_SECOND: f64 = 1e9;
const FIRST_API_WITH_ZOOM_RATIO: i32 = 30;
const FIRST_API_WITH_FLASH_STRENGTH: i32 = 35;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SensorRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ZoomControl {
    Ratio,
    Crop,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ExposureCompensation {
    pub(crate) min: i32,
    pub(crate) max: i32,
    pub(crate) step: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeviceProfile {
    pub(crate) id: CString,
    pub(crate) facing: CameraFacing,
    pub(crate) sensor_orientation: i32,
    pub(crate) active_array: SensorRect,
    pub(crate) zoom: ZoomControl,
    pub(crate) min_zoom: f64,
    pub(crate) max_zoom: f64,
    pub(crate) has_flash: bool,
    pub(crate) torch_strength_levels: i32,
    pub(crate) continuous_focus_mode: u8,
    pub(crate) supports_auto_focus: bool,
    pub(crate) max_focus_regions: i32,
    pub(crate) max_exposure_regions: i32,
    pub(crate) exposure_lock: bool,
    pub(crate) exposure_compensation: Option<ExposureCompensation>,
    pub(crate) fps_ranges: Vec<(i32, i32)>,
    pub(crate) video_stabilization: bool,
    pub(crate) optical_stabilization: bool,
}

impl DeviceProfile {
    pub(crate) fn supports_torch_level(&self) -> bool {
        self.has_flash && self.torch_strength_levels > 1
    }

    pub(crate) fn controls_focus(&self) -> bool {
        self.supports_auto_focus || self.continuous_focus_mode != AF_MODE_OFF
    }

    pub(crate) fn supports_focus_point(&self) -> bool {
        self.supports_auto_focus && self.max_focus_regions > 0
    }

    pub(crate) fn supports_exposure_point(&self) -> bool {
        self.max_exposure_regions > 0
    }

    pub(crate) fn supports_exposure_lock(&self) -> bool {
        self.exposure_lock
    }

    pub(crate) fn supports_stabilization(&self) -> bool {
        self.video_stabilization || self.optical_stabilization
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Discovered {
    pub(crate) device: CameraDevice,
    pub(crate) profile: Arc<DeviceProfile>,
}

pub(crate) fn discover(manager: &CameraManager) -> Result<Vec<Discovered>, CameraError> {
    let mut discovered: Vec<Discovered> = Vec::new();
    for id in manager.camera_ids()? {
        let Ok(metadata) = manager.characteristics(&id) else {
            continue;
        };
        let Some(mut found) = describe(id, &metadata) else {
            continue;
        };
        let facing = found.device.facing;
        let first_of_facing = discovered
            .iter()
            .all(|earlier| earlier.device.facing != facing);
        found.device.is_default = first_of_facing && facing != CameraFacing::External;
        discovered.push(found);
    }
    Ok(discovered)
}

fn describe(id: CString, metadata: &Metadata) -> Option<Discovered> {
    let hardware_level = metadata
        .u8s(Tag::ACAMERA_INFO_SUPPORTED_HARDWARE_LEVEL)
        .first()
        .copied()
        .unwrap_or(HARDWARE_LEVEL_LEGACY);
    if hardware_level == HARDWARE_LEVEL_LEGACY {
        return None;
    }
    let capabilities = metadata.u8s(Tag::ACAMERA_REQUEST_AVAILABLE_CAPABILITIES);
    if !capabilities.contains(&CAPABILITY_BACKWARD_COMPATIBLE) {
        return None;
    }
    let fps_ranges: Vec<(i32, i32)> = metadata
        .i32s(Tag::ACAMERA_CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[low, high]| (low, high))
        .filter(|&(low, high)| low > 0 && high >= low)
        .collect();
    let formats = formats(metadata, &fps_ranges);
    if formats.is_empty() {
        return None;
    }

    let facing = match metadata.u8s(Tag::ACAMERA_LENS_FACING).first().copied() {
        Some(FACING_FRONT) => CameraFacing::Front,
        Some(FACING_BACK) => CameraFacing::Back,
        Some(FACING_EXTERNAL) => CameraFacing::External,
        _ => CameraFacing::Unknown,
    };
    let lens = lens(metadata, facing, &capabilities);
    let active_array = match metadata.i32s(Tag::ACAMERA_SENSOR_INFO_ACTIVE_ARRAY_SIZE)[..] {
        [left, top, width, height, ..] if width > 0 && height > 0 => SensorRect {
            left,
            top,
            width,
            height,
        },
        _ => {
            let largest = formats.first()?;
            SensorRect {
                left: 0,
                top: 0,
                width: largest.width as i32,
                height: largest.height as i32,
            }
        }
    };
    let request_keys = metadata.i32s(Tag::ACAMERA_REQUEST_AVAILABLE_REQUEST_KEYS);
    let writable = |tag: Tag, since: i32| {
        device_api_level() >= since && request_keys.contains(&(tag.0 as i32))
    };
    let ratio_range = metadata.f32s(Tag::ACAMERA_CONTROL_ZOOM_RATIO_RANGE);
    let (zoom, min_zoom, max_zoom) = match ratio_range[..] {
        [min, max, ..]
            if min > 0.0
                && max >= min
                && writable(Tag::ACAMERA_CONTROL_ZOOM_RATIO, FIRST_API_WITH_ZOOM_RATIO) =>
        {
            (ZoomControl::Ratio, f64::from(min), f64::from(max))
        }
        _ => {
            let digital = metadata
                .f32s(Tag::ACAMERA_SCALER_AVAILABLE_MAX_DIGITAL_ZOOM)
                .first()
                .copied()
                .map_or(1.0, f64::from);
            (ZoomControl::Crop, 1.0, digital.max(1.0))
        }
    };
    let has_flash =
        metadata.u8s(Tag::ACAMERA_FLASH_INFO_AVAILABLE).first() == Some(&FLASH_AVAILABLE);
    let torch_strength_levels = metadata
        .i32s(Tag::ACAMERA_FLASH_INFO_STRENGTH_MAXIMUM_LEVEL)
        .first()
        .copied()
        .filter(|_| {
            writable(
                Tag::ACAMERA_FLASH_STRENGTH_LEVEL,
                FIRST_API_WITH_FLASH_STRENGTH,
            )
        })
        .unwrap_or(1);
    let focus_modes = metadata.u8s(Tag::ACAMERA_CONTROL_AF_AVAILABLE_MODES);
    let continuous_focus_mode = [
        AF_MODE_CONTINUOUS_PICTURE,
        AF_MODE_CONTINUOUS_VIDEO,
        AF_MODE_AUTO,
    ]
    .into_iter()
    .find(|mode| focus_modes.contains(mode))
    .unwrap_or(AF_MODE_OFF);
    let supports_auto_focus = focus_modes.contains(&AF_MODE_AUTO);
    let (max_exposure_regions, max_focus_regions) =
        match metadata.i32s(Tag::ACAMERA_CONTROL_MAX_REGIONS)[..] {
            [exposure, _, focus, ..] => (exposure.max(0), focus.max(0)),
            _ => (0, 0),
        };
    let exposure_compensation = exposure_compensation(metadata);
    let exposure_lock =
        metadata.u8s(Tag::ACAMERA_CONTROL_AE_LOCK_AVAILABLE).first() == Some(&AE_LOCK_AVAILABLE);
    let video_stabilization = metadata
        .u8s(Tag::ACAMERA_CONTROL_AVAILABLE_VIDEO_STABILIZATION_MODES)
        .contains(&VIDEO_STABILIZATION_ON);
    let optical_stabilization = metadata
        .u8s(Tag::ACAMERA_LENS_INFO_AVAILABLE_OPTICAL_STABILIZATION)
        .contains(&OPTICAL_STABILIZATION_ON);
    let sensor_orientation = metadata
        .i32s(Tag::ACAMERA_SENSOR_ORIENTATION)
        .first()
        .copied()
        .unwrap_or(0)
        .rem_euclid(360);

    let id_text = id.to_string_lossy().into_owned();
    let profile = DeviceProfile {
        id,
        facing,
        sensor_orientation,
        active_array,
        zoom,
        min_zoom,
        max_zoom,
        has_flash,
        torch_strength_levels,
        continuous_focus_mode,
        supports_auto_focus,
        max_focus_regions,
        max_exposure_regions,
        exposure_lock,
        exposure_compensation,
        fps_ranges,
        video_stabilization,
        optical_stabilization,
    };
    let device = CameraDevice::new(id_text.clone(), label(facing, &id_text), facing, lens)
        .with_torch(profile.has_flash)
        .with_torch_level(profile.supports_torch_level())
        .with_zoom_range(min_zoom, max_zoom)
        .with_focus_point(profile.supports_focus_point())
        .with_exposure_point(profile.supports_exposure_point())
        .with_exposure_bias_range(exposure_compensation.map(|compensation| {
            ExposureBiasRange::new(
                f64::from(compensation.min) * compensation.step,
                f64::from(compensation.max) * compensation.step,
            )
        }))
        .with_stabilization(profile.supports_stabilization())
        .with_formats(formats);
    Some(Discovered {
        device,
        profile: Arc::new(profile),
    })
}

fn device_api_level() -> i32 {
    static LEVEL: OnceLock<i32> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let mut value: [c_char; libc::PROP_VALUE_MAX as usize] = [0; libc::PROP_VALUE_MAX as usize];
        // SAFETY: the name is NUL-terminated and `value` holds `PROP_VALUE_MAX` bytes, the most
        // the call writes, including the terminating NUL.
        let length = unsafe {
            libc::__system_property_get(c"ro.build.version.sdk".as_ptr(), value.as_mut_ptr())
        };
        if length <= 0 {
            return 0;
        }
        // SAFETY: the call above wrote a NUL-terminated value into `value`.
        unsafe { CStr::from_ptr(value.as_ptr()) }
            .to_str()
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    })
}

fn label(facing: CameraFacing, id: &str) -> String {
    let side = match facing {
        CameraFacing::Front => "Front",
        CameraFacing::Back => "Back",
        CameraFacing::External => "External",
        _ => "Unknown",
    };
    format!("{side} Camera {id}")
}

fn lens(metadata: &Metadata, facing: CameraFacing, capabilities: &[u8]) -> Lens {
    if facing == CameraFacing::External {
        return Lens::External;
    }
    if capabilities.contains(&CAPABILITY_LOGICAL_MULTI_CAMERA) {
        return Lens::MultiCam;
    }
    let focal = metadata
        .f32s(Tag::ACAMERA_LENS_INFO_AVAILABLE_FOCAL_LENGTHS)
        .first()
        .copied()
        .map(f64::from);
    let diagonal = match metadata.f32s(Tag::ACAMERA_SENSOR_INFO_PHYSICAL_SIZE)[..] {
        [width, height, ..] => f64::from(width).hypot(f64::from(height)),
        _ => 0.0,
    };
    let Some(focal) = focal.filter(|focal| *focal > 0.0 && diagonal > 0.0) else {
        return Lens::Unknown;
    };
    let equivalent = focal * FULL_FRAME_DIAGONAL_MM / diagonal;
    if equivalent < ULTRA_WIDE_BELOW_MM {
        Lens::UltraWide
    } else if equivalent >= TELEPHOTO_FROM_MM {
        Lens::Telephoto
    } else {
        Lens::Wide
    }
}

fn exposure_compensation(metadata: &Metadata) -> Option<ExposureCompensation> {
    let [min, max, ..] = metadata.i32s(Tag::ACAMERA_CONTROL_AE_COMPENSATION_RANGE)[..] else {
        return None;
    };
    let step = metadata
        .rationals(Tag::ACAMERA_CONTROL_AE_COMPENSATION_STEP)
        .first()
        .filter(|step| step.denominator != 0)
        .map(|step| f64::from(step.numerator) / f64::from(step.denominator))?;
    (min < max && step > 0.0).then_some(ExposureCompensation { min, max, step })
}

fn output_sizes(configurations: &[i32], format: i32) -> Vec<(i32, i32)> {
    configurations
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|&&[stream_format, _, _, direction]| {
            stream_format == format && direction == STREAM_OUTPUT
        })
        .map(|&[_, width, height, _]| (width, height))
        .filter(|&(width, height)| width > 0 && height > 0)
        .collect()
}

fn formats(metadata: &Metadata, fps_ranges: &[(i32, i32)]) -> Vec<CameraFormat> {
    let configurations = metadata.i32s(Tag::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS);
    let previews = output_sizes(&configurations, PRIVATE);
    let durations = metadata.i64s(Tag::ACAMERA_SCALER_AVAILABLE_MIN_FRAME_DURATIONS);
    let durations = durations.as_chunks::<4>().0;
    let lowest_fps = fps_ranges.iter().map(|&(low, _)| low).min().unwrap_or(1);
    let highest_fps = fps_ranges.iter().map(|&(_, high)| high).max().unwrap_or(30);
    let mut formats: Vec<CameraFormat> = output_sizes(&configurations, YUV_420_888)
        .into_iter()
        .filter(|&(width, height)| width <= MAX_FORMAT_EDGE && height <= MAX_FORMAT_EDGE)
        .filter(|size| previews.is_empty() || previews.contains(size))
        .map(|(width, height)| {
            let sensor_fps = durations
                .iter()
                .find(|&&[format, w, h, _]| {
                    format == i64::from(YUV_420_888)
                        && w == i64::from(width)
                        && h == i64::from(height)
                })
                .and_then(|&[_, _, _, duration]| {
                    (duration > 0).then(|| NANOS_PER_SECOND / duration as f64)
                })
                .unwrap_or(f64::from(highest_fps));
            let max_fps = sensor_fps
                .min(f64::from(highest_fps))
                .floor()
                .max(f64::from(lowest_fps));
            CameraFormat::new(width as u32, height as u32, f64::from(lowest_fps), max_fps)
        })
        .collect();
    formats.sort_by(|a, b| {
        (u64::from(b.width) * u64::from(b.height))
            .cmp(&(u64::from(a.width) * u64::from(a.height)))
            .then(b.width.cmp(&a.width))
    });
    formats.dedup_by(|a, b| a.width == b.width && a.height == b.height);
    formats
}
