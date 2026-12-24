use ndk_sys as sys;

use super::device::{AF_MODE_AUTO, DeviceProfile, SensorRect, ZoomControl};
use super::ndk::CaptureRequest;
use crate::error::CameraError;
use crate::types::{CameraFormat, NormalizedPoint, StabilizationMode, TorchMode};

type Tag = sys::acamera_metadata_tag;

const CONTROL_MODE_AUTO: u8 =
    sys::acamera_metadata_enum_acamera_control_mode::ACAMERA_CONTROL_MODE_AUTO.0 as u8;
const AE_MODE_ON: u8 =
    sys::acamera_metadata_enum_acamera_control_ae_mode::ACAMERA_CONTROL_AE_MODE_ON.0 as u8;
const AE_LOCK_OFF: u8 =
    sys::acamera_metadata_enum_acamera_control_ae_lock::ACAMERA_CONTROL_AE_LOCK_OFF.0 as u8;
const AE_LOCK_ON: u8 =
    sys::acamera_metadata_enum_acamera_control_ae_lock::ACAMERA_CONTROL_AE_LOCK_ON.0 as u8;
const FLASH_MODE_OFF: u8 =
    sys::acamera_metadata_enum_acamera_flash_mode::ACAMERA_FLASH_MODE_OFF.0 as u8;
const FLASH_MODE_TORCH: u8 =
    sys::acamera_metadata_enum_acamera_flash_mode::ACAMERA_FLASH_MODE_TORCH.0 as u8;
const AF_TRIGGER_IDLE: u8 =
    sys::acamera_metadata_enum_acamera_control_af_trigger::ACAMERA_CONTROL_AF_TRIGGER_IDLE.0 as u8;
const AF_TRIGGER_START: u8 =
    sys::acamera_metadata_enum_acamera_control_af_trigger::ACAMERA_CONTROL_AF_TRIGGER_START.0 as u8;
const AF_TRIGGER_CANCEL: u8 =
    sys::acamera_metadata_enum_acamera_control_af_trigger::ACAMERA_CONTROL_AF_TRIGGER_CANCEL.0
        as u8;
const VIDEO_STABILIZATION_OFF: u8 =
    sys::acamera_metadata_enum_acamera_control_video_stabilization_mode::ACAMERA_CONTROL_VIDEO_STABILIZATION_MODE_OFF.0 as u8;
const VIDEO_STABILIZATION_ON: u8 =
    sys::acamera_metadata_enum_acamera_control_video_stabilization_mode::ACAMERA_CONTROL_VIDEO_STABILIZATION_MODE_ON.0 as u8;
const OPTICAL_STABILIZATION_OFF: u8 =
    sys::acamera_metadata_enum_acamera_lens_optical_stabilization_mode::ACAMERA_LENS_OPTICAL_STABILIZATION_MODE_OFF.0 as u8;
const OPTICAL_STABILIZATION_ON: u8 =
    sys::acamera_metadata_enum_acamera_lens_optical_stabilization_mode::ACAMERA_LENS_OPTICAL_STABILIZATION_MODE_ON.0 as u8;
const METERING_AREA: f64 = 0.15;
const METERING_WEIGHT_MAX: i32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusTrigger {
    Idle,
    Start,
    Cancel,
}

