use nsh_core::prelude::{JsObject, PropEnum};

use crate::error::{CameraError, CameraErrorKind};

/// Physical mounting direction of a [`CameraDevice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum CameraFacing {
    /// Camera facing away from the user.
    Back,
    /// Camera facing toward the user.
    Front,
    /// Externally attached camera such as a USB webcam.
    External,
    /// Camera facing direction could not be determined by the platform.
    #[default]
    Unknown,
}

/// Optical role of a [`CameraDevice`], distinguishing multi-camera logical composites from single physical sensors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum Lens {
    /// Ultra-wide physical lens.
    UltraWide,
    /// Standard wide-angle physical lens.
    Wide,
    /// Telephoto physical lens.
    Telephoto,
    /// Logical composite camera that switches across physical lenses automatically.
    MultiCam,
    /// External camera lens such as a USB webcam.
    External,
    /// Optical role could not be determined by the platform.
    #[default]
    Unknown,
}

/// Operating system permission state for camera access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PropEnum)]
#[non_exhaustive]
pub enum Authorization {
    /// Camera access has been granted to the app.
    Granted,
    /// The user has not yet been prompted for camera access.
    NotDetermined,
    /// Camera access was explicitly denied by the user.
    Denied,
    /// Camera access is restricted by system policy or parental controls.
    Restricted,
    /// Required camera usage description, permission, or entitlement is missing from app metadata.
    Undeclared,
    /// Camera capture is unavailable on this platform or device.
    Unavailable,
}

/// Supported exposure compensation (EV) range for a [`CameraDevice`].
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct ExposureBiasRange {
    /// Minimum supported exposure bias in EV stops.
    pub min: f64,
    /// Maximum supported exposure bias in EV stops.
    pub max: f64,
}

impl ExposureBiasRange {
    /// Creates an exposure bias range from `min` to `max` EV stops.
    pub const fn new(min: f64, max: f64) -> Self {
        Self { min, max }
    }
}

/// A real hardware capture configuration supported by a [`CameraDevice`].
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct CameraFormat {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Minimum supported frame rate in frames per second.
    pub min_fps: f64,
    /// Maximum supported frame rate in frames per second.
    pub max_fps: f64,
}

impl CameraFormat {
    /// Creates a hardware capture format with pixel dimensions and supported frame-rate range.
    pub const fn new(width: u32, height: u32, min_fps: f64, max_fps: f64) -> Self {
        Self {
            width,
            height,
            min_fps,
            max_fps,
        }
    }
}

/// A physical or logical camera endpoint discovered through `Camera`.
#[derive(Debug, Clone, PartialEq, JsObject)]
#[non_exhaustive]
pub struct CameraDevice {
    /// Stable platform identifier for this camera endpoint.
    pub id: String,
    /// Human-readable device label suitable for display in a camera picker.
    pub label: String,
    /// Physical mounting direction of this camera.
    pub facing: CameraFacing,
    /// Optical lens role of this camera.
    pub lens: Lens,
    /// Whether the platform considers this camera the default choice for its facing or system.
    pub is_default: bool,
    /// Whether this camera has a controllable torch (flashlight).
    pub has_torch: bool,
    /// Whether this camera supports variable torch intensity levels.
    pub supports_torch_level: bool,
    /// Minimum hardware zoom factor supported by this camera.
    pub min_zoom: f64,
    /// Maximum hardware zoom factor supported by this camera.
    pub max_zoom: f64,
    /// Zoom factors at which a logical multi-camera switches between physical lenses.
    pub optical_zoom_switch_factors: Vec<f64>,
    /// Whether this camera supports setting a normalized point-of-interest for focus.
    pub supports_focus_point: bool,
    /// Whether this camera supports setting a normalized point-of-interest for exposure.
    pub supports_exposure_point: bool,
    /// Supported exposure bias range in EV stops when exposure bias is supported.
    #[prop(nullable)]
    pub exposure_bias_range: Option<ExposureBiasRange>,
    /// Whether this camera supports hardware video stabilization.
    pub supports_stabilization: bool,
    /// Real hardware capture formats supported by this camera.
    pub formats: Vec<CameraFormat>,
}

