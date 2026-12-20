use nsh_core::prelude::{JsObject, PropEnum};

use crate::error::{CameraError, CameraErrorKind};
use crate::frame::{FrameRect, Rotation};
use crate::types::{CameraFacing, NormalizedPoint};

/// How a `CameraView` scales the camera picture inside its layout bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum CameraViewFit {
    /// Scales uniformly to fill the entire view bounds, cropping symmetric overflow.
    #[default]
    Cover,
    /// Scales uniformly to fit wholly inside the view bounds, adding symmetric letterbox margins.
    Contain,
}

/// Horizontal mirroring policy for a `CameraView` preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum CameraViewMirror {
    /// Mirrors front-facing cameras and leaves back, external, and unknown cameras unmirrored.
    #[default]
    Auto,
    /// Always mirrors the preview horizontally.
    On,
    /// Never mirrors the preview horizontally.
    Off,
}

impl CameraViewMirror {
    /// Resolves this mirror policy against an active device `facing`.
    pub const fn resolve(self, facing: Option<CameraFacing>) -> bool {
        match self {
            Self::Auto => matches!(facing, Some(CameraFacing::Front)),
            Self::On => true,
            Self::Off => false,
        }
    }
}

/// A point in `CameraView` logical coordinates with `(0, 0)` at the view's top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct ViewPoint {
    /// Horizontal offset from the view's left edge in logical points.
    pub x: f64,
    /// Vertical offset from the view's top edge in logical points.
    pub y: f64,
}

impl ViewPoint {
    /// Creates a [`ViewPoint`] at `(x, y)` logical points.
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// A rectangle in `CameraView` logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct ViewRect {
    /// Left edge offset from the view's origin in logical points.
    pub x: f64,
    /// Top edge offset from the view's origin in logical points.
    pub y: f64,
    /// Rectangle width in logical points.
    pub width: f64,
    /// Rectangle height in logical points.
    pub height: f64,
}

impl ViewRect {
    /// Creates a [`ViewRect`] with top-left corner `(x, y)` and dimensions `width` × `height`.
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// A point in raw [`crate::Frame`] pixel coordinates before [`Rotation`] is applied.
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct FramePoint {
    /// Horizontal pixel coordinate along the raw frame width.
    pub x: f64,
    /// Vertical pixel coordinate along the raw frame height.
    pub y: f64,
}

impl FramePoint {
    /// Creates a [`FramePoint`] at `(x, y)` raw frame pixels.
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Bidirectional coordinate mapping between `CameraView` logical points, normalized sensor
/// coordinates (`0..1`), and raw Frame pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, JsObject)]
#[non_exhaustive]
pub struct ViewfinderGeometry {
    /// Laid-out width of the `CameraView` in logical points.
    pub view_width: f64,
    /// Laid-out height of the `CameraView` in logical points.
    pub view_height: f64,
    /// Raw captured frame width in pixels before `rotation`.
    pub frame_width: u32,
    /// Raw captured frame height in pixels before `rotation`.
    pub frame_height: u32,
    /// Clockwise rotation applied to stand the raw frame upright on screen.
    pub rotation: Rotation,
    /// Active [`CameraViewFit`] mode used to place the upright frame inside the view.
    pub fit: CameraViewFit,
    /// Whether the upright preview is horizontally mirrored.
    pub mirrored: bool,
    /// Logical bounds of the full camera picture inside the `CameraView` (may extend beyond view bounds in `cover` mode or sit inset in `contain` mode).
    pub content_rect: ViewRect,
}

impl ViewfinderGeometry {
    /// Constructs a validated [`ViewfinderGeometry`] and computes its [`Self::content_rect`].
    ///
    /// Fails with [`crate::EINVAL`] if `view_width` or `view_height` is not positive and finite,
    /// or if `frame_width` or `frame_height` is zero.
    pub fn new(
        view_width: f64,
        view_height: f64,
        frame_width: u32,
        frame_height: u32,
        rotation: Rotation,
        fit: CameraViewFit,
        mirrored: bool,
    ) -> Result<Self, CameraError> {
        if !is_positive_finite(view_width) || !is_positive_finite(view_height) {
            return Err(CameraError::new(
                CameraErrorKind::InvalidArgument,
                format!("view dimensions ({view_width}x{view_height}) must be positive and finite"),
            ));
        }
        if frame_width == 0 || frame_height == 0 {
            return Err(CameraError::new(
                CameraErrorKind::InvalidArgument,
                format!("frame dimensions ({frame_width}x{frame_height}) must be non-zero"),
            ));
        }
        let content_rect = compute_content_rect(
            view_width,
            view_height,
            frame_width,
            frame_height,
            rotation,
            fit,
        );
        Ok(Self {
            view_width,
            view_height,
            frame_width,
            frame_height,
            rotation,
            fit,
            mirrored,
            content_rect,
        })
    }

