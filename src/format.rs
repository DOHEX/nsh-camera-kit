use std::cmp::Ordering;

use nsh_core::prelude::JsObject;

use crate::error::{CameraError, CameraErrorKind};
use crate::types::{CameraDevice, CameraFacing, CameraFormat, Lens, StabilizationMode};

/// Target frame dimensions in pixels for constraint-based [`CameraFormat`] matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, JsObject)]
#[non_exhaustive]
pub struct Resolution {
    /// Desired frame width in pixels.
    pub width: u32,
    /// Desired frame height in pixels.
    pub height: u32,
}

impl Resolution {
    /// Creates a target [`Resolution`] with `width` and `height` in pixels.
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

/// Configuration for creating or reconfiguring a `CameraSession`.
#[derive(Debug, Clone, PartialEq, JsObject)]
#[non_exhaustive]
pub struct CameraSessionConfig {
    /// Explicit [`CameraDevice`] identifier to bind to.
    ///
    /// When set, device selection targets only this device ID and fails with [`crate::ENOENT`]
    /// if the device is not currently available.
    pub device_id: Option<String>,
    /// Preferred physical mounting direction when selecting a device by constraints.
    pub facing: Option<CameraFacing>,
    /// Preferred optical [`Lens`] role when selecting a device by constraints.
    pub lens: Option<Lens>,
    /// Target resolution in pixels for constraint-based [`CameraFormat`] matching.
    pub target_resolution: Option<Resolution>,
    /// Target frame rate in frames per second for constraint-based [`CameraFormat`] matching.
    pub target_fps: Option<f64>,
    /// Explicit [`CameraFormat`] to use verbatim, bypassing constraint matching heuristics.
    pub format: Option<CameraFormat>,
    /// Explicit frame rate in frames per second paired with an explicit [`CameraFormat`].
    pub fps: Option<f64>,
    /// Preferred hardware video [`StabilizationMode`] (`off`, `auto`, `standard`, or `cinematic`).
    pub stabilization: Option<StabilizationMode>,
    /// Whether app backgrounding automatically suspends capture hardware and emits an
    /// interruption, resuming on foreground return.
    #[prop(default = true)]
    pub pause_in_background: bool,
}

impl Default for CameraSessionConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraSessionConfig {
    /// Creates a default [`CameraSessionConfig`] with constraint matching and `pause_in_background` enabled.
    pub fn new() -> Self {
        Self {
            device_id: None,
            facing: None,
            lens: None,
            target_resolution: None,
            target_fps: None,
            format: None,
            fps: None,
            stabilization: None,
            pause_in_background: true,
        }
    }

    /// Targets an explicit [`CameraDevice`] by its stable `device_id`.
    pub fn with_device_id(mut self, device_id: impl Into<String>) -> Self {
        self.device_id = Some(device_id.into());
        self
    }

    /// Sets the preferred [`CameraFacing`] direction for constraint matching.
    pub fn with_facing(mut self, facing: CameraFacing) -> Self {
        self.facing = Some(facing);
        self
    }

    /// Sets the preferred [`Lens`] role for constraint matching.
    pub fn with_lens(mut self, lens: Lens) -> Self {
        self.lens = Some(lens);
        self
    }

    /// Sets the target [`Resolution`] for constraint-based [`CameraFormat`] matching.
    pub fn with_target_resolution(mut self, resolution: Resolution) -> Self {
        self.target_resolution = Some(resolution);
        self
    }

    /// Sets the target frame rate in frames per second for constraint-based matching.
    pub fn with_target_fps(mut self, fps: f64) -> Self {
        self.target_fps = Some(fps);
        self
    }

    /// Selects an explicit [`CameraFormat`], bypassing constraint matching heuristics.
    pub fn with_format(mut self, format: CameraFormat) -> Self {
        self.format = Some(format);
        self
    }

    /// Sets an explicit frame rate in frames per second paired with [`Self::with_format`].
    pub fn with_fps(mut self, fps: f64) -> Self {
        self.fps = Some(fps);
        self
    }

    /// Sets the preferred hardware video [`StabilizationMode`].
    pub fn with_stabilization(mut self, stabilization: StabilizationMode) -> Self {
        self.stabilization = Some(stabilization);
        self
    }

