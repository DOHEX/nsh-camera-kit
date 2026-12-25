use std::collections::BTreeMap;
use std::time::Duration;

use crate::error::CameraErrorKind;
use crate::frame::{ColorRange, Frame, PixelFormat, PixelFormatKind, Plane};
use crate::geometry::CameraViewFit;
use crate::types::{Authorization, CameraFacing, CameraFormat, ExposureBiasRange, Lens};

pub(crate) const MF_SUBTYPE_NV12: u128 = 0x3231564e_0000_0010_8000_00aa00389b71;
pub(crate) const MF_SUBTYPE_YUY2: u128 = 0x32595559_0000_0010_8000_00aa00389b71;
pub(crate) const MF_SUBTYPE_I420: u128 = 0x30323449_0000_0010_8000_00aa00389b71;
pub(crate) const MF_SUBTYPE_IYUV: u128 = 0x56555949_0000_0010_8000_00aa00389b71;
pub(crate) const MF_SUBTYPE_YV12: u128 = 0x32315659_0000_0010_8000_00aa00389b71;
pub(crate) const MF_SUBTYPE_RGB32: u128 = 0x00000016_0000_0010_8000_00aa00389b71;
pub(crate) const MF_SUBTYPE_ARGB32: u128 = 0x00000015_0000_0010_8000_00aa00389b71;
pub(crate) const MF_SUBTYPE_MJPG: u128 = 0x47504a4d_0000_0010_8000_00aa00389b71;

pub(crate) const HR_E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
pub(crate) const HR_E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
pub(crate) const HR_E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
pub(crate) const HR_E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
pub(crate) const HR_E_PROP_ID_UNSUPPORTED: i32 = 0x8007_0492_u32 as i32;
pub(crate) const HR_ERROR_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
pub(crate) const HR_ERROR_SHARING_VIOLATION: i32 = 0x8007_0020_u32 as i32;
pub(crate) const HR_ERROR_NOT_SUPPORTED: i32 = 0x8007_0032_u32 as i32;
pub(crate) const HR_ERROR_BUSY: i32 = 0x8007_00AA_u32 as i32;
pub(crate) const HR_ERROR_NO_SUCH_DEVICE: i32 = 0x8007_01B1_u32 as i32;
pub(crate) const HR_ERROR_DEVICE_NOT_CONNECTED: i32 = 0x8007_048F_u32 as i32;
pub(crate) const HR_ERROR_NOT_FOUND: i32 = 0x8007_0490_u32 as i32;
pub(crate) const HR_ERROR_DEVICE_IN_USE: i32 = 0x8007_0964_u32 as i32;
pub(crate) const HR_MF_E_INVALIDMEDIATYPE: i32 = 0xC00D_36B4_u32 as i32;
pub(crate) const HR_MF_E_HW_MFT_FAILED_START_STREAMING: i32 = 0xC00D_3704_u32 as i32;
pub(crate) const HR_MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED: i32 = 0xC00D_3EA2_u32 as i32;
pub(crate) const HR_MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED: i32 = 0xC00D_3EA3_u32 as i32;
pub(crate) const HR_MF_E_NO_CAPTURE_DEVICES_AVAILABLE: i32 = 0xC00D_ABE0_u32 as i32;

pub(crate) const EV_STEP_SIXTH: u64 = 1;
pub(crate) const EV_STEP_QUARTER: u64 = 2;
pub(crate) const EV_STEP_THIRD: u64 = 4;
pub(crate) const EV_STEP_HALF: u64 = 8;
pub(crate) const EV_STEP_FULL: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MfPixelLayout {
    Nv12,
    Yuy2,
    I420,
    Yv12,
    Bgra,
    Mjpeg,
}

impl MfPixelLayout {
    pub(crate) const fn from_subtype(subtype: u128) -> Option<Self> {
        match subtype {
            MF_SUBTYPE_NV12 => Some(Self::Nv12),
            MF_SUBTYPE_YUY2 => Some(Self::Yuy2),
            MF_SUBTYPE_I420 | MF_SUBTYPE_IYUV => Some(Self::I420),
            MF_SUBTYPE_YV12 => Some(Self::Yv12),
            MF_SUBTYPE_RGB32 | MF_SUBTYPE_ARGB32 => Some(Self::Bgra),
            MF_SUBTYPE_MJPG => Some(Self::Mjpeg),
            _ => None,
        }
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) const fn to_subtype(self) -> u128 {
        match self {
            Self::Nv12 => MF_SUBTYPE_NV12,
            Self::Yuy2 => MF_SUBTYPE_YUY2,
            Self::I420 => MF_SUBTYPE_I420,
            Self::Yv12 => MF_SUBTYPE_YV12,
            Self::Bgra => MF_SUBTYPE_RGB32,
            Self::Mjpeg => MF_SUBTYPE_MJPG,
        }
    }