    /// Returns the upright `(width, height)` pixel dimensions of the frame after [`Self::rotation`].
    pub const fn upright_frame_size(&self) -> (u32, u32) {
        upright_dimensions(self.frame_width, self.frame_height, self.rotation)
    }

    /// Reports whether `point` lies within both the `CameraView` bounds and the displayed camera picture (`content_rect`).
    pub fn contains_view_point(&self, point: ViewPoint) -> bool {
        let Some(rect) = self.valid_content_rect() else {
            return false;
        };
        if !point.x.is_finite() || !point.y.is_finite() {
            return false;
        }
        point.x >= 0.0
            && point.x <= self.view_width
            && point.y >= 0.0
            && point.y <= self.view_height
            && point.x >= rect.x
            && point.x <= rect.x + rect.width
            && point.y >= rect.y
            && point.y <= rect.y + rect.height
    }

    /// Projects a `CameraView` logical `point` into raw sensor normalized coordinates (`0..1`).
    pub fn view_to_normalized(&self, point: ViewPoint) -> Option<NormalizedPoint> {
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        let rect = self.valid_content_rect()?;
        let display_x = (point.x - rect.x) / rect.width;
        let display_y = (point.y - rect.y) / rect.height;
        let upright_x = if self.mirrored {
            1.0 - display_x
        } else {
            display_x
        };
        let upright_y = display_y;
        let (sensor_x, sensor_y) = unrotate_normalized(upright_x, upright_y, self.rotation);
        Some(NormalizedPoint::new(sensor_x, sensor_y))
    }

    /// Projects a `CameraView` logical `point` into normalized sensor coordinates clamped to `[0.0, 1.0]`.
    pub fn view_to_normalized_clamped(&self, point: ViewPoint) -> Option<NormalizedPoint> {
        let raw = self.view_to_normalized(point)?;
        Some(NormalizedPoint::new(
            raw.x.clamp(0.0, 1.0),
            raw.y.clamp(0.0, 1.0),
        ))
    }

    /// Projects a normalized sensor coordinate back into `CameraView` logical points.
    pub fn normalized_to_view(&self, point: NormalizedPoint) -> Option<ViewPoint> {
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        let rect = self.valid_content_rect()?;
        let (upright_x, upright_y) = rotate_normalized(point.x, point.y, self.rotation);
        let display_x = if self.mirrored {
            1.0 - upright_x
        } else {
            upright_x
        };
        let display_y = upright_y;
        Some(ViewPoint::new(
            rect.x + display_x * rect.width,
            rect.y + display_y * rect.height,
        ))
    }

    /// Converts a normalized sensor coordinate into raw [`crate::Frame`] pixel coordinates.
    pub fn normalized_to_frame(&self, point: NormalizedPoint) -> Option<FramePoint> {
        if !point.x.is_finite() || !point.y.is_finite() || !self.has_valid_frame() {
            return None;
        }
        Some(FramePoint::new(
            point.x * f64::from(self.frame_width),
            point.y * f64::from(self.frame_height),
        ))
    }

    /// Converts raw [`crate::Frame`] pixel coordinates into normalized sensor coordinates (`0..1`).
    pub fn frame_to_normalized(&self, point: FramePoint) -> Option<NormalizedPoint> {
        if !point.x.is_finite() || !point.y.is_finite() || !self.has_valid_frame() {
            return None;
        }
        Some(NormalizedPoint::new(
            point.x / f64::from(self.frame_width),
            point.y / f64::from(self.frame_height),
        ))
    }

    /// Projects a `CameraView` logical `point` directly into raw [`crate::Frame`] pixel coordinates.
    pub fn view_to_frame(&self, point: ViewPoint) -> Option<FramePoint> {
        let normalized = self.view_to_normalized(point)?;
        self.normalized_to_frame(normalized)
    }