    /// Sets whether app backgrounding suspends capture hardware automatically.
    pub fn with_pause_in_background(mut self, pause_in_background: bool) -> Self {
        self.pause_in_background = pause_in_background;
        self
    }
}

/// Concrete hardware selection resolved from a [`CameraSessionConfig`] and discovered devices.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ResolvedCaptureConfig {
    /// Selected [`CameraDevice`].
    pub device: CameraDevice,
    /// Selected real [`CameraFormat`] supported by `device`.
    pub format: CameraFormat,
    /// Effective frame rate in frames per second within `format`'s supported range.
    pub fps: f64,
}

/// Resolves `config` against `devices` into a concrete [`CameraDevice`], [`CameraFormat`], and FPS.
///
/// Explicit `device_id` fails with [`CameraErrorKind::DeviceNotFound`] (`ENOENT`) when absent.
/// Explicit `format` (and optional `fps`) bypasses constraint heuristics and fails with
/// [`CameraErrorKind::Unsupported`] (`ERR_UNSUPPORTED`) when not supported by the selected device.
pub fn select_camera_format(
    devices: &[CameraDevice],
    config: &CameraSessionConfig,
) -> Result<ResolvedCaptureConfig, CameraError> {
    let device = select_device(devices, config)?;
    let (format, fps) = select_format_for_device(device, config)?;
    Ok(ResolvedCaptureConfig {
        device: device.clone(),
        format,
        fps,
    })
}

fn select_device<'a>(
    devices: &'a [CameraDevice],
    config: &CameraSessionConfig,
) -> Result<&'a CameraDevice, CameraError> {
    if let Some(device_id) = config.device_id.as_deref() {
        return devices
            .iter()
            .find(|device| device.id == device_id)
            .ok_or_else(|| {
                CameraError::new(
                    CameraErrorKind::DeviceNotFound,
                    format!("camera device `{device_id}` not found"),
                )
            });
    }
    if devices.is_empty() {
        return Err(CameraError::unavailable("no camera devices are available"));
    }
    devices
        .iter()
        .min_by(|a, b| compare_devices(a, b, config.facing, config.lens, config.format))
        .ok_or_else(|| CameraError::unavailable("no camera devices are available"))
}

fn select_format_for_device(
    device: &CameraDevice,
    config: &CameraSessionConfig,
) -> Result<(CameraFormat, f64), CameraError> {
    if let Some(explicit) = config.format {
        let supported = device
            .formats
            .iter()
            .any(|candidate| formats_equal(*candidate, explicit));
        if !supported {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!(
                    "camera format {}x{}@{}-{} is not supported by `{}`",
                    explicit.width, explicit.height, explicit.min_fps, explicit.max_fps, device.id
                ),
            ));
        }
        let (min_fps, max_fps) = normalized_fps_bounds(explicit);
        let fps = match config.fps {
            Some(requested) => {
                if !requested.is_finite() || requested < min_fps || requested > max_fps {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        format!(
                            "requested fps {requested} is outside supported range [{min_fps}, {max_fps}]"
                        ),
                    ));
                }
                requested
            }
            None => max_fps,
        };
        return Ok((explicit, fps));
    }

    if device.formats.is_empty() {
        return Err(CameraError::new(
            CameraErrorKind::Unsupported,
            format!(
                "camera device `{}` exposes no supported capture formats",
                device.id
            ),
        ));
    }

    let target_fps = config.target_fps.or(config.fps);
    let chosen = device
        .formats
        .iter()
        .copied()
        .min_by(|a, b| compare_formats(*a, *b, config.target_resolution, target_fps))
        .ok_or_else(|| {
            CameraError::new(
                CameraErrorKind::Unsupported,
                format!(
                    "camera device `{}` exposes no supported capture formats",
                    device.id
                ),
            )
        })?;

    let (min_fps, max_fps) = normalized_fps_bounds(chosen);
    let fps = match target_fps.filter(|fps| fps.is_finite() && *fps > 0.0) {
        Some(target) => target.clamp(min_fps, max_fps),
        None => max_fps,
    };
    Ok((chosen, fps))
}

fn formats_equal(a: CameraFormat, b: CameraFormat) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.min_fps.total_cmp(&b.min_fps) == Ordering::Equal
        && a.max_fps.total_cmp(&b.max_fps) == Ordering::Equal
}

fn normalized_fps_bounds(format: CameraFormat) -> (f64, f64) {
    let low = if format.min_fps.is_finite() && format.min_fps > 0.0 {
        format.min_fps
    } else {
        1.0
    };
    let high = if format.max_fps.is_finite() && format.max_fps > 0.0 {
        format.max_fps
    } else {
        low
    };
    if low <= high {
        (low, high)
    } else {
        (high, low)
    }
}