impl CameraDevice {
    /// Creates a [`CameraDevice`] with conservative default capabilities and an empty format list.
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        facing: CameraFacing,
        lens: Lens,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            facing,
            lens,
            is_default: false,
            has_torch: false,
            supports_torch_level: false,
            min_zoom: 1.0,
            max_zoom: 1.0,
            optical_zoom_switch_factors: Vec::new(),
            supports_focus_point: false,
            supports_exposure_point: false,
            exposure_bias_range: None,
            supports_stabilization: false,
            formats: Vec::new(),
        }
    }

    /// Marks whether this device is reported as a default camera.
    pub fn with_default(mut self, is_default: bool) -> Self {
        self.is_default = is_default;
        self
    }

    /// Sets whether this device has a controllable torch.
    pub fn with_torch(mut self, has_torch: bool) -> Self {
        self.has_torch = has_torch;
        self
    }

    /// Sets whether this device supports variable torch intensity levels.
    pub fn with_torch_level(mut self, supports_torch_level: bool) -> Self {
        self.supports_torch_level = supports_torch_level;
        self
    }

    /// Sets the minimum and maximum supported zoom factors.
    pub fn with_zoom_range(mut self, min_zoom: f64, max_zoom: f64) -> Self {
        self.min_zoom = min_zoom;
        self.max_zoom = max_zoom;
        self
    }

    /// Sets the optical zoom switch factors for multi-camera composites.
    pub fn with_optical_zoom_switch_factors(mut self, factors: Vec<f64>) -> Self {
        self.optical_zoom_switch_factors = factors;
        self
    }

    /// Sets whether this device supports point-of-interest focus.
    pub fn with_focus_point(mut self, supports_focus_point: bool) -> Self {
        self.supports_focus_point = supports_focus_point;
        self
    }

    /// Sets whether this device supports point-of-interest exposure.
    pub fn with_exposure_point(mut self, supports_exposure_point: bool) -> Self {
        self.supports_exposure_point = supports_exposure_point;
        self
    }

    /// Sets the supported exposure bias (EV) range.
    pub fn with_exposure_bias_range(mut self, range: Option<ExposureBiasRange>) -> Self {
        self.exposure_bias_range = range;
        self
    }

    /// Sets whether this device supports hardware video stabilization.
    pub fn with_stabilization(mut self, supports_stabilization: bool) -> Self {
        self.supports_stabilization = supports_stabilization;
        self
    }

    /// Sets the supported hardware capture formats for this device.
    pub fn with_formats(mut self, formats: Vec<CameraFormat>) -> Self {
        self.formats = formats;
        self
    }
}

/// Lifecycle state of a `CameraSession`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum CameraSessionState {
    /// Session is configured but not capturing.
    #[default]
    Idle,
    /// Session is asynchronously opening capture hardware.
    Starting,
    /// Session is actively capturing from its bound [`CameraDevice`].
    Running,
    /// Capture hardware stays warm while preview holds its picture and frame lending stops.
    Paused,
    /// Capture hardware is temporarily suspended by backgrounding or the operating system.
    Interrupted,
    /// Session has been permanently closed and released its hardware resources.
    Closed,
}

/// Operating mode of a [`CameraDevice`]'s torch (flashlight).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum TorchMode {
    /// Torch is turned off.
    #[default]
    Off,
    /// Torch is turned on continuously.
    On,
}

/// Focus mode applied to the active [`CameraDevice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum FocusMode {
    /// Camera continuously adjusts focus automatically.
    #[default]
    ContinuousAuto,
    /// Focus is locked at its current lens position.
    Locked,
}

/// Exposure mode applied to the active [`CameraDevice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum ExposureMode {
    /// Camera continuously adjusts exposure automatically.
    #[default]
    ContinuousAuto,
    /// Exposure is locked at its current settings.
    Locked,
}

/// Hardware video stabilization preference or effective mode for a `CameraSession`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum StabilizationMode {
    /// Video stabilization is disabled.
    #[default]
    Off,
    /// Platform chooses an appropriate supported stabilization mode automatically.
    Auto,
    /// Standard low-latency video stabilization.
    Standard,
    /// Stronger cinematic stabilization when supported by the active device.
    Cinematic,
}

/// Normalized sensor point-of-interest coordinate with `x` and `y` in `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct NormalizedPoint {
    /// Horizontal normalized coordinate in `[0.0, 1.0]`.
    pub x: f64,
    /// Vertical normalized coordinate in `[0.0, 1.0]`.
    pub y: f64,
}

impl NormalizedPoint {
    /// Creates a [`NormalizedPoint`] from normalized `x` and `y` coordinates.
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Cause of a `CameraSession` entering or leaving [`CameraSessionState::Interrupted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum InterruptionReason {
    /// The application moved to the background with `pauseInBackground` enabled.
    Background,
    /// The operating system temporarily interrupted the capture session.
    System,
    /// Another application or system client took exclusive ownership of the camera hardware.
    InUseByAnotherClient,
    /// The interruption cause was not specified by the platform.
    #[default]
    Unknown,
}

/// Notification payload emitted when a `CameraSession` changes [`CameraSessionState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, JsObject)]
#[non_exhaustive]
pub struct CameraStateEvent {
    /// Lifecycle state after the transition.
    pub state: CameraSessionState,
    /// Lifecycle state immediately before the transition.
    pub previous: CameraSessionState,
}

impl CameraStateEvent {
    /// Creates a [`CameraStateEvent`] describing a transition from `previous` to `state`.
    pub const fn new(previous: CameraSessionState, state: CameraSessionState) -> Self {
        Self { state, previous }
    }
}

/// Notification payload emitted when a `CameraSession` encounters an error.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
#[non_exhaustive]
pub struct CameraErrorEvent {
    /// Stable error code constant such as `EACCES`, `EBUSY`, or `ENOENT`.
    pub code: String,
    /// Categorized failure reason.
    pub kind: CameraErrorKind,
    /// Human-readable description of the failure.
    pub message: String,
}