    /// Projects a raw [`crate::Frame`] pixel coordinate directly into `CameraView` logical points.
    pub fn frame_to_view(&self, point: FramePoint) -> Option<ViewPoint> {
        let normalized = self.frame_to_normalized(point)?;
        self.normalized_to_view(normalized)
    }

    /// Projects a raw [`FrameRect`] into its axis-aligned bounding [`ViewRect`] in `CameraView` logical points.
    pub fn frame_rect_to_view(&self, rect: FrameRect) -> Option<ViewRect> {
        let x0 = f64::from(rect.x);
        let y0 = f64::from(rect.y);
        let x1 = x0 + f64::from(rect.width);
        let y1 = y0 + f64::from(rect.height);
        let corners = [
            self.frame_to_view(FramePoint::new(x0, y0))?,
            self.frame_to_view(FramePoint::new(x1, y0))?,
            self.frame_to_view(FramePoint::new(x0, y1))?,
            self.frame_to_view(FramePoint::new(x1, y1))?,
        ];
        let min_x = corners
            .iter()
            .map(|corner| corner.x)
            .fold(f64::INFINITY, f64::min);
        let max_x = corners
            .iter()
            .map(|corner| corner.x)
            .fold(f64::NEG_INFINITY, f64::max);
        let min_y = corners
            .iter()
            .map(|corner| corner.y)
            .fold(f64::INFINITY, f64::min);
        let max_y = corners
            .iter()
            .map(|corner| corner.y)
            .fold(f64::NEG_INFINITY, f64::max);
        Some(ViewRect::new(min_x, min_y, max_x - min_x, max_y - min_y))
    }

    fn has_valid_frame(&self) -> bool {
        self.frame_width > 0 && self.frame_height > 0
    }

    fn valid_content_rect(&self) -> Option<ViewRect> {
        if !is_positive_finite(self.view_width)
            || !is_positive_finite(self.view_height)
            || !self.has_valid_frame()
        {
            return None;
        }
        let rect = compute_content_rect(
            self.view_width,
            self.view_height,
            self.frame_width,
            self.frame_height,
            self.rotation,
            self.fit,
        );
        (is_positive_finite(rect.width) && is_positive_finite(rect.height)).then_some(rect)
    }
}

fn is_positive_finite(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

const fn upright_dimensions(width: u32, height: u32, rotation: Rotation) -> (u32, u32) {
    match rotation {
        Rotation::Upright | Rotation::Clockwise180 => (width, height),
        Rotation::Clockwise90 | Rotation::Clockwise270 => (height, width),
    }
}

fn compute_content_rect(
    view_width: f64,
    view_height: f64,
    frame_width: u32,
    frame_height: u32,
    rotation: Rotation,
    fit: CameraViewFit,
) -> ViewRect {
    let (upright_w, upright_h) = upright_dimensions(frame_width, frame_height, rotation);
    let upright_w = f64::from(upright_w);
    let upright_h = f64::from(upright_h);
    let scale_x = view_width / upright_w;
    let scale_y = view_height / upright_h;
    let scale = match fit {
        CameraViewFit::Cover => scale_x.max(scale_y),
        CameraViewFit::Contain => scale_x.min(scale_y),
    };
    let width = upright_w * scale;
    let height = upright_h * scale;
    let x = (view_width - width) * 0.5;
    let y = (view_height - height) * 0.5;
    ViewRect::new(x, y, width, height)
}

fn rotate_normalized(sx: f64, sy: f64, rotation: Rotation) -> (f64, f64) {
    match rotation {
        Rotation::Upright => (sx, sy),
        Rotation::Clockwise90 => (1.0 - sy, sx),
        Rotation::Clockwise180 => (1.0 - sx, 1.0 - sy),
        Rotation::Clockwise270 => (sy, 1.0 - sx),
    }
}

fn unrotate_normalized(ux: f64, uy: f64, rotation: Rotation) -> (f64, f64) {
    match rotation {
        Rotation::Upright => (ux, uy),
        Rotation::Clockwise90 => (uy, 1.0 - ux),
        Rotation::Clockwise180 => (1.0 - ux, 1.0 - uy),
        Rotation::Clockwise270 => (1.0 - uy, ux),
    }
}