    pub(crate) const fn output_for_mjpeg(preferred: Option<PixelFormatKind>) -> Self {
        match preferred {
            Some(PixelFormatKind::Yuy2) => Self::Yuy2,
            Some(PixelFormatKind::Bgra) => Self::Bgra,
            Some(PixelFormatKind::Yuv420) => Self::I420,
            Some(PixelFormatKind::Nv12) | None => Self::Nv12,
        }
    }

    const fn rank(self, preferred: Option<PixelFormatKind>) -> u8 {
        match preferred {
            Some(PixelFormatKind::Nv12) => match self {
                Self::Nv12 => 10,
                Self::I420 | Self::Yv12 => 8,
                Self::Yuy2 => 6,
                Self::Bgra => 5,
                Self::Mjpeg => 3,
            },
            Some(PixelFormatKind::Yuv420) => match self {
                Self::I420 | Self::Yv12 => 10,
                Self::Nv12 => 8,
                Self::Yuy2 => 6,
                Self::Bgra => 5,
                Self::Mjpeg => 3,
            },
            Some(PixelFormatKind::Yuy2) => match self {
                Self::Yuy2 => 10,
                Self::Nv12 => 8,
                Self::I420 | Self::Yv12 => 7,
                Self::Bgra => 5,
                Self::Mjpeg => 3,
            },
            Some(PixelFormatKind::Bgra) => match self {
                Self::Bgra => 10,
                Self::Nv12 => 7,
                Self::Yuy2 => 6,
                Self::I420 | Self::Yv12 => 5,
                Self::Mjpeg => 4,
            },
            None => match self {
                Self::Nv12 => 10,
                Self::Yuy2 => 8,
                Self::I420 | Self::Yv12 => 7,
                Self::Bgra => 6,
                Self::Mjpeg => 4,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawMfMode {
    pub(crate) native_index: u32,
    pub(crate) subtype: u128,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) min_fps: f64,
    pub(crate) max_fps: f64,
    pub(crate) default_stride: i32,
    pub(crate) color_range: ColorRange,
}

impl RawMfMode {
    fn valid_layout(&self) -> Option<MfPixelLayout> {
        if self.width == 0
            || self.height == 0
            || !self.min_fps.is_finite()
            || !self.max_fps.is_finite()
            || self.min_fps <= 0.0
            || self.max_fps < self.min_fps
        {
            return None;
        }
        MfPixelLayout::from_subtype(self.subtype)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SelectedMfMode {
    pub(crate) native_index: u32,
    pub(crate) output_layout: MfPixelLayout,
    pub(crate) needs_video_processing: bool,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: f64,
    pub(crate) default_stride: i32,
    pub(crate) color_range: ColorRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MfFrameLayout {
    pub(crate) layout: MfPixelLayout,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) stride: i32,
    pub(crate) color_range: ColorRange,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WindowsPrivacySnapshot {
    pub(crate) policy_let_apps_access_camera: Option<u32>,
    pub(crate) hklm_webcam: Option<String>,
    pub(crate) hkcu_webcam: Option<String>,
    pub(crate) hkcu_non_packaged: Option<String>,
}

pub(crate) fn evaluate_windows_privacy(snapshot: &WindowsPrivacySnapshot) -> Authorization {
    if snapshot.policy_let_apps_access_camera == Some(2) {
        return Authorization::Restricted;
    }
    let denied = [
        snapshot.hklm_webcam.as_deref(),
        snapshot.hkcu_webcam.as_deref(),
        snapshot.hkcu_non_packaged.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.trim().eq_ignore_ascii_case("deny"));
    if denied {
        Authorization::Denied
    } else {
        Authorization::Granted
    }
}

pub(crate) const fn map_mf_hresult(hr: i32) -> CameraErrorKind {
    match hr {
        HR_E_ACCESSDENIED => CameraErrorKind::Denied,
        HR_MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED
        | HR_MF_E_HW_MFT_FAILED_START_STREAMING
        | HR_ERROR_SHARING_VIOLATION
        | HR_ERROR_BUSY
        | HR_ERROR_DEVICE_IN_USE => CameraErrorKind::Busy,
        HR_MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED
        | HR_MF_E_NO_CAPTURE_DEVICES_AVAILABLE
        | HR_ERROR_DEVICE_NOT_CONNECTED
        | HR_ERROR_NOT_FOUND
        | HR_ERROR_FILE_NOT_FOUND
        | HR_ERROR_NO_SUCH_DEVICE => CameraErrorKind::DeviceNotFound,
        HR_E_INVALIDARG | HR_MF_E_INVALIDMEDIATYPE => CameraErrorKind::InvalidArgument,
        HR_E_NOTIMPL | HR_E_NOINTERFACE | HR_ERROR_NOT_SUPPORTED | HR_E_PROP_ID_UNSUPPORTED => {
            CameraErrorKind::Unsupported
        }
        _ => CameraErrorKind::Io,
    }
}

pub(crate) fn discover_mf_formats(modes: &[RawMfMode]) -> Vec<CameraFormat> {
    let mut grouped: BTreeMap<(u32, u32), (f64, f64)> = BTreeMap::new();
    for mode in modes {
        if mode.valid_layout().is_none() {
            continue;
        }
        grouped
            .entry((mode.width, mode.height))
            .and_modify(|(acc_min, acc_max)| {
                *acc_min = acc_min.min(mode.min_fps);
                *acc_max = acc_max.max(mode.max_fps);
            })
            .or_insert((mode.min_fps, mode.max_fps));
    }
    let mut formats: Vec<CameraFormat> = grouped
        .into_iter()
        .map(|((width, height), (min_fps, max_fps))| {
            CameraFormat::new(width, height, min_fps, max_fps)
        })
        .collect();
    formats.sort_by(|a, b| {
        (u64::from(b.width) * u64::from(b.height))
            .cmp(&(u64::from(a.width) * u64::from(a.height)))
            .then(b.width.cmp(&a.width))
    });
    formats
}

pub(crate) fn select_mf_mode(
    modes: &[RawMfMode],
    target: CameraFormat,
    fps: f64,
    preferred: Option<PixelFormatKind>,
) -> Option<SelectedMfMode> {
    let target_fps = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        target.max_fps.max(1.0)
    };
    let mut best: Option<(bool, f64, u8, SelectedMfMode)> = None;
    for mode in modes {
        if mode.width != target.width || mode.height != target.height {
            continue;
        }
        let Some(layout) = mode.valid_layout() else {
            continue;
        };
        let clamped_fps = target_fps.clamp(mode.min_fps, mode.max_fps);
        let contains = target_fps >= mode.min_fps && target_fps <= mode.max_fps;
        let distance = (clamped_fps - target_fps).abs();
        let rank = layout.rank(preferred);
        let needs_video_processing = layout == MfPixelLayout::Mjpeg;
        let output_layout = if needs_video_processing {
            MfPixelLayout::output_for_mjpeg(preferred)
        } else {
            layout
        };
        let candidate = SelectedMfMode {
            native_index: mode.native_index,
            output_layout,
            needs_video_processing,
            width: mode.width,
            height: mode.height,
            fps: clamped_fps,
            default_stride: mode.default_stride,
            color_range: mode.color_range,
        };
        let better = match best {
            None => true,
            Some((best_contains, best_distance, best_rank, _)) => {
                (contains && !best_contains)
                    || (contains == best_contains
                        && (distance < best_distance
                            || ((distance - best_distance).abs() <= f64::EPSILON
                                && rank > best_rank)))
            }
        };
        if better {
            best = Some((contains, distance, rank, candidate));
        }
    }
    best.map(|(_, _, _, selected)| selected)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const fn pack_u64_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const fn unpack_u64_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn ratio_to_fps(numerator: u32, denominator: u32) -> Option<f64> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let fps = f64::from(numerator) / f64::from(denominator);
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

pub(crate) fn fps_to_ratio(fps: f64) -> (u32, u32) {
    if !fps.is_finite() || fps <= 0.0 {
        return (30, 1);
    }
    let rounded = fps.round();
    if (fps - rounded).abs() <= 1e-3 && rounded >= 1.0 && rounded <= f64::from(u32::MAX) {
        return (rounded as u32, 1);
    }
    let scaled = (fps * 1000.0).round();
    if scaled >= 1.0 && scaled <= f64::from(u32::MAX) {
        (scaled as u32, 1000)
    } else {
        (30, 1)
    }
}

pub(crate) fn hns_to_duration(hns: i64) -> Duration {
    if hns <= 0 {
        return Duration::ZERO;
    }
    Duration::from_nanos((hns as u64).saturating_mul(100))
}

pub(crate) fn borrow_mf_frame<'a>(
    spec: MfFrameLayout,
    timestamp: Duration,
    data: &'a [u8],
) -> Option<Frame<'a>> {
    if spec.width == 0 || spec.height == 0 || spec.stride < 0 {
        return None;
    }
    let w = spec.width as usize;
    let h = spec.height as usize;
    let stride = spec.stride as usize;
    let pixels = match spec.layout {
        MfPixelLayout::Nv12 => {
            let y_stride = stride.max(w);
            let y_len = y_stride.checked_mul(h)?;
            let uv_rows = h.div_ceil(2);
            let uv_len = y_stride.checked_mul(uv_rows)?;
            let total = y_len.checked_add(uv_len)?;
            if data.len() < total {
                return None;
            }
            PixelFormat::Nv12 {
                y: Plane::new(&data[..y_len], y_stride, 1),
                uv: Plane::new(&data[y_len..total], y_stride, 2),
            }
        }
        MfPixelLayout::I420 | MfPixelLayout::Yv12 => {
            let y_stride = stride.max(w);
            let y_len = y_stride.checked_mul(h)?;
            let c_stride = y_stride.div_ceil(2);
            let c_rows = h.div_ceil(2);
            let c_len = c_stride.checked_mul(c_rows)?;
            let c1_end = y_len.checked_add(c_len)?;
            let c2_end = c1_end.checked_add(c_len)?;
            if data.len() < c2_end {
                return None;
            }
            let y = Plane::new(&data[..y_len], y_stride, 1);
            let first = Plane::new(&data[y_len..c1_end], c_stride, 1);
            let second = Plane::new(&data[c1_end..c2_end], c_stride, 1);
            if spec.layout == MfPixelLayout::Yv12 {
                PixelFormat::Yuv420 {
                    y,
                    u: second,
                    v: first,
                }
            } else {
                PixelFormat::Yuv420 {
                    y,
                    u: first,
                    v: second,
                }
            }
        }
        MfPixelLayout::Yuy2 => {
            let min_stride = w.div_ceil(2).checked_mul(4)?;
            let row_stride = stride.max(min_stride);
            let total = row_stride.checked_mul(h)?;
            if data.len() < total {
                return None;
            }
            PixelFormat::Yuy2(Plane::new(&data[..total], row_stride, 2))
        }
        MfPixelLayout::Bgra => {
            let min_stride = w.checked_mul(4)?;
            let row_stride = stride.max(min_stride);
            let total = row_stride.checked_mul(h)?;
            if data.len() < total {
                return None;
            }
            PixelFormat::Bgra(Plane::new(&data[..total], row_stride, 4))
        }
        MfPixelLayout::Mjpeg => return None,
    };

    Frame::new(spec.width, spec.height, pixels)
        .ok()
        .map(|frame| {
            frame
                .with_color_range(spec.color_range)
                .with_timestamp(timestamp)
        })
}

pub(crate) fn flip_bottom_up_into(
    spec: MfFrameLayout,
    data: &[u8],
    scratch: &mut Vec<u8>,
) -> Option<usize> {
    if spec.width == 0 || spec.height == 0 || spec.stride >= 0 {
        return None;
    }
    let abs_stride = usize::try_from(spec.stride.checked_neg()?).ok()?;
    let w = spec.width as usize;
    let h = spec.height as usize;
    let min_stride = match spec.layout {
        MfPixelLayout::Bgra => w.checked_mul(4)?,
        MfPixelLayout::Yuy2 => w.div_ceil(2).checked_mul(4)?,
        _ => return None,
    };
    if abs_stride < min_stride {
        return None;
    }
    let total = abs_stride.checked_mul(h)?;
    if data.len() < total {
        return None;
    }
    scratch.resize(total, 0);
    for row in 0..h {
        let src_row = h - 1 - row;
        let src_start = src_row * abs_stride;
        let dst_start = row * abs_stride;
        scratch[dst_start..dst_start + abs_stride]
            .copy_from_slice(&data[src_start..src_start + abs_stride]);
    }
    Some(abs_stride)
}

pub(crate) fn stable_mf_device_id(symbolic_link: &str) -> String {
    format!("mf:{}", symbolic_link.trim().to_ascii_lowercase())
}

pub(crate) fn classify_mf_device(symbolic_link: &str, friendly_name: &str) -> (CameraFacing, Lens) {
    let link_lower = symbolic_link.to_ascii_lowercase();
    let name_lower = friendly_name.to_ascii_lowercase();
    if name_lower.contains("rear") || name_lower.contains("back") {
        return (CameraFacing::Back, Lens::Wide);
    }
    if name_lower.contains("front") || name_lower.contains("integrated") {
        return (CameraFacing::Front, Lens::Wide);
    }
    if link_lower.contains("usb#") || link_lower.contains("usb\\") {
        return (CameraFacing::External, Lens::External);
    }
    (CameraFacing::Unknown, Lens::Unknown)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn select_default_device_index(facings: &[CameraFacing]) -> Option<usize> {
    if facings.is_empty() {
        return None;
    }
    facings
        .iter()
        .position(|facing| *facing == CameraFacing::Front)
        .or_else(|| {
            facings
                .iter()
                .position(|facing| *facing != CameraFacing::External)
        })
        .or(Some(0))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ZoomRangeSpec {
    min_raw: i32,
    max_raw: i32,
    step: i32,
    max_zoom: f64,
}

impl ZoomRangeSpec {
    pub(crate) fn from_raw(min_raw: i32, max_raw: i32, step: i32) -> Option<Self> {
        if max_raw <= min_raw {
            return None;
        }
        let max_zoom = if min_raw >= 100 {
            (f64::from(max_raw) / f64::from(min_raw)).clamp(1.0, 16.0)
        } else {
            let span = f64::from(max_raw - min_raw);
            (1.0 + (span / 100.0).clamp(0.5, 9.0)).clamp(1.0, 10.0)
        };
        Some(Self {
            min_raw,
            max_raw,
            step: step.max(1),
            max_zoom,
        })
    }

    pub(crate) const fn max_zoom(&self) -> f64 {
        self.max_zoom
    }

    pub(crate) fn zoom_to_raw(&self, zoom: f64) -> i32 {
        if self.max_zoom <= 1.0 || self.max_raw <= self.min_raw {
            return self.min_raw;
        }
        let ratio =
            ((zoom.clamp(1.0, self.max_zoom) - 1.0) / (self.max_zoom - 1.0)).clamp(0.0, 1.0);
        let span = f64::from(self.max_raw - self.min_raw);
        let raw = (f64::from(self.min_raw) + ratio * span).round() as i32;
        let offset = raw.saturating_sub(self.min_raw);
        let snapped = self
            .min_raw
            .saturating_add((offset / self.step) * self.step);
        snapped.clamp(self.min_raw, self.max_raw)
    }

    pub(crate) fn raw_to_zoom(&self, raw: i32) -> f64 {
        if self.max_zoom <= 1.0 || self.max_raw <= self.min_raw {
            return 1.0;
        }
        let clamped = raw.clamp(self.min_raw, self.max_raw);
        let ratio = f64::from(clamped - self.min_raw) / f64::from(self.max_raw - self.min_raw);
        1.0 + ratio * (self.max_zoom - 1.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EvCompensationSpec {
    step_flag: u64,
    steps_per_ev: i32,
    min_steps: i32,
    max_steps: i32,
    range: ExposureBiasRange,
}

impl EvCompensationSpec {
    pub(crate) fn new(capability_flags: u64, min_ev: i32, max_ev: i32) -> Option<Self> {
        if max_ev <= min_ev {
            return None;
        }
        let (step_flag, steps_per_ev) = if (capability_flags & EV_STEP_SIXTH) != 0 {
            (EV_STEP_SIXTH, 6)
        } else if (capability_flags & EV_STEP_QUARTER) != 0 {
            (EV_STEP_QUARTER, 4)
        } else if (capability_flags & EV_STEP_THIRD) != 0 {
            (EV_STEP_THIRD, 3)
        } else if (capability_flags & EV_STEP_HALF) != 0 {
            (EV_STEP_HALF, 2)
        } else if (capability_flags & EV_STEP_FULL) != 0 {
            (EV_STEP_FULL, 1)
        } else {
            return None;
        };
        let min_steps = min_ev.checked_mul(steps_per_ev)?;
        let max_steps = max_ev.checked_mul(steps_per_ev)?;
        Some(Self {
            step_flag,
            steps_per_ev,
            min_steps,
            max_steps,
            range: ExposureBiasRange::new(f64::from(min_ev), f64::from(max_ev)),
        })
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) const fn step_flag(&self) -> u64 {
        self.step_flag
    }

    pub(crate) const fn range(&self) -> ExposureBiasRange {
        self.range
    }

    pub(crate) fn ev_to_raw(&self, ev: f64) -> i32 {
        let clamped = ev.clamp(self.range.min, self.range.max);
        ((clamped * f64::from(self.steps_per_ev)).round() as i32)
            .clamp(self.min_steps, self.max_steps)
    }

    pub(crate) fn raw_to_ev(&self, raw_steps: i32) -> f64 {
        f64::from(raw_steps.clamp(self.min_steps, self.max_steps)) / f64::from(self.steps_per_ev)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DrawRect {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Affine2D {
    pub(crate) m11: f32,
    pub(crate) m12: f32,
    pub(crate) m21: f32,
    pub(crate) m22: f32,
    pub(crate) m31: f32,
    pub(crate) m32: f32,
}

impl Affine2D {
    pub(crate) fn mirrored_horizontally(self, view_width: f32) -> Self {
        Self {
            m11: -self.m11,
            m12: -self.m12,
            m21: self.m21,
            m22: self.m22,
            m31: view_width * self.m11 + self.m31,
            m32: view_width * self.m12 + self.m32,
        }
    }
}

pub(crate) fn compute_preview_draw_rect(
    view_size: (f32, f32),
    frame_size: (u32, u32),
    fit: CameraViewFit,
) -> Option<DrawRect> {
    let (view_w, view_h) = view_size;
    let (frame_w, frame_h) = frame_size;
    if !view_w.is_finite()
        || !view_h.is_finite()
        || view_w <= 0.0
        || view_h <= 0.0
        || frame_w == 0
        || frame_h == 0
    {
        return None;
    }
    let fw = frame_w as f32;
    let fh = frame_h as f32;
    let scale_x = view_w / fw;
    let scale_y = view_h / fh;
    let scale = match fit {
        CameraViewFit::Cover => scale_x.max(scale_y),
        CameraViewFit::Contain => scale_x.min(scale_y),
    };
    let width = fw * scale;
    let height = fh * scale;
    let left = (view_w - width) * 0.5;
    let top = (view_h - height) * 0.5;
    Some(DrawRect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::error::CameraErrorKind;
    use crate::frame::{ColorRange, FrameRect, PixelFormat, PixelFormatKind, Rotation};
    use crate::geometry::{CameraViewFit, ViewPoint, ViewfinderGeometry};
    use crate::types::{Authorization, CameraFacing, CameraFormat, ExposureBiasRange, Lens};

    #[test]
    fn format_discovery_and_selection_prefers_native_uncompressed_and_supports_mjpeg_decoding() {
        let modes = vec![
            RawMfMode {
                native_index: 0,
                subtype: MF_SUBTYPE_MJPG,
                width: 1920,
                height: 1080,
                min_fps: 30.0,
                max_fps: 30.0,
                default_stride: 0,
                color_range: ColorRange::Full,
            },
            RawMfMode {
                native_index: 1,
                subtype: MF_SUBTYPE_YUY2,
                width: 1280,
                height: 720,
                min_fps: 15.0,
                max_fps: 30.0,
                default_stride: 2560,
                color_range: ColorRange::Limited,
            },
            RawMfMode {
                native_index: 2,
                subtype: MF_SUBTYPE_NV12,
                width: 1280,
                height: 720,
                min_fps: 15.0,
                max_fps: 30.0,
                default_stride: 1280,
                color_range: ColorRange::Limited,
            },
            RawMfMode {
                native_index: 3,
                subtype: 0x1111_2222_3333_4444_5555_6666_7777_8888,
                width: 640,
                height: 480,
                min_fps: 30.0,
                max_fps: 30.0,
                default_stride: 640,
                color_range: ColorRange::Limited,
            },
        ];

        assert_eq!(fps_to_ratio(30.0), (30, 1));
        assert_eq!(fps_to_ratio(29.97), (29_970, 1000));

        let discovered = discover_mf_formats(&modes);
        assert_eq!(
            discovered,
            vec![
                CameraFormat::new(1920, 1080, 30.0, 30.0),
                CameraFormat::new(1280, 720, 15.0, 30.0),
            ]
        );

        let hd_nv12 = select_mf_mode(
            &modes,
            CameraFormat::new(1280, 720, 15.0, 30.0),
            24.0,
            Some(PixelFormatKind::Nv12),
        )
        .expect("NV12 mode selected");
        assert_eq!(hd_nv12.native_index, 2);
        assert_eq!(hd_nv12.output_layout, MfPixelLayout::Nv12);
        assert_eq!(hd_nv12.fps, 24.0);
        assert!(!hd_nv12.needs_video_processing);

        let hd_yuy2 = select_mf_mode(
            &modes,
            CameraFormat::new(1280, 720, 15.0, 30.0),
            30.0,
            Some(PixelFormatKind::Yuy2),
        )
        .expect("YUY2 mode selected");
        assert_eq!(hd_yuy2.native_index, 1);
        assert_eq!(hd_yuy2.output_layout, MfPixelLayout::Yuy2);
        assert!(!hd_yuy2.needs_video_processing);

        let full_hd = select_mf_mode(
            &modes,
            CameraFormat::new(1920, 1080, 30.0, 30.0),
            30.0,
            Some(PixelFormatKind::Bgra),
        )
        .expect("MJPG mode selected with video processing output");
        assert_eq!(full_hd.native_index, 0);
        assert_eq!(full_hd.output_layout, MfPixelLayout::Bgra);
        assert!(full_hd.needs_video_processing);
    }

    #[test]
    fn hresult_and_privacy_mapping_cover_eacces_ebusy_enoent_and_unsupported() {
        assert_eq!(map_mf_hresult(HR_E_ACCESSDENIED), CameraErrorKind::Denied);
        assert_eq!(
            map_mf_hresult(HR_MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED),
            CameraErrorKind::Busy
        );
        assert_eq!(
            map_mf_hresult(HR_MF_E_HW_MFT_FAILED_START_STREAMING),
            CameraErrorKind::Busy
        );
        assert_eq!(
            map_mf_hresult(HR_ERROR_SHARING_VIOLATION),
            CameraErrorKind::Busy
        );
        assert_eq!(
            map_mf_hresult(HR_MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED),
            CameraErrorKind::DeviceNotFound
        );
        assert_eq!(
            map_mf_hresult(HR_MF_E_NO_CAPTURE_DEVICES_AVAILABLE),
            CameraErrorKind::DeviceNotFound
        );
        assert_eq!(
            map_mf_hresult(HR_ERROR_DEVICE_NOT_CONNECTED),
            CameraErrorKind::DeviceNotFound
        );
        assert_eq!(
            map_mf_hresult(HR_E_INVALIDARG),
            CameraErrorKind::InvalidArgument
        );
        assert_eq!(
            map_mf_hresult(HR_MF_E_INVALIDMEDIATYPE),
            CameraErrorKind::InvalidArgument
        );
        assert_eq!(map_mf_hresult(HR_E_NOTIMPL), CameraErrorKind::Unsupported);
        assert_eq!(
            map_mf_hresult(HR_E_PROP_ID_UNSUPPORTED),
            CameraErrorKind::Unsupported
        );
        assert_eq!(map_mf_hresult(0x8000_4005_u32 as i32), CameraErrorKind::Io);

        assert_eq!(
            evaluate_windows_privacy(&WindowsPrivacySnapshot::default()),
            Authorization::Granted
        );
        assert_eq!(
            evaluate_windows_privacy(&WindowsPrivacySnapshot {
                policy_let_apps_access_camera: Some(2),
                ..Default::default()
            }),
            Authorization::Restricted
        );
        assert_eq!(
            evaluate_windows_privacy(&WindowsPrivacySnapshot {
                hkcu_non_packaged: Some("Deny".to_owned()),
                ..Default::default()
            }),
            Authorization::Denied
        );
        assert_eq!(
            evaluate_windows_privacy(&WindowsPrivacySnapshot {
                hklm_webcam: Some("deny".to_owned()),
                ..Default::default()
            }),
            Authorization::Denied
        );
    }

    #[test]
    fn borrow_mf_frame_supports_nv12_yuy2_bgra_and_bottom_up_flip() {
        let mut nv12 = vec![0u8; 6 * 2 + 6];
        nv12[0..4].copy_from_slice(&[11, 22, 33, 44]);
        nv12[6..10].copy_from_slice(&[55, 66, 77, 88]);
        nv12[12..16].copy_from_slice(&[128, 129, 130, 131]);
        let frame = borrow_mf_frame(
            MfFrameLayout {
                layout: MfPixelLayout::Nv12,
                width: 4,
                height: 2,
                stride: 6,
                color_range: ColorRange::Limited,
            },
            hns_to_duration(330_000),
            &nv12,
        )
        .expect("NV12 borrows zero-copy");
        assert!(matches!(frame.pixels(), PixelFormat::Nv12 { .. }));
        assert_eq!(frame.timestamp(), Duration::from_millis(33));
        let mut luma = [0u8; 8];
        frame
            .crop_luma_into(FrameRect::new(0, 0, 4, 2), &mut luma)
            .unwrap();
        assert_eq!(luma, [11, 22, 33, 44, 55, 66, 77, 88]);

        let bottom_up_bgra = vec![1, 2, 3, 255, 4, 5, 6, 255, 10, 20, 30, 255, 40, 50, 60, 255];
        let mut scratch = Vec::new();
        let layout = MfFrameLayout {
            layout: MfPixelLayout::Bgra,
            width: 2,
            height: 2,
            stride: -8,
            color_range: ColorRange::Full,
        };
        let flipped_stride =
            flip_bottom_up_into(layout, &bottom_up_bgra, &mut scratch).expect("flips bottom-up");
        assert_eq!(flipped_stride, 8);
        let upright = borrow_mf_frame(
            MfFrameLayout {
                stride: flipped_stride as i32,
                ..layout
            },
            Duration::ZERO,
            &scratch,
        )
        .expect("flipped BGRA borrows");
        let mut rgba = [0u8; 16];
        upright.rgba_into(&mut rgba).unwrap();
        assert_eq!(&rgba[0..4], &[30, 20, 10, 255]);
        assert_eq!(&rgba[8..12], &[3, 2, 1, 255]);
    }

    #[test]
    fn device_classification_and_control_range_mapping_are_deterministic() {
        assert_eq!(
            stable_mf_device_id(r"\\?\USB#VID_046D&PID_082D#1234#{e5323777}"),
            r"mf:\\?\usb#vid_046d&pid_082d#1234#{e5323777}"
        );
        assert_eq!(
            classify_mf_device(r"\\?\USB#VID_046D&PID_082D", "HD Pro Webcam C920"),
            (CameraFacing::External, Lens::External)
        );
        assert_eq!(
            classify_mf_device(r"\\?\ACPI#CAMERA", "Integrated Camera"),
            (CameraFacing::Front, Lens::Wide)
        );
        assert_eq!(
            classify_mf_device(r"\\?\ACPI#CAMERA", "Rear Camera"),
            (CameraFacing::Back, Lens::Wide)
        );

        let zoom = ZoomRangeSpec::from_raw(100, 400, 10).expect("valid zoom spec");
        assert_eq!(zoom.max_zoom(), 4.0);
        assert_eq!(zoom.zoom_to_raw(2.5), 250);
        assert!((zoom.raw_to_zoom(250) - 2.5).abs() < 1e-6);
        assert_eq!(zoom.zoom_to_raw(10.0), 400);

        let ev = EvCompensationSpec::new(EV_STEP_THIRD, -2, 2).expect("valid EV spec");
        assert_eq!(ev.range(), ExposureBiasRange::new(-2.0, 2.0));
        assert_eq!(ev.ev_to_raw(1.0), 3);
        assert_eq!(ev.ev_to_raw(-2.0), -6);
        assert_eq!(ev.ev_to_raw(5.0), 6);
        assert!((ev.raw_to_ev(3) - 1.0).abs() < 1e-6);
        assert!((ev.raw_to_ev(-6) - (-2.0)).abs() < 1e-6);
    }

    #[test]
    fn preview_draw_rect_and_mirror_transform_match_viewfinder_geometry() {
        let cover_rect =
            compute_preview_draw_rect((400.0, 400.0), (1280, 720), CameraViewFit::Cover)
                .expect("cover draw rect");
        let cover_geo = ViewfinderGeometry::new(
            400.0,
            400.0,
            1280,
            720,
            Rotation::Upright,
            CameraViewFit::Cover,
            false,
        )
        .unwrap();
        assert!((f64::from(cover_rect.left) - cover_geo.content_rect.x).abs() < 1e-3);
        assert!((f64::from(cover_rect.top) - cover_geo.content_rect.y).abs() < 1e-3);
        assert!(
            (f64::from(cover_rect.right - cover_rect.left) - cover_geo.content_rect.width).abs()
                < 1e-3
        );
        assert!(
            (f64::from(cover_rect.bottom - cover_rect.top) - cover_geo.content_rect.height).abs()
                < 1e-3
        );

        let contain_rect =
            compute_preview_draw_rect((400.0, 400.0), (1280, 720), CameraViewFit::Contain)
                .expect("contain draw rect");
        let contain_geo = ViewfinderGeometry::new(
            400.0,
            400.0,
            1280,
            720,
            Rotation::Upright,
            CameraViewFit::Contain,
            true,
        )
        .unwrap();
        assert!((f64::from(contain_rect.left) - contain_geo.content_rect.x).abs() < 1e-3);
        assert!((f64::from(contain_rect.top) - contain_geo.content_rect.y).abs() < 1e-3);

        let world = Affine2D {
            m11: 2.0,
            m12: 0.0,
            m21: 0.0,
            m22: 2.0,
            m31: 100.0,
            m32: 50.0,
        };
        let mirrored = world.mirrored_horizontally(400.0);
        let transform = |m: Affine2D, x: f32, y: f32| -> (f32, f32) {
            (m.m11 * x + m.m21 * y + m.m31, m.m12 * x + m.m22 * y + m.m32)
        };
        assert_eq!(transform(mirrored, 0.0, 10.0), (900.0, 70.0));
        assert_eq!(transform(mirrored, 400.0, 10.0), (100.0, 70.0));

        let view_pt = contain_geo
            .frame_to_view(crate::geometry::FramePoint::new(0.0, 0.0))
            .unwrap();
        assert_eq!(
            view_pt,
            ViewPoint::new(
                contain_geo.content_rect.x + contain_geo.content_rect.width,
                contain_geo.content_rect.y,
            )
        );
    }
}
