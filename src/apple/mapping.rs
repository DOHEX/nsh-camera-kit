use std::collections::BTreeMap;
use std::time::Duration;

use crate::error::CameraErrorKind;
use crate::frame::{ColorRange, PixelFormatKind};
use crate::types::{
    Authorization, CameraFacing, CameraFormat, InterruptionReason, Lens, StabilizationMode,
};

pub(crate) const FOURCC_420F: u32 = 0x3432_3066;
pub(crate) const FOURCC_420V: u32 = 0x3432_3076;
pub(crate) const FOURCC_BGRA: u32 = 0x4247_5241;
pub(crate) const FOURCC_F420: u32 = 0x6634_3230;
pub(crate) const FOURCC_Y420: u32 = 0x7934_3230;
pub(crate) const FOURCC_YUY2: u32 = 0x7975_7673;
pub(crate) const FOURCC_YUVF: u32 = 0x7975_7666;

const MIN_HARDWARE_TORCH_LEVEL: f32 = 0.001;
const INTERRUPTION_BACKGROUND: isize = 1;
const INTERRUPTION_AUDIO_IN_USE: isize = 2;
const INTERRUPTION_VIDEO_IN_USE: isize = 3;
const INTERRUPTION_MULTIPLE_FOREGROUND_APPS: isize = 4;
const INTERRUPTION_SYSTEM_PRESSURE: isize = 5;
const INTERRUPTION_SENSITIVE_CONTENT: isize = 6;
const AV_ERROR_DEVICE_ALREADY_USED_BY_ANOTHER_SESSION: isize = -11804;
const AV_ERROR_DEVICE_NOT_CONNECTED: isize = -11814;
const AV_ERROR_APPLICATION_IS_NOT_AUTHORIZED_TO_USE_DEVICE: isize = -11852;
const AV_ERROR_DEVICE_WAS_DISCONNECTED: isize = -11813;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplePlatformPolicy {
    MacOs,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Ios,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawAuthorizationStatus {
    NotDetermined,
    Restricted,
    Denied,
    Authorized,
    Unknown,
}

impl RawAuthorizationStatus {
    #[cfg(target_os = "macos")]
    pub(crate) const fn from_raw(raw: isize) -> Self {
        match raw {
            0 => Self::NotDetermined,
            1 => Self::Restricted,
            2 => Self::Denied,
            3 => Self::Authorized,
            _ => Self::Unknown,
        }
    }
}

pub(crate) fn has_usage_description(value: Option<&str>) -> bool {
    value.is_some_and(|description| !description.trim().is_empty())
}

pub(crate) fn resolve_authorization(
    usage_description: Option<&str>,
    raw_status: RawAuthorizationStatus,
) -> Authorization {
    if !has_usage_description(usage_description) {
        return Authorization::Undeclared;
    }
    match raw_status {
        RawAuthorizationStatus::Authorized => Authorization::Granted,
        RawAuthorizationStatus::NotDetermined | RawAuthorizationStatus::Unknown => {
            Authorization::NotDetermined
        }
        RawAuthorizationStatus::Denied => Authorization::Denied,
        RawAuthorizationStatus::Restricted => Authorization::Restricted,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppleDeviceKind {
    BuiltInUltraWide,
    BuiltInWideAngle,
    BuiltInTelephoto,
    BuiltInDual,
    BuiltInDualWide,
    BuiltInTriple,
    External,
    ContinuityCamera,
    DeskViewCamera,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplePosition {
    Unspecified,
    Back,
    Front,
}

pub(crate) fn classify_device_type_name(name: &str) -> AppleDeviceKind {
    match name {
        "AVCaptureDeviceTypeBuiltInUltraWideCamera" => AppleDeviceKind::BuiltInUltraWide,
        "AVCaptureDeviceTypeBuiltInWideAngleCamera" => AppleDeviceKind::BuiltInWideAngle,
        "AVCaptureDeviceTypeBuiltInTelephotoCamera" => AppleDeviceKind::BuiltInTelephoto,
        "AVCaptureDeviceTypeBuiltInTripleCamera" => AppleDeviceKind::BuiltInTriple,
        "AVCaptureDeviceTypeBuiltInDualWideCamera" => AppleDeviceKind::BuiltInDualWide,
        "AVCaptureDeviceTypeBuiltInDualCamera" | "AVCaptureDeviceTypeBuiltInDuoCamera" => {
            AppleDeviceKind::BuiltInDual
        }
        "AVCaptureDeviceTypeExternal" | "AVCaptureDeviceTypeExternalUnknown" => {
            AppleDeviceKind::External
        }
        "AVCaptureDeviceTypeContinuityCamera" => AppleDeviceKind::ContinuityCamera,
        "AVCaptureDeviceTypeDeskViewCamera" => AppleDeviceKind::DeskViewCamera,
        _ => AppleDeviceKind::Unknown,
    }
}

pub(crate) const fn classify_device(
    policy: ApplePlatformPolicy,
    kind: AppleDeviceKind,
    position: ApplePosition,
) -> (CameraFacing, Lens) {
    let lens = match kind {
        AppleDeviceKind::BuiltInUltraWide => Lens::UltraWide,
        AppleDeviceKind::BuiltInWideAngle => Lens::Wide,
        AppleDeviceKind::BuiltInTelephoto => Lens::Telephoto,
        AppleDeviceKind::BuiltInDual
        | AppleDeviceKind::BuiltInDualWide
        | AppleDeviceKind::BuiltInTriple => Lens::MultiCam,
        AppleDeviceKind::External
        | AppleDeviceKind::ContinuityCamera
        | AppleDeviceKind::DeskViewCamera => Lens::External,
        AppleDeviceKind::Unknown => Lens::Unknown,
    };
    let facing = match position {
        ApplePosition::Back => CameraFacing::Back,
        ApplePosition::Front => CameraFacing::Front,
        ApplePosition::Unspecified => match kind {
            AppleDeviceKind::External
            | AppleDeviceKind::ContinuityCamera
            | AppleDeviceKind::DeskViewCamera => CameraFacing::External,
            AppleDeviceKind::BuiltInWideAngle if matches!(policy, ApplePlatformPolicy::MacOs) => {
                CameraFacing::Front
            }
            _ => CameraFacing::Unknown,
        },
    };
    (facing, lens)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DefaultCandidate {
    pub(crate) id: String,
    pub(crate) kind: AppleDeviceKind,
    pub(crate) facing: CameraFacing,
}

pub(crate) fn select_default_indices(
    policy: ApplePlatformPolicy,
    candidates: &[DefaultCandidate],
    system_default_id: Option<&str>,
    front_default_id: Option<&str>,
) -> Vec<usize> {
    if candidates.is_empty() {
        return Vec::new();
    }
    match policy {
        ApplePlatformPolicy::MacOs => {
            let picked = system_default_id
                .and_then(|id| candidates.iter().position(|entry| entry.id == id))
                .or_else(|| {
                    candidates
                        .iter()
                        .position(|entry| entry.facing != CameraFacing::External)
                })
                .unwrap_or(0);
            vec![picked]
        }
        ApplePlatformPolicy::Ios => {
            let mut defaults = Vec::new();
            let rear = ios_preferred_rear(candidates, system_default_id);
            if let Some(index) = rear {
                defaults.push(index);
            }
            let front = front_default_id
                .and_then(|id| {
                    candidates
                        .iter()
                        .position(|entry| entry.facing == CameraFacing::Front && entry.id == id)
                })
                .or_else(|| {
                    candidates
                        .iter()
                        .position(|entry| entry.facing == CameraFacing::Front)
                });
            if let Some(index) = front
                && !defaults.contains(&index)
            {
                defaults.push(index);
            }
            defaults
        }
    }
}

fn ios_preferred_rear(
    candidates: &[DefaultCandidate],
    system_default_id: Option<&str>,
) -> Option<usize> {
    let preferred_kinds = [
        AppleDeviceKind::BuiltInTriple,
        AppleDeviceKind::BuiltInDualWide,
        AppleDeviceKind::BuiltInDual,
        AppleDeviceKind::BuiltInWideAngle,
    ];
    for kind in preferred_kinds {
        if let Some(index) = candidates
            .iter()
            .position(|entry| entry.facing == CameraFacing::Back && entry.kind == kind)
        {
            return Some(index);
        }
    }
    system_default_id
        .and_then(|id| {
            candidates
                .iter()
                .position(|entry| entry.facing == CameraFacing::Back && entry.id == id)
        })
        .or_else(|| {
            candidates
                .iter()
                .position(|entry| entry.facing == CameraFacing::Back)
        })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawDeviceFormat {
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) media_sub_type: u32,
    pub(crate) fps_ranges: Vec<(f64, f64)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SelectedRawFormat {
    pub(crate) index: usize,
    pub(crate) range_index: usize,
    pub(crate) clamped_fps: f64,
}

fn valid_fps_ranges(ranges: &[(f64, f64)]) -> impl Iterator<Item = (usize, f64, f64)> + '_ {
    ranges
        .iter()
        .copied()
        .enumerate()
        .filter_map(|(index, (min_fps, max_fps))| {
            (min_fps.is_finite() && max_fps.is_finite() && min_fps > 0.0 && max_fps >= min_fps)
                .then_some((index, min_fps, max_fps))
        })
}

fn format_sub_type_rank(sub_type: u32) -> u8 {
    match sub_type {
        FOURCC_420F => 4,
        FOURCC_420V => 3,
        FOURCC_BGRA => 2,
        FOURCC_F420 | FOURCC_Y420 | FOURCC_YUY2 | FOURCC_YUVF => 1,
        _ => 0,
    }
}

pub(crate) fn discover_formats(raw_formats: &[RawDeviceFormat]) -> Vec<CameraFormat> {
    let mut grouped: BTreeMap<(u32, u32), (f64, f64)> = BTreeMap::new();
    for entry in raw_formats {
        if entry.width <= 0 || entry.height <= 0 {
            continue;
        }
        let key = (entry.width as u32, entry.height as u32);
        for (_, min_fps, max_fps) in valid_fps_ranges(&entry.fps_ranges) {
            grouped
                .entry(key)
                .and_modify(|(acc_min, acc_max)| {
                    *acc_min = acc_min.min(min_fps);
                    *acc_max = acc_max.max(max_fps);
                })
                .or_insert((min_fps, max_fps));
        }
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

pub(crate) fn select_raw_format(
    raw_formats: &[RawDeviceFormat],
    target: CameraFormat,
    requested_fps: f64,
) -> Option<SelectedRawFormat> {
    let target_fps = if requested_fps.is_finite() && requested_fps > 0.0 {
        requested_fps
    } else {
        target.max_fps.max(1.0)
    };
    let mut best: Option<(bool, f64, u8, SelectedRawFormat)> = None;
    for (index, entry) in raw_formats.iter().enumerate() {
        if entry.width != target.width as i32 || entry.height != target.height as i32 {
            continue;
        }
        let rank = format_sub_type_rank(entry.media_sub_type);
        for (range_index, min_fps, max_fps) in valid_fps_ranges(&entry.fps_ranges) {
            let clamped_fps = target_fps.clamp(min_fps, max_fps);
            let contains = target_fps >= min_fps && target_fps <= max_fps;
            let distance = (clamped_fps - target_fps).abs();
            let candidate = SelectedRawFormat {
                index,
                range_index,
                clamped_fps,
            };
            let better = match best {
                None => true,
                Some((best_contains, best_distance, best_rank, _)) => {
                    (contains, !best_contains) == (true, true)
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
    }
    best.map(|(_, _, _, selected)| selected)
}

pub(crate) fn fps_to_frame_duration(fps: f64) -> (i64, i32) {
    if !fps.is_finite() || fps <= 0.0 {
        return (1, 30);
    }
    let rounded = fps.round();
    if (fps - rounded).abs() <= 1e-3 && rounded >= 1.0 && rounded <= f64::from(i32::MAX) {
        return (1, rounded as i32);
    }
    let scaled = (fps * 1000.0).round();
    if scaled >= 1.0 && scaled <= f64::from(i32::MAX) {
        (1000, scaled as i32)
    } else {
        (1, 30)
    }
}

pub(crate) const fn classify_pixel_format(fourcc: u32) -> Option<(PixelFormatKind, ColorRange)> {
    match fourcc {
        FOURCC_420F => Some((PixelFormatKind::Nv12, ColorRange::Full)),
        FOURCC_420V => Some((PixelFormatKind::Nv12, ColorRange::Limited)),
        FOURCC_BGRA => Some((PixelFormatKind::Bgra, ColorRange::Full)),
        FOURCC_F420 => Some((PixelFormatKind::Yuv420, ColorRange::Full)),
        FOURCC_Y420 => Some((PixelFormatKind::Yuv420, ColorRange::Limited)),
        FOURCC_YUY2 => Some((PixelFormatKind::Yuy2, ColorRange::Limited)),
        FOURCC_YUVF => Some((PixelFormatKind::Yuy2, ColorRange::Full)),
        _ => None,
    }
}

pub(crate) fn choose_output_fourcc(preferred: Option<PixelFormatKind>, available: &[u32]) -> u32 {
    let order: &[u32] = match preferred {
        Some(PixelFormatKind::Bgra) => &[FOURCC_BGRA, FOURCC_420F, FOURCC_420V],
        Some(PixelFormatKind::Yuy2) => &[
            FOURCC_YUY2,
            FOURCC_YUVF,
            FOURCC_420F,
            FOURCC_420V,
            FOURCC_BGRA,
        ],
        Some(PixelFormatKind::Yuv420) => &[
            FOURCC_F420,
            FOURCC_Y420,
            FOURCC_420F,
            FOURCC_420V,
            FOURCC_BGRA,
        ],
        Some(PixelFormatKind::Nv12) | None => &[FOURCC_420F, FOURCC_420V, FOURCC_BGRA],
    };
    if available.is_empty() {
        return order[0];
    }
    order
        .iter()
        .copied()
        .find(|candidate| available.contains(candidate))
        .unwrap_or(order[0])
}

pub(crate) fn cmtime_to_duration(value: i64, timescale: i32, valid: bool) -> Duration {
    if !valid || value <= 0 || timescale <= 0 {
        return Duration::ZERO;
    }
    let nanos = (u128::from(value as u64) * 1_000_000_000u128) / u128::from(timescale as u32);
    let secs = (nanos / 1_000_000_000u128) as u64;
    let subsec_nanos = (nanos % 1_000_000_000u128) as u32;
    Duration::new(secs, subsec_nanos)
}

pub(crate) fn plane_byte_len(rows: usize, row_stride: usize) -> Option<usize> {
    if rows == 0 || row_stride == 0 {
        return None;
    }
    rows.checked_mul(row_stride)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TorchLevelCommand {
    Off,
    On {
        hardware_level: f32,
        applied_level: f64,
    },
}

pub(crate) fn resolve_torch_level(level: f64) -> TorchLevelCommand {
    let clamped = level.clamp(0.0, 1.0);
    if clamped <= 0.0 {
        return TorchLevelCommand::Off;
    }
    let hardware_level = (clamped as f32).clamp(MIN_HARDWARE_TORCH_LEVEL, 1.0);
    TorchLevelCommand::On {
        hardware_level,
        applied_level: f64::from(hardware_level),
    }
}

pub(crate) fn resolve_stabilization(
    requested: StabilizationMode,
    supported: &[StabilizationMode],
) -> StabilizationMode {
    if requested == StabilizationMode::Off || supported.is_empty() {
        return StabilizationMode::Off;
    }
    if supported.contains(&requested) {
        return requested;
    }
    let fallback_order = match requested {
        StabilizationMode::Cinematic => [StabilizationMode::Standard, StabilizationMode::Auto],
        StabilizationMode::Auto => [StabilizationMode::Standard, StabilizationMode::Cinematic],
        StabilizationMode::Standard => [StabilizationMode::Auto, StabilizationMode::Cinematic],
        StabilizationMode::Off => return StabilizationMode::Off,
    };
    fallback_order
        .into_iter()
        .find(|mode| supported.contains(mode))
        .unwrap_or(StabilizationMode::Off)
}

pub(crate) const fn map_interruption_reason(raw: isize) -> InterruptionReason {
    match raw {
        INTERRUPTION_BACKGROUND => InterruptionReason::Background,
        INTERRUPTION_AUDIO_IN_USE | INTERRUPTION_VIDEO_IN_USE => {
            InterruptionReason::InUseByAnotherClient
        }
        INTERRUPTION_MULTIPLE_FOREGROUND_APPS
        | INTERRUPTION_SYSTEM_PRESSURE
        | INTERRUPTION_SENSITIVE_CONTENT => InterruptionReason::System,
        _ => InterruptionReason::Unknown,
    }
}

pub(crate) const fn map_av_error_kind(code: isize) -> CameraErrorKind {
    match code {
        AV_ERROR_DEVICE_ALREADY_USED_BY_ANOTHER_SESSION => CameraErrorKind::Busy,
        AV_ERROR_DEVICE_NOT_CONNECTED | AV_ERROR_DEVICE_WAS_DISCONNECTED => {
            CameraErrorKind::DeviceNotFound
        }
        AV_ERROR_APPLICATION_IS_NOT_AUTHORIZED_TO_USE_DEVICE => CameraErrorKind::Denied,
        _ => CameraErrorKind::Io,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CameraErrorKind;
    use crate::frame::{ColorRange, PixelFormatKind};
    use crate::types::{
        Authorization, CameraFacing, CameraFormat, InterruptionReason, Lens, StabilizationMode,
    };
    use std::time::Duration;

    #[test]
    fn authorization_requires_non_empty_usage_description_before_avfoundation_status() {
        assert_eq!(
            resolve_authorization(None, RawAuthorizationStatus::Authorized),
            Authorization::Undeclared
        );
        assert_eq!(
            resolve_authorization(Some(""), RawAuthorizationStatus::Authorized),
            Authorization::Undeclared
        );
        assert_eq!(
            resolve_authorization(Some("   \t\n "), RawAuthorizationStatus::NotDetermined),
            Authorization::Undeclared
        );
        assert_eq!(
            resolve_authorization(Some("Camera access"), RawAuthorizationStatus::NotDetermined),
            Authorization::NotDetermined
        );
        assert_eq!(
            resolve_authorization(Some("Camera access"), RawAuthorizationStatus::Restricted),
            Authorization::Restricted
        );
        assert_eq!(
            resolve_authorization(Some("Camera access"), RawAuthorizationStatus::Denied),
            Authorization::Denied
        );
        assert_eq!(
            resolve_authorization(Some("Camera access"), RawAuthorizationStatus::Authorized),
            Authorization::Granted
        );
        assert_eq!(
            resolve_authorization(Some("Camera access"), RawAuthorizationStatus::Unknown),
            Authorization::NotDetermined
        );
    }

    #[test]
    fn device_classification_and_default_selection_cover_macos_and_ios_policies() {
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::MacOs,
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Front,
            ),
            (CameraFacing::Front, Lens::Wide)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::MacOs,
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Unspecified,
            ),
            (CameraFacing::Front, Lens::Wide)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::Ios,
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Unspecified,
            ),
            (CameraFacing::Unknown, Lens::Wide)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::MacOs,
                AppleDeviceKind::External,
                ApplePosition::Unspecified,
            ),
            (CameraFacing::External, Lens::External)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::MacOs,
                AppleDeviceKind::ContinuityCamera,
                ApplePosition::Unspecified,
            ),
            (CameraFacing::External, Lens::External)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::MacOs,
                AppleDeviceKind::DeskViewCamera,
                ApplePosition::Unspecified,
            ),
            (CameraFacing::External, Lens::External)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::Ios,
                AppleDeviceKind::BuiltInDual,
                ApplePosition::Back,
            ),
            (CameraFacing::Back, Lens::MultiCam)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::MacOs,
                AppleDeviceKind::Unknown,
                ApplePosition::Unspecified,
            ),
            (CameraFacing::Unknown, Lens::Unknown)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::Ios,
                AppleDeviceKind::BuiltInTriple,
                ApplePosition::Back,
            ),
            (CameraFacing::Back, Lens::MultiCam)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::Ios,
                AppleDeviceKind::BuiltInUltraWide,
                ApplePosition::Back,
            ),
            (CameraFacing::Back, Lens::UltraWide)
        );
        assert_eq!(
            classify_device(
                ApplePlatformPolicy::Ios,
                AppleDeviceKind::BuiltInTelephoto,
                ApplePosition::Back,
            ),
            (CameraFacing::Back, Lens::Telephoto)
        );

        assert_eq!(
            classify_device_type_name("AVCaptureDeviceTypeBuiltInWideAngleCamera"),
            AppleDeviceKind::BuiltInWideAngle
        );
        assert_eq!(
            classify_device_type_name("AVCaptureDeviceTypeBuiltInTripleCamera"),
            AppleDeviceKind::BuiltInTriple
        );
        assert_eq!(
            classify_device_type_name("AVCaptureDeviceTypeExternal"),
            AppleDeviceKind::External
        );
        assert_eq!(
            classify_device_type_name("AVCaptureDeviceTypeExternalUnknown"),
            AppleDeviceKind::External
        );
        assert_eq!(
            classify_device_type_name("AVCaptureDeviceTypeContinuityCamera"),
            AppleDeviceKind::ContinuityCamera
        );
        assert_eq!(
            classify_device_type_name("AVCaptureDeviceTypeDeskViewCamera"),
            AppleDeviceKind::DeskViewCamera
        );
        assert_eq!(
            classify_device_type_name("AVCaptureDeviceTypeUnrecognized"),
            AppleDeviceKind::Unknown
        );

        let mac_candidates = vec![
            DefaultCandidate {
                id: "usb-1".to_owned(),
                kind: AppleDeviceKind::External,
                facing: CameraFacing::External,
            },
            DefaultCandidate {
                id: "facetime".to_owned(),
                kind: AppleDeviceKind::BuiltInWideAngle,
                facing: CameraFacing::Front,
            },
        ];
        assert_eq!(
            select_default_indices(
                ApplePlatformPolicy::MacOs,
                &mac_candidates,
                Some("usb-1"),
                None,
            ),
            vec![0]
        );
        assert_eq!(
            select_default_indices(ApplePlatformPolicy::MacOs, &mac_candidates, None, None),
            vec![1]
        );

        let ios_candidates = vec![
            DefaultCandidate {
                id: "rear-wide".to_owned(),
                kind: AppleDeviceKind::BuiltInWideAngle,
                facing: CameraFacing::Back,
            },
            DefaultCandidate {
                id: "rear-dual-wide".to_owned(),
                kind: AppleDeviceKind::BuiltInDualWide,
                facing: CameraFacing::Back,
            },
            DefaultCandidate {
                id: "rear-triple".to_owned(),
                kind: AppleDeviceKind::BuiltInTriple,
                facing: CameraFacing::Back,
            },
            DefaultCandidate {
                id: "front-wide".to_owned(),
                kind: AppleDeviceKind::BuiltInWideAngle,
                facing: CameraFacing::Front,
            },
        ];
        assert_eq!(
            select_default_indices(
                ApplePlatformPolicy::Ios,
                &ios_candidates,
                Some("rear-wide"),
                Some("front-wide"),
            ),
            vec![2, 3]
        );
    }

    #[test]
    fn format_discovery_deduplicates_resolutions_and_selects_best_raw_format() {
        let raw = vec![
            RawDeviceFormat {
                width: 0,
                height: 720,
                media_sub_type: FOURCC_420F,
                fps_ranges: vec![(15.0, 30.0)],
            },
            RawDeviceFormat {
                width: 1280,
                height: 720,
                media_sub_type: FOURCC_YUY2,
                fps_ranges: vec![(5.0, 30.0)],
            },
            RawDeviceFormat {
                width: 1280,
                height: 720,
                media_sub_type: FOURCC_420F,
                fps_ranges: vec![(15.0, 60.0)],
            },
            RawDeviceFormat {
                width: 1920,
                height: 1080,
                media_sub_type: FOURCC_420V,
                fps_ranges: vec![(10.0, 30.0)],
            },
        ];

        let discovered = discover_formats(&raw);
        assert_eq!(
            discovered,
            vec![
                CameraFormat::new(1920, 1080, 10.0, 30.0),
                CameraFormat::new(1280, 720, 5.0, 60.0),
            ]
        );

        let chosen_60 = select_raw_format(&raw, CameraFormat::new(1280, 720, 5.0, 60.0), 60.0);
        assert_eq!(
            chosen_60,
            Some(SelectedRawFormat {
                index: 2,
                range_index: 0,
                clamped_fps: 60.0,
            })
        );

        let chosen_10 = select_raw_format(&raw, CameraFormat::new(1280, 720, 5.0, 60.0), 10.0);
        assert_eq!(
            chosen_10,
            Some(SelectedRawFormat {
                index: 1,
                range_index: 0,
                clamped_fps: 10.0,
            })
        );

        assert_eq!(fps_to_frame_duration(30.0), (1, 30));
        assert_eq!(fps_to_frame_duration(29.97), (1000, 29_970));
        assert_eq!(fps_to_frame_duration(0.0), (1, 30));
    }

    #[test]
    fn pixel_format_fourcc_selection_cmtime_and_controls_map_accurately() {
        assert_eq!(
            classify_pixel_format(FOURCC_420F),
            Some((PixelFormatKind::Nv12, ColorRange::Full))
        );
        assert_eq!(
            classify_pixel_format(FOURCC_420V),
            Some((PixelFormatKind::Nv12, ColorRange::Limited))
        );
        assert_eq!(
            classify_pixel_format(FOURCC_BGRA),
            Some((PixelFormatKind::Bgra, ColorRange::Full))
        );
        assert_eq!(
            classify_pixel_format(FOURCC_Y420),
            Some((PixelFormatKind::Yuv420, ColorRange::Limited))
        );
        assert_eq!(
            classify_pixel_format(FOURCC_F420),
            Some((PixelFormatKind::Yuv420, ColorRange::Full))
        );
        assert_eq!(
            classify_pixel_format(FOURCC_YUY2),
            Some((PixelFormatKind::Yuy2, ColorRange::Limited))
        );
        assert_eq!(
            classify_pixel_format(FOURCC_YUVF),
            Some((PixelFormatKind::Yuy2, ColorRange::Full))
        );
        assert_eq!(classify_pixel_format(0xDEAD_BEEF), None);

        let available = [FOURCC_BGRA, FOURCC_420V, FOURCC_420F];
        assert_eq!(choose_output_fourcc(None, &available), FOURCC_420F);
        assert_eq!(
            choose_output_fourcc(Some(PixelFormatKind::Bgra), &available),
            FOURCC_BGRA
        );
        assert_eq!(
            choose_output_fourcc(Some(PixelFormatKind::Nv12), &[FOURCC_420V, FOURCC_BGRA]),
            FOURCC_420V
        );
        assert_eq!(choose_output_fourcc(None, &[]), FOURCC_420F);

        assert_eq!(
            cmtime_to_duration(90_000, 90_000, true),
            Duration::from_secs(1)
        );
        assert_eq!(
            cmtime_to_duration(1_500_000_000, 1_000_000_000, true),
            Duration::from_millis(1500)
        );
        assert_eq!(cmtime_to_duration(-10, 1000, true), Duration::ZERO);
        assert_eq!(cmtime_to_duration(100, 0, true), Duration::ZERO);
        assert_eq!(cmtime_to_duration(100, 100, false), Duration::ZERO);

        assert_eq!(plane_byte_len(0, 64), None);
        assert_eq!(plane_byte_len(64, 0), None);
        assert_eq!(plane_byte_len(usize::MAX, 2), None);
        assert_eq!(plane_byte_len(720, 1280), Some(921_600));

        assert_eq!(resolve_torch_level(0.0), TorchLevelCommand::Off);
        assert_eq!(resolve_torch_level(-0.5), TorchLevelCommand::Off);
        assert_eq!(
            resolve_torch_level(0.5),
            TorchLevelCommand::On {
                hardware_level: 0.5,
                applied_level: 0.5,
            }
        );
        assert_eq!(
            resolve_torch_level(2.0),
            TorchLevelCommand::On {
                hardware_level: 1.0,
                applied_level: 1.0,
            }
        );

        assert_eq!(
            resolve_stabilization(StabilizationMode::Cinematic, &[StabilizationMode::Standard]),
            StabilizationMode::Standard
        );
        assert_eq!(
            resolve_stabilization(StabilizationMode::Off, &[StabilizationMode::Standard]),
            StabilizationMode::Off
        );
        assert_eq!(
            resolve_stabilization(
                StabilizationMode::Auto,
                &[StabilizationMode::Standard, StabilizationMode::Auto]
            ),
            StabilizationMode::Auto
        );

        assert_eq!(map_interruption_reason(1), InterruptionReason::Background);
        assert_eq!(
            map_interruption_reason(2),
            InterruptionReason::InUseByAnotherClient
        );
        assert_eq!(
            map_interruption_reason(3),
            InterruptionReason::InUseByAnotherClient
        );
        assert_eq!(map_interruption_reason(4), InterruptionReason::System);
        assert_eq!(map_interruption_reason(99), InterruptionReason::Unknown);

        assert_eq!(map_av_error_kind(-11804), CameraErrorKind::Busy);
        assert_eq!(map_av_error_kind(-11814), CameraErrorKind::DeviceNotFound);
        assert_eq!(map_av_error_kind(-11852), CameraErrorKind::Denied);
        assert_eq!(map_av_error_kind(-11800), CameraErrorKind::Io);
    }
}