impl FocusTrigger {
    const fn value(self) -> u8 {
        match self {
            Self::Idle => AF_TRIGGER_IDLE,
            Self::Start => AF_TRIGGER_START,
            Self::Cancel => AF_TRIGGER_CANCEL,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Controls {
    pub(crate) zoom: f64,
    pub(crate) torch: TorchMode,
    pub(crate) torch_level: f64,
    pub(crate) exposure_index: i32,
    pub(crate) exposure_locked: bool,
    pub(crate) focus_locked: bool,
    pub(crate) focus_point: Option<NormalizedPoint>,
    pub(crate) exposure_point: Option<NormalizedPoint>,
    pub(crate) stabilization: StabilizationMode,
    pub(crate) fps: f64,
}

impl Controls {
    pub(crate) fn new(fps: f64, stabilization: StabilizationMode) -> Self {
        Self {
            zoom: 1.0,
            torch: TorchMode::Off,
            torch_level: 1.0,
            exposure_index: 0,
            exposure_locked: false,
            focus_locked: false,
            focus_point: None,
            exposure_point: None,
            stabilization,
            fps,
        }
    }

    pub(crate) fn held_focus_trigger(&self) -> FocusTrigger {
        if self.focus_locked || self.focus_point.is_some() {
            FocusTrigger::Start
        } else {
            FocusTrigger::Idle
        }
    }

    pub(crate) fn effective_stabilization(&self, profile: &DeviceProfile) -> StabilizationMode {
        if profile.supports_stabilization() && self.stabilization != StabilizationMode::Off {
            StabilizationMode::Standard
        } else {
            StabilizationMode::Off
        }
    }

    pub(crate) fn set_exposure_bias(&mut self, profile: &DeviceProfile, ev: f64) -> f64 {
        let Some(compensation) = profile.exposure_compensation else {
            self.exposure_index = 0;
            return 0.0;
        };
        let index = (ev / compensation.step).round();
        let index = index.clamp(f64::from(compensation.min), f64::from(compensation.max));
        self.exposure_index = index as i32;
        f64::from(self.exposure_index) * compensation.step
    }

    pub(crate) fn set_zoom(&mut self, profile: &DeviceProfile, zoom: f64) -> f64 {
        self.zoom = zoom.clamp(profile.min_zoom, profile.max_zoom.max(profile.min_zoom));
        self.zoom
    }

    pub(crate) fn set_torch_level(&mut self, level: f64) -> f64 {
        self.torch_level = level.clamp(0.0, 1.0);
        self.torch = if self.torch_level > 0.0 {
            TorchMode::On
        } else {
            TorchMode::Off
        };
        self.torch_level
    }
}

pub(crate) fn apply(
    request: &CaptureRequest,
    profile: &DeviceProfile,
    format: CameraFormat,
    controls: &Controls,
    trigger: FocusTrigger,
) -> Result<(), CameraError> {
    request.set_u8(Tag::ACAMERA_CONTROL_MODE, CONTROL_MODE_AUTO)?;
    request.set_u8(Tag::ACAMERA_CONTROL_AE_MODE, AE_MODE_ON)?;
    let torch_on = profile.has_flash && controls.torch == TorchMode::On;
    request.set_u8(
        Tag::ACAMERA_FLASH_MODE,
        if torch_on {
            FLASH_MODE_TORCH
        } else {
            FLASH_MODE_OFF
        },
    )?;
    if torch_on && profile.torch_strength_levels > 1 {
        let levels = f64::from(profile.torch_strength_levels);
        let level = (controls.torch_level * levels).round().clamp(1.0, levels) as i32;
        request.set_i32s(Tag::ACAMERA_FLASH_STRENGTH_LEVEL, &[level])?;
    }
    match profile.zoom {
        ZoomControl::Ratio => {
            request.set_f32(Tag::ACAMERA_CONTROL_ZOOM_RATIO, controls.zoom as f32)?
        }
        ZoomControl::Crop => request.set_i32s(
            Tag::ACAMERA_SCALER_CROP_REGION,
            &rect_values(crop_region(profile.active_array, controls.zoom)),
        )?,
    }
    if profile.exposure_compensation.is_some() {
        request.set_i32s(
            Tag::ACAMERA_CONTROL_AE_EXPOSURE_COMPENSATION,
            &[controls.exposure_index],
        )?;
    }
    request.set_u8(
        Tag::ACAMERA_CONTROL_AE_LOCK,
        if controls.exposure_locked {
            AE_LOCK_ON
        } else {
            AE_LOCK_OFF
        },
    )?;
    let field = metering_field(profile, controls.zoom);
    if profile.max_exposure_regions > 0 {
        let region = controls
            .exposure_point
            .map(|point| metering_region(field, format, point));
        request.set_i32s(
            Tag::ACAMERA_CONTROL_AE_REGIONS,
            region.as_slice().as_flattened(),
        )?;
    }
    let focusing_on_point = controls.focus_point.is_some() && profile.supports_focus_point();
    let focus_mode = if focusing_on_point {
        AF_MODE_AUTO
    } else {
        profile.continuous_focus_mode
    };
    request.set_u8(Tag::ACAMERA_CONTROL_AF_MODE, focus_mode)?;
    if profile.max_focus_regions > 0 {
        let region = controls
            .focus_point
            .filter(|_| focusing_on_point)
            .map(|point| metering_region(field, format, point));
        request.set_i32s(
            Tag::ACAMERA_CONTROL_AF_REGIONS,
            region.as_slice().as_flattened(),
        )?;
    }
    request.set_u8(Tag::ACAMERA_CONTROL_AF_TRIGGER, trigger.value())?;
    let stabilized = controls.effective_stabilization(profile) != StabilizationMode::Off;
    if profile.video_stabilization {
        request.set_u8(
            Tag::ACAMERA_CONTROL_VIDEO_STABILIZATION_MODE,
            if stabilized {
                VIDEO_STABILIZATION_ON
            } else {
                VIDEO_STABILIZATION_OFF
            },
        )?;
    }
    if profile.optical_stabilization {
        request.set_u8(
            Tag::ACAMERA_LENS_OPTICAL_STABILIZATION_MODE,
            if stabilized {
                OPTICAL_STABILIZATION_ON
            } else {
                OPTICAL_STABILIZATION_OFF
            },
        )?;
    }
    if let Some((low, high)) = fps_range(&profile.fps_ranges, controls.fps) {
        request.set_i32s(Tag::ACAMERA_CONTROL_AE_TARGET_FPS_RANGE, &[low, high])?;
    }
    Ok(())
}

fn rect_values(rect: SensorRect) -> [i32; 4] {
    [rect.left, rect.top, rect.width, rect.height]
}

fn crop_region(active: SensorRect, zoom: f64) -> SensorRect {
    let zoom = zoom.max(1.0);
    let width = ((f64::from(active.width) / zoom).round() as i32).clamp(1, active.width);
    let height = ((f64::from(active.height) / zoom).round() as i32).clamp(1, active.height);
    SensorRect {
        left: (active.width - width) / 2,
        top: (active.height - height) / 2,
        width,
        height,
    }
}

fn metering_field(profile: &DeviceProfile, zoom: f64) -> SensorRect {
    let active = profile.active_array;
    match profile.zoom {
        ZoomControl::Ratio => SensorRect {
            left: 0,
            top: 0,
            width: active.width,
            height: active.height,
        },
        ZoomControl::Crop => crop_region(active, zoom),
    }
}

fn metering_region(field: SensorRect, format: CameraFormat, point: NormalizedPoint) -> [i32; 5] {
    let ratio = f64::from(format.width) / f64::from(format.height.max(1));
    let mut width = f64::from(field.width);
    let mut height = f64::from(field.height);
    if width / height > ratio {
        width = height * ratio;
    } else {
        height = width / ratio;
    }
    let left = f64::from(field.left) + (f64::from(field.width) - width) / 2.0;
    let top = f64::from(field.top) + (f64::from(field.height) - height) / 2.0;
    let side = (width.min(height) * METERING_AREA).round().max(1.0);
    let right_limit = f64::from(field.left + field.width) - side;
    let bottom_limit = f64::from(field.top + field.height) - side;
    let x = (left + point.x * width - side / 2.0).round().clamp(
        f64::from(field.left),
        right_limit.max(f64::from(field.left)),
    );
    let y = (top + point.y * height - side / 2.0)
        .round()
        .clamp(f64::from(field.top), bottom_limit.max(f64::from(field.top)));
    let (x, y, side) = (x as i32, y as i32, side as i32);
    [x, y, x + side, y + side, METERING_WEIGHT_MAX]
}

fn fps_range(ranges: &[(i32, i32)], fps: f64) -> Option<(i32, i32)> {
    let target = fps.round() as i32;
    ranges
        .iter()
        .copied()
        .filter(|&(low, high)| low <= target && target <= high)
        .max_by_key(|&(low, high)| (high == target, low))
        .or_else(|| {
            ranges
                .iter()
                .copied()
                .min_by_key(|&(_, high)| (high - target).abs())
        })
}
