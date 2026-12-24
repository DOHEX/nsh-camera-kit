use std::collections::BTreeMap;
use std::time::Duration;

use crate::error::CameraErrorKind;
use crate::frame::{ColorRange, PixelFormatKind, Rotation};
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
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    MacOs,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Ios,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) const fn is_ios_capture_environment_supported(
    is_simulator: bool,
    is_mac_catalyst: bool,
) -> bool {
    !is_simulator && !is_mac_catalyst
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum IosInterfaceOrientation {
    #[default]
    Portrait,
    PortraitUpsideDown,
    LandscapeRight,
    LandscapeLeft,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl IosInterfaceOrientation {
    pub(crate) const fn from_ui_interface_raw(raw: isize) -> Option<Self> {
        match raw {
            1 => Some(Self::Portrait),
            2 => Some(Self::PortraitUpsideDown),
            3 => Some(Self::LandscapeRight),
            4 => Some(Self::LandscapeLeft),
            _ => None,
        }
    }

    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::Portrait => 0,
            Self::PortraitUpsideDown => 1,
            Self::LandscapeRight => 2,
            Self::LandscapeLeft => 3,
        }
    }

    pub(crate) const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::PortraitUpsideDown,
            2 => Self::LandscapeRight,
            3 => Self::LandscapeLeft,
            _ => Self::Portrait,
        }
    }

    pub(crate) const fn av_video_orientation_raw(self) -> isize {
        match self {
            Self::Portrait => 1,
            Self::PortraitUpsideDown => 2,
            Self::LandscapeRight => 3,
            Self::LandscapeLeft => 4,
        }
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IosDeviceOrientation {
    Unknown,
    Portrait,
    PortraitUpsideDown,
    LandscapeLeft,
    LandscapeRight,
    FaceUp,
    FaceDown,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl IosDeviceOrientation {
    pub(crate) const fn from_ui_device_raw(raw: isize) -> Self {
        match raw {
            1 => Self::Portrait,
            2 => Self::PortraitUpsideDown,
            3 => Self::LandscapeLeft,
            4 => Self::LandscapeRight,
            5 => Self::FaceUp,
            6 => Self::FaceDown,
            _ => Self::Unknown,
        }
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) const fn interface_from_device_orientation(
    device: IosDeviceOrientation,
) -> Option<IosInterfaceOrientation> {
    match device {
        IosDeviceOrientation::Portrait => Some(IosInterfaceOrientation::Portrait),
        IosDeviceOrientation::PortraitUpsideDown => {
            Some(IosInterfaceOrientation::PortraitUpsideDown)
        }
        IosDeviceOrientation::LandscapeLeft => Some(IosInterfaceOrientation::LandscapeRight),
        IosDeviceOrientation::LandscapeRight => Some(IosInterfaceOrientation::LandscapeLeft),
        IosDeviceOrientation::Unknown
        | IosDeviceOrientation::FaceUp
        | IosDeviceOrientation::FaceDown => None,
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) const fn resolve_interface_orientation(
    scene: Option<IosInterfaceOrientation>,
    device: IosDeviceOrientation,
    previous: IosInterfaceOrientation,
) -> IosInterfaceOrientation {
    if let Some(orientation) = scene {
        return orientation;
    }
    if let Some(orientation) = interface_from_device_orientation(device) {
        return orientation;
    }
    previous
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) const fn ios_video_rotation_angle(
    orientation: IosInterfaceOrientation,
    facing: CameraFacing,
) -> u16 {
    match facing {
        CameraFacing::Back => match orientation {
            IosInterfaceOrientation::Portrait => 90,
            IosInterfaceOrientation::PortraitUpsideDown => 270,
            IosInterfaceOrientation::LandscapeRight => 0,
            IosInterfaceOrientation::LandscapeLeft => 180,
        },
        CameraFacing::Front => match orientation {
            IosInterfaceOrientation::Portrait => 90,
            IosInterfaceOrientation::PortraitUpsideDown => 270,
            IosInterfaceOrientation::LandscapeRight => 180,
            IosInterfaceOrientation::LandscapeLeft => 0,
        },
        CameraFacing::External | CameraFacing::Unknown => 0,
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn rotation_from_clockwise_degrees(degrees: f64) -> Rotation {
    if !degrees.is_finite() {
        return Rotation::Upright;
    }
    let normalized = degrees.rem_euclid(360.0);
    let quarter_turns = ((normalized / 90.0).round() as i64).rem_euclid(4);
    match quarter_turns {
        1 => Rotation::Clockwise90,
        2 => Rotation::Clockwise180,
        3 => Rotation::Clockwise270,
        _ => Rotation::Upright,
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn frame_rotation_for_preview_angle(
    preview_angle: f64,
    output_rotation: f64,
) -> Rotation {
    if !preview_angle.is_finite() || !output_rotation.is_finite() {
        return Rotation::Upright;
    }
    rotation_from_clockwise_degrees(preview_angle - output_rotation)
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
    #[cfg(any(target_os = "macos", target_os = "ios"))]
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

    #[test]
    fn ios_environment_support_excludes_simulator_and_mac_catalyst() {
        assert!(is_ios_capture_environment_supported(false, false));
        assert!(!is_ios_capture_environment_supported(true, false));
        assert!(!is_ios_capture_environment_supported(false, true));
        assert!(!is_ios_capture_environment_supported(true, true));
    }

    #[test]
    fn ios_default_selection_and_format_matching_prefer_multicam_and_allow_explicit_lenses() {
        use crate::format::{CameraSessionConfig, select_camera_format};
        use crate::types::CameraDevice;

        let build_devices = |specs: &[(&str, AppleDeviceKind, ApplePosition)]| {
            let candidates: Vec<DefaultCandidate> = specs
                .iter()
                .map(|(id, kind, position)| {
                    let (facing, _) = classify_device(ApplePlatformPolicy::Ios, *kind, *position);
                    DefaultCandidate {
                        id: (*id).to_owned(),
                        kind: *kind,
                        facing,
                    }
                })
                .collect();
            let defaults = select_default_indices(
                ApplePlatformPolicy::Ios,
                &candidates,
                specs.iter().find_map(|(id, kind, position)| {
                    (*position == ApplePosition::Back && *kind == AppleDeviceKind::BuiltInWideAngle)
                        .then_some(*id)
                }),
                specs.iter().find_map(|(id, _, position)| {
                    (*position == ApplePosition::Front).then_some(*id)
                }),
            );
            specs
                .iter()
                .enumerate()
                .map(|(index, (id, kind, position))| {
                    let (facing, lens) =
                        classify_device(ApplePlatformPolicy::Ios, *kind, *position);
                    CameraDevice::new(*id, *id, facing, lens)
                        .with_default(defaults.contains(&index))
                        .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 60.0)])
                })
                .collect::<Vec<_>>()
        };

        let pro_devices = build_devices(&[
            (
                "rear-ultra-wide",
                AppleDeviceKind::BuiltInUltraWide,
                ApplePosition::Back,
            ),
            (
                "rear-wide",
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Back,
            ),
            (
                "rear-telephoto",
                AppleDeviceKind::BuiltInTelephoto,
                ApplePosition::Back,
            ),
            (
                "rear-dual-wide",
                AppleDeviceKind::BuiltInDualWide,
                ApplePosition::Back,
            ),
            (
                "rear-dual",
                AppleDeviceKind::BuiltInDual,
                ApplePosition::Back,
            ),
            (
                "rear-triple",
                AppleDeviceKind::BuiltInTriple,
                ApplePosition::Back,
            ),
            (
                "front-wide",
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Front,
            ),
        ]);
        let default_ids: Vec<&str> = pro_devices
            .iter()
            .filter(|device| device.is_default)
            .map(|device| device.id.as_str())
            .collect();
        assert_eq!(default_ids, vec!["rear-triple", "front-wide"]);

        let default_selected = select_camera_format(&pro_devices, &CameraSessionConfig::new())
            .expect("default camera resolves");
        assert_eq!(default_selected.device.id, "rear-triple");
        assert_eq!(default_selected.device.lens, Lens::MultiCam);

        for (lens, expected_id) in [
            (Lens::UltraWide, "rear-ultra-wide"),
            (Lens::Wide, "rear-wide"),
            (Lens::Telephoto, "rear-telephoto"),
        ] {
            let chosen = select_camera_format(
                &pro_devices,
                &CameraSessionConfig::new()
                    .with_facing(CameraFacing::Back)
                    .with_lens(lens),
            )
            .expect("physical lens resolves");
            assert_eq!(chosen.device.id, expected_id);
        }

        let explicit_wide = select_camera_format(
            &pro_devices,
            &CameraSessionConfig::new().with_device_id("rear-wide"),
        )
        .expect("explicit device id resolves");
        assert_eq!(explicit_wide.device.id, "rear-wide");

        let dual_wide_devices = build_devices(&[
            (
                "rear-wide",
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Back,
            ),
            (
                "rear-dual-wide",
                AppleDeviceKind::BuiltInDualWide,
                ApplePosition::Back,
            ),
            (
                "rear-dual",
                AppleDeviceKind::BuiltInDual,
                ApplePosition::Back,
            ),
        ]);
        let dual_default = select_camera_format(&dual_wide_devices, &CameraSessionConfig::new())
            .expect("dual-wide resolves");
        assert_eq!(dual_default.device.id, "rear-dual-wide");
        assert_eq!(dual_default.device.lens, Lens::MultiCam);

        let dual_tele_devices = build_devices(&[
            (
                "rear-wide",
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Back,
            ),
            (
                "rear-dual",
                AppleDeviceKind::BuiltInDual,
                ApplePosition::Back,
            ),
        ]);
        let dual_tele_default =
            select_camera_format(&dual_tele_devices, &CameraSessionConfig::new())
                .expect("wide fallback resolves over wide+tele dual");
        assert_eq!(dual_tele_default.device.id, "rear-wide");
        assert_eq!(dual_tele_default.device.lens, Lens::Wide);
        let explicit_dual_tele = select_camera_format(
            &dual_tele_devices,
            &CameraSessionConfig::new()
                .with_facing(CameraFacing::Back)
                .with_lens(Lens::MultiCam),
        )
        .expect("explicit dual multi-cam remains selectable");
        assert_eq!(explicit_dual_tele.device.id, "rear-dual");

        let wide_only_devices = build_devices(&[
            (
                "rear-wide",
                AppleDeviceKind::BuiltInWideAngle,
                ApplePosition::Back,
            ),
            (
                "front-ultra-wide",
                AppleDeviceKind::BuiltInUltraWide,
                ApplePosition::Front,
            ),
        ]);
        let wide_default = select_camera_format(&wide_only_devices, &CameraSessionConfig::new())
            .expect("wide fallback resolves");
        assert_eq!(wide_default.device.id, "rear-wide");
        assert_eq!(wide_default.device.lens, Lens::Wide);
        assert!(wide_only_devices[1].is_default);
    }

    #[test]
    fn all_six_avfoundation_interruption_reason_codes_map_cleanly() {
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
        assert_eq!(map_interruption_reason(5), InterruptionReason::System);
        assert_eq!(map_interruption_reason(6), InterruptionReason::System);
        assert_eq!(map_interruption_reason(0), InterruptionReason::Unknown);
        assert_eq!(map_interruption_reason(7), InterruptionReason::Unknown);
    }

    #[test]
    fn ios_orientation_conversions_invert_device_landscape_and_preserve_previous_when_flat() {
        assert_eq!(
            IosInterfaceOrientation::from_ui_interface_raw(1),
            Some(IosInterfaceOrientation::Portrait)
        );
        assert_eq!(
            IosInterfaceOrientation::from_ui_interface_raw(2),
            Some(IosInterfaceOrientation::PortraitUpsideDown)
        );
        assert_eq!(
            IosInterfaceOrientation::from_ui_interface_raw(3),
            Some(IosInterfaceOrientation::LandscapeRight)
        );
        assert_eq!(
            IosInterfaceOrientation::from_ui_interface_raw(4),
            Some(IosInterfaceOrientation::LandscapeLeft)
        );
        assert_eq!(IosInterfaceOrientation::from_ui_interface_raw(0), None);
        assert_eq!(IosInterfaceOrientation::from_ui_interface_raw(99), None);

        for orientation in [
            IosInterfaceOrientation::Portrait,
            IosInterfaceOrientation::PortraitUpsideDown,
            IosInterfaceOrientation::LandscapeRight,
            IosInterfaceOrientation::LandscapeLeft,
        ] {
            assert_eq!(
                IosInterfaceOrientation::from_u8(orientation.to_u8()),
                orientation
            );
        }
        assert_eq!(
            IosInterfaceOrientation::from_u8(255),
            IosInterfaceOrientation::Portrait
        );

        assert_eq!(
            IosInterfaceOrientation::Portrait.av_video_orientation_raw(),
            1
        );
        assert_eq!(
            IosInterfaceOrientation::PortraitUpsideDown.av_video_orientation_raw(),
            2
        );
        assert_eq!(
            IosInterfaceOrientation::LandscapeRight.av_video_orientation_raw(),
            3
        );
        assert_eq!(
            IosInterfaceOrientation::LandscapeLeft.av_video_orientation_raw(),
            4
        );

        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(1)),
            Some(IosInterfaceOrientation::Portrait)
        );
        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(2)),
            Some(IosInterfaceOrientation::PortraitUpsideDown)
        );
        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(3)),
            Some(IosInterfaceOrientation::LandscapeRight)
        );
        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(4)),
            Some(IosInterfaceOrientation::LandscapeLeft)
        );
        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(0)),
            None
        );
        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(5)),
            None
        );
        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(6)),
            None
        );
        assert_eq!(
            interface_from_device_orientation(IosDeviceOrientation::from_ui_device_raw(99)),
            None
        );

        assert_eq!(
            resolve_interface_orientation(
                Some(IosInterfaceOrientation::LandscapeLeft),
                IosDeviceOrientation::Portrait,
                IosInterfaceOrientation::PortraitUpsideDown,
            ),
            IosInterfaceOrientation::LandscapeLeft
        );
        assert_eq!(
            resolve_interface_orientation(
                None,
                IosDeviceOrientation::LandscapeLeft,
                IosInterfaceOrientation::Portrait,
            ),
            IosInterfaceOrientation::LandscapeRight
        );
        assert_eq!(
            resolve_interface_orientation(
                None,
                IosDeviceOrientation::FaceUp,
                IosInterfaceOrientation::LandscapeLeft,
            ),
            IosInterfaceOrientation::LandscapeLeft
        );
    }

    #[test]
    fn ios_rotation_angles_and_frame_rotations_cover_all_facings_and_offsets() {
        use crate::frame::Rotation;

        let back_cases = [
            (IosInterfaceOrientation::Portrait, 90, Rotation::Clockwise90),
            (
                IosInterfaceOrientation::PortraitUpsideDown,
                270,
                Rotation::Clockwise270,
            ),
            (
                IosInterfaceOrientation::LandscapeRight,
                0,
                Rotation::Upright,
            ),
            (
                IosInterfaceOrientation::LandscapeLeft,
                180,
                Rotation::Clockwise180,
            ),
        ];
        for (orientation, expected_angle, expected_rotation) in back_cases {
            assert_eq!(
                ios_video_rotation_angle(orientation, CameraFacing::Back),
                expected_angle
            );
            assert_eq!(
                frame_rotation_for_preview_angle(
                    f64::from(ios_video_rotation_angle(orientation, CameraFacing::Back)),
                    0.0,
                ),
                expected_rotation
            );
        }

        let front_cases = [
            (IosInterfaceOrientation::Portrait, 90, Rotation::Clockwise90),
            (
                IosInterfaceOrientation::PortraitUpsideDown,
                270,
                Rotation::Clockwise270,
            ),
            (
                IosInterfaceOrientation::LandscapeRight,
                180,
                Rotation::Clockwise180,
            ),
            (IosInterfaceOrientation::LandscapeLeft, 0, Rotation::Upright),
        ];
        for (orientation, expected_angle, expected_rotation) in front_cases {
            assert_eq!(
                ios_video_rotation_angle(orientation, CameraFacing::Front),
                expected_angle
            );
            assert_eq!(
                frame_rotation_for_preview_angle(
                    f64::from(ios_video_rotation_angle(orientation, CameraFacing::Front)),
                    0.0,
                ),
                expected_rotation
            );
        }

        for facing in [CameraFacing::External, CameraFacing::Unknown] {
            for orientation in [
                IosInterfaceOrientation::Portrait,
                IosInterfaceOrientation::PortraitUpsideDown,
                IosInterfaceOrientation::LandscapeRight,
                IosInterfaceOrientation::LandscapeLeft,
            ] {
                assert_eq!(ios_video_rotation_angle(orientation, facing), 0);
                assert_eq!(
                    frame_rotation_for_preview_angle(
                        f64::from(ios_video_rotation_angle(orientation, facing)),
                        0.0,
                    ),
                    Rotation::Upright
                );
            }
        }

        assert_eq!(rotation_from_clockwise_degrees(0.0), Rotation::Upright);
        assert_eq!(rotation_from_clockwise_degrees(90.0), Rotation::Clockwise90);
        assert_eq!(
            rotation_from_clockwise_degrees(180.0),
            Rotation::Clockwise180
        );
        assert_eq!(
            rotation_from_clockwise_degrees(270.0),
            Rotation::Clockwise270
        );
        assert_eq!(
            rotation_from_clockwise_degrees(-90.0),
            Rotation::Clockwise270
        );
        assert_eq!(
            rotation_from_clockwise_degrees(450.0),
            Rotation::Clockwise90
        );
        assert_eq!(rotation_from_clockwise_degrees(360.0), Rotation::Upright);
        assert_eq!(rotation_from_clockwise_degrees(f64::NAN), Rotation::Upright);
        assert_eq!(
            rotation_from_clockwise_degrees(f64::INFINITY),
            Rotation::Upright
        );

        assert_eq!(
            frame_rotation_for_preview_angle(90.0, 180.0),
            Rotation::Clockwise270
        );
        assert_eq!(
            frame_rotation_for_preview_angle(270.0, 180.0),
            Rotation::Clockwise90
        );
        assert_eq!(
            frame_rotation_for_preview_angle(180.0, 180.0),
            Rotation::Upright
        );
        assert_eq!(
            frame_rotation_for_preview_angle(0.0, 180.0),
            Rotation::Clockwise180
        );
        assert_eq!(
            frame_rotation_for_preview_angle(f64::NAN, 180.0),
            Rotation::Upright
        );
        assert_eq!(
            frame_rotation_for_preview_angle(90.0, f64::INFINITY),
            Rotation::Upright
        );
    }

    #[test]
    fn ios_worked_corner_geometry_matches_back_and_front_orientations() {
        use crate::geometry::{CameraViewFit, CameraViewMirror, FramePoint, ViewfinderGeometry};

        let cases = [
            (
                CameraFacing::Back,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::Portrait,
                (200.0, 400.0),
                (200.0, 0.0),
            ),
            (
                CameraFacing::Back,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::PortraitUpsideDown,
                (200.0, 400.0),
                (0.0, 400.0),
            ),
            (
                CameraFacing::Back,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::LandscapeRight,
                (400.0, 200.0),
                (0.0, 0.0),
            ),
            (
                CameraFacing::Back,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::LandscapeLeft,
                (400.0, 200.0),
                (400.0, 200.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::Portrait,
                (200.0, 400.0),
                (0.0, 0.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::PortraitUpsideDown,
                (200.0, 400.0),
                (200.0, 400.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::LandscapeRight,
                (400.0, 200.0),
                (0.0, 200.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Auto,
                IosInterfaceOrientation::LandscapeLeft,
                (400.0, 200.0),
                (400.0, 0.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Off,
                IosInterfaceOrientation::Portrait,
                (200.0, 400.0),
                (200.0, 0.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Off,
                IosInterfaceOrientation::PortraitUpsideDown,
                (200.0, 400.0),
                (0.0, 400.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Off,
                IosInterfaceOrientation::LandscapeRight,
                (400.0, 200.0),
                (400.0, 200.0),
            ),
            (
                CameraFacing::Front,
                CameraViewMirror::Off,
                IosInterfaceOrientation::LandscapeLeft,
                (400.0, 200.0),
                (0.0, 0.0),
            ),
        ];

        for (facing, mirror, orientation, (view_w, view_h), (expected_x, expected_y)) in cases {
            let rotation = frame_rotation_for_preview_angle(
                f64::from(ios_video_rotation_angle(orientation, facing)),
                0.0,
            );
            let mirrored = mirror.resolve(Some(facing));
            let geo = ViewfinderGeometry::new(
                view_w,
                view_h,
                400,
                200,
                rotation,
                CameraViewFit::Contain,
                mirrored,
            )
            .expect("geometry is valid");
            let origin = geo
                .frame_to_view(FramePoint::new(0.0, 0.0))
                .expect("origin projects");
            assert!(
                (origin.x - expected_x).abs() <= 1e-6 && (origin.y - expected_y).abs() <= 1e-6,
                "{facing:?} {mirror:?} {orientation:?}: expected ({expected_x}, {expected_y}), got {origin:?}"
            );
            let bottom_right = geo
                .frame_to_view(FramePoint::new(400.0, 200.0))
                .expect("bottom right projects");
            assert!(
                (bottom_right.x - (view_w - expected_x)).abs() <= 1e-6
                    && (bottom_right.y - (view_h - expected_y)).abs() <= 1e-6,
                "{facing:?} {mirror:?} {orientation:?}: unexpected bottom-right {bottom_right:?}"
            );
        }
    }

    proptest::proptest! {
        #[test]
        fn ios_orientation_geometry_preserves_aspect_mirroring_and_round_trips(
            orientation in proptest::prop_oneof![
                proptest::prelude::Just(IosInterfaceOrientation::Portrait),
                proptest::prelude::Just(IosInterfaceOrientation::PortraitUpsideDown),
                proptest::prelude::Just(IosInterfaceOrientation::LandscapeRight),
                proptest::prelude::Just(IosInterfaceOrientation::LandscapeLeft),
            ],
            facing in proptest::prop_oneof![
                proptest::prelude::Just(CameraFacing::Back),
                proptest::prelude::Just(CameraFacing::Front),
            ],
            fit in proptest::prop_oneof![
                proptest::prelude::Just(crate::geometry::CameraViewFit::Cover),
                proptest::prelude::Just(crate::geometry::CameraViewFit::Contain),
            ],
            mirror in proptest::prop_oneof![
                proptest::prelude::Just(crate::geometry::CameraViewMirror::Auto),
                proptest::prelude::Just(crate::geometry::CameraViewMirror::On),
                proptest::prelude::Just(crate::geometry::CameraViewMirror::Off),
            ],
            view_width in 20.0_f64..2000.0,
            view_height in 20.0_f64..2000.0,
            frame_height in 16_u32..1080,
            extra_width in 1_u32..2000,
            u in 0.0_f64..=1.0,
            v in 0.0_f64..=1.0,
        ) {
            use crate::geometry::{CameraViewFit, CameraViewMirror, ViewPoint, ViewfinderGeometry};
            use crate::types::NormalizedPoint;

            let frame_width = frame_height + extra_width;
            let rotation = frame_rotation_for_preview_angle(
                f64::from(ios_video_rotation_angle(orientation, facing)),
                0.0,
            );
            let mirrored = mirror.resolve(Some(facing));
            if mirror == CameraViewMirror::Auto {
                proptest::prop_assert_eq!(mirrored, facing == CameraFacing::Front);
            }

            let geo = ViewfinderGeometry::new(
                view_width,
                view_height,
                frame_width,
                frame_height,
                rotation,
                fit,
                mirrored,
            ).unwrap();
            let (upright_w, upright_h) = geo.upright_frame_size();
            match orientation {
                IosInterfaceOrientation::Portrait
                | IosInterfaceOrientation::PortraitUpsideDown => {
                    proptest::prop_assert!(upright_h > upright_w);
                }
                IosInterfaceOrientation::LandscapeRight
                | IosInterfaceOrientation::LandscapeLeft => {
                    proptest::prop_assert!(upright_w > upright_h);
                }
            }

            let norm = NormalizedPoint::new(u, v);
            let view_pt = geo.normalized_to_view(norm).unwrap();
            let norm_back = geo.view_to_normalized(view_pt).unwrap();
            proptest::prop_assert!((norm.x - norm_back.x).abs() <= 1e-6);
            proptest::prop_assert!((norm.y - norm_back.y).abs() <= 1e-6);

            let frame_pt = geo.normalized_to_frame(norm).unwrap();
            let view_from_frame = geo.frame_to_view(frame_pt).unwrap();
            let frame_back = geo.view_to_frame(view_from_frame).unwrap();
            proptest::prop_assert!((frame_pt.x - frame_back.x).abs() <= 1e-3);
            proptest::prop_assert!((frame_pt.y - frame_back.y).abs() <= 1e-3);

            let sample_view = ViewPoint::new(u * view_width, v * view_height);
            let round_trip_view = geo
                .normalized_to_view(geo.view_to_normalized(sample_view).unwrap())
                .unwrap();
            proptest::prop_assert!((sample_view.x - round_trip_view.x).abs() <= 1e-3);
            proptest::prop_assert!((sample_view.y - round_trip_view.y).abs() <= 1e-3);

            let rect = geo.content_rect;
            match fit {
                CameraViewFit::Cover => {
                    proptest::prop_assert!(rect.x <= 1e-6);
                    proptest::prop_assert!(rect.y <= 1e-6);
                    proptest::prop_assert!(rect.x + rect.width >= view_width - 1e-6);
                    proptest::prop_assert!(rect.y + rect.height >= view_height - 1e-6);
                }
                CameraViewFit::Contain => {
                    proptest::prop_assert!(rect.x >= -1e-6);
                    proptest::prop_assert!(rect.y >= -1e-6);
                    proptest::prop_assert!(rect.x + rect.width <= view_width + 1e-6);
                    proptest::prop_assert!(rect.y + rect.height <= view_height + 1e-6);
                }
            }
        }
    }
}