fn compare_devices(
    a: &CameraDevice,
    b: &CameraDevice,
    facing: Option<CameraFacing>,
    lens: Option<Lens>,
    explicit_format: Option<CameraFormat>,
) -> Ordering {
    device_rank(a, facing, lens, explicit_format).cmp(&device_rank(
        b,
        facing,
        lens,
        explicit_format,
    ))
}

fn device_rank(
    device: &CameraDevice,
    facing: Option<CameraFacing>,
    lens: Option<Lens>,
    explicit_format: Option<CameraFormat>,
) -> (bool, bool, bool, bool, bool, u8, u8, &str) {
    let lacks_explicit_format = explicit_format.is_some_and(|wanted| {
        !device
            .formats
            .iter()
            .any(|candidate| formats_equal(*candidate, wanted))
    });
    let lacks_formats = device.formats.is_empty();
    let facing_mismatch = facing.is_some_and(|wanted| device.facing != wanted);
    let lens_mismatch = lens.is_some_and(|wanted| device.lens != wanted);
    let not_default = !device.is_default;
    (
        lacks_explicit_format,
        lacks_formats,
        facing_mismatch,
        lens_mismatch,
        not_default,
        default_lens_rank(device.lens),
        default_facing_rank(device.facing),
        device.id.as_str(),
    )
}

fn default_lens_rank(lens: Lens) -> u8 {
    match lens {
        Lens::MultiCam => 0,
        Lens::Wide => 1,
        Lens::External => 2,
        Lens::UltraWide => 3,
        Lens::Telephoto => 4,
        Lens::Unknown => 5,
    }
}

fn default_facing_rank(facing: CameraFacing) -> u8 {
    match facing {
        CameraFacing::Back => 0,
        CameraFacing::Front => 1,
        CameraFacing::External => 2,
        CameraFacing::Unknown => 3,
    }
}

fn compare_formats(
    a: CameraFormat,
    b: CameraFormat,
    target_resolution: Option<Resolution>,
    target_fps: Option<f64>,
) -> Ordering {
    let a_res = resolution_error(a, target_resolution);
    let b_res = resolution_error(b, target_resolution);
    let a_fps = fps_error(a, target_fps);
    let b_fps = fps_error(b, target_fps);

    (a_res + a_fps)
        .total_cmp(&(b_res + b_fps))
        .then_with(|| a_fps.total_cmp(&b_fps))
        .then_with(|| a_res.total_cmp(&b_res))
        .then_with(|| pixel_area(b).cmp(&pixel_area(a)))
        .then_with(|| {
            let (_, a_max) = normalized_fps_bounds(a);
            let (_, b_max) = normalized_fps_bounds(b);
            b_max.total_cmp(&a_max)
        })
        .then_with(|| b.width.cmp(&a.width))
        .then_with(|| b.height.cmp(&a.height))
        .then_with(|| {
            let (a_min, _) = normalized_fps_bounds(a);
            let (b_min, _) = normalized_fps_bounds(b);
            a_min.total_cmp(&b_min)
        })
        .then_with(|| a.max_fps.total_cmp(&b.max_fps))
        .then_with(|| a.min_fps.total_cmp(&b.min_fps))
}

fn resolution_error(format: CameraFormat, target: Option<Resolution>) -> f64 {
    let Some(target) = target else {
        return 0.0;
    };
    let width_err = axis_log_error(format.width, target.width);
    let height_err = axis_log_error(format.height, target.height);
    width_err + height_err
}

fn axis_log_error(actual: u32, target: u32) -> f64 {
    if actual == target {
        return 0.0;
    }
    let actual_f = f64::from(actual.max(1));
    let target_f = f64::from(target.max(1));
    let ratio_err = (actual_f / target_f).ln().abs();
    if actual == 0 || target == 0 {
        ratio_err + 1.0
    } else {
        ratio_err
    }
}

fn fps_error(format: CameraFormat, target_fps: Option<f64>) -> f64 {
    let Some(target) = target_fps.filter(|fps| fps.is_finite() && *fps > 0.0) else {
        return 0.0;
    };
    let (low, high) = normalized_fps_bounds(format);
    if target >= low && target <= high {
        return 0.0;
    }
    let nearest = target.clamp(low, high);
    (nearest.max(f64::MIN_POSITIVE) / target).ln().abs()
}

fn pixel_area(format: CameraFormat) -> u64 {
    u64::from(format.width) * u64::from(format.height)
}