impl CameraErrorEvent {
    /// Builds a [`CameraErrorEvent`] from a [`CameraError`].
    pub fn from_error(error: &CameraError) -> Self {
        Self {
            code: error.code().to_owned(),
            kind: error.kind(),
            message: error.message().to_owned(),
        }
    }
}

/// Notification payload emitted when a `CameraSession` interruption starts or ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, JsObject)]
#[non_exhaustive]
pub struct CameraInterruptedEvent {
    /// `true` when capture has been interrupted; `false` when the interruption has ended.
    pub interrupted: bool,
    /// Cause of the interruption.
    pub reason: InterruptionReason,
}

impl CameraInterruptedEvent {
    /// Creates a [`CameraInterruptedEvent`] with the given state and reason.
    pub const fn new(interrupted: bool, reason: InterruptionReason) -> Self {
        Self {
            interrupted,
            reason,
        }
    }
}

/// Notification payload emitted when a `CameraSession`'s runtime hardware controls change.
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct CameraControlsEvent {
    /// Applied hardware zoom factor.
    pub zoom: f64,
    /// Active [`TorchMode`].
    pub torch: TorchMode,
    /// Applied normalized torch intensity level in `[0.0, 1.0]`.
    pub torch_level: f64,
    /// Applied exposure compensation in EV stops.
    pub exposure_bias: f64,
    /// Active [`FocusMode`].
    pub focus_mode: FocusMode,
    /// Active [`ExposureMode`].
    pub exposure_mode: ExposureMode,
    /// Active normalized focus point-of-interest, if one has been set.
    #[prop(nullable)]
    pub focus_point: Option<NormalizedPoint>,
    /// Active normalized exposure point-of-interest, if one has been set.
    #[prop(nullable)]
    pub exposure_point: Option<NormalizedPoint>,
    /// Effective [`StabilizationMode`] currently applied to capture.
    pub stabilization: StabilizationMode,
}

impl Default for CameraControlsEvent {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            torch: TorchMode::Off,
            torch_level: 0.0,
            exposure_bias: 0.0,
            focus_mode: FocusMode::ContinuousAuto,
            exposure_mode: ExposureMode::ContinuousAuto,
            focus_point: None,
            exposure_point: None,
            stabilization: StabilizationMode::Off,
        }
    }
}

impl CameraControlsEvent {
    pub(crate) fn clamp_ordered(value: f64, a: f64, b: f64) -> f64 {
        let low = a.min(b);
        let high = a.max(b);
        if low.is_finite() && high.is_finite() {
            value.clamp(low, high)
        } else {
            value
        }
    }

    pub(crate) fn set_torch_state(&mut self, mode: TorchMode) {
        self.torch = mode;
        self.torch_level = match mode {
            TorchMode::Off => 0.0,
            TorchMode::On => 1.0,
        };
    }

    pub(crate) fn set_torch_level_state(&mut self, level: f64) {
        let clamped = level.clamp(0.0, 1.0);
        self.torch_level = clamped;
        self.torch = if clamped > 0.0 {
            TorchMode::On
        } else {
            TorchMode::Off
        };
    }

    pub(crate) fn set_focus_mode_state(&mut self, mode: FocusMode) {
        self.focus_mode = mode;
        if mode == FocusMode::ContinuousAuto {
            self.focus_point = None;
        }
    }

    pub(crate) fn set_exposure_mode_state(&mut self, mode: ExposureMode) {
        self.exposure_mode = mode;
        if mode == ExposureMode::ContinuousAuto {
            self.exposure_point = None;
        }
    }

    pub(crate) fn clamp_for_device(&mut self, device: &CameraDevice) {
        self.zoom = Self::clamp_ordered(self.zoom, device.min_zoom, device.max_zoom);
        if !device.has_torch {
            self.set_torch_state(TorchMode::Off);
        } else if !device.supports_torch_level {
            self.set_torch_state(self.torch);
        }
        if !device.supports_focus_point {
            self.focus_point = None;
        }
        if !device.supports_exposure_point {
            self.exposure_point = None;
        }
        self.exposure_bias = match device.exposure_bias_range {
            Some(range) if range.min.is_finite() && range.max.is_finite() => {
                Self::clamp_ordered(self.exposure_bias, range.min, range.max)
            }
            _ => 0.0,
        };
        if !device.supports_stabilization {
            self.stabilization = StabilizationMode::Off;
        }
    }
}

/// Unified event emitted to Rust subscribers registered on a `CameraSession`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum CameraSessionEvent {
    /// Lifecycle state transitioned.
    State(CameraStateEvent),
    /// Operation or active capture failed.
    Error(CameraErrorEvent),
    /// Interruption began or ended.
    Interrupted(CameraInterruptedEvent),
    /// Runtime hardware controls or effective stabilization changed.
    Controls(CameraControlsEvent),
}
