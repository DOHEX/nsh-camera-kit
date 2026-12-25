use std::fmt;
use std::time::Duration;

use nsh_core::prelude::{JsObject, PropEnum};

use crate::error::{CameraError, CameraErrorKind};

/// How far a [`Frame`] must turn clockwise to stand upright, given how the camera sensor is
/// mounted relative to the display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum Rotation {
    /// Already upright.
    #[default]
    Upright,
    /// A quarter turn clockwise.
    Clockwise90,
    /// A half turn.
    Clockwise180,
    /// Three quarter turns clockwise.
    Clockwise270,
}

/// Value range of the luma and chroma samples of a YUV [`Frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PropEnum)]
#[non_exhaustive]
pub enum ColorRange {
    /// Video range: luma in `16..=235`, chroma in `16..=240`.
    #[default]
    Limited,
    /// Full range: luma and chroma in `0..=255`.
    Full,
}

/// Memory layout of a [`Frame`]'s pixels, without the pixel data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PropEnum)]
#[non_exhaustive]
pub enum PixelFormatKind {
    /// 4:2:0 YUV in three planes; chroma planes are planar or semi-planar per their pixel stride.
    Yuv420,
    /// 4:2:0 YUV with a luma plane and one interleaved `U, V` chroma plane.
    Nv12,
    /// Packed 8-bit `B, G, R, A` pixels.
    Bgra,
    /// Packed 4:2:2 YUV with `Y0, U, Y1, V` per pair of pixels.
    Yuy2,
}

/// A borrowed plane of 8-bit samples: row `y` starts `y * row_stride` bytes into
/// [`Plane::data`], and sample `x` of a row starts `x * pixel_stride` bytes into that row.
#[derive(Clone, Copy)]
pub struct Plane<'a> {
    data: &'a [u8],
    row_stride: usize,
    pixel_stride: usize,
}

impl<'a> Plane<'a> {
    /// Describes `data` as a plane whose rows start `row_stride` bytes apart and whose samples
    /// start `pixel_stride` bytes apart; [`Frame::new`] validates it against the frame size.
    pub const fn new(data: &'a [u8], row_stride: usize, pixel_stride: usize) -> Self {
        Self {
            data,
            row_stride,
            pixel_stride,
        }
    }

    /// Returns the borrowed bytes of this plane, including any row padding.
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Returns the distance in bytes between the starts of consecutive rows.
    pub const fn row_stride(&self) -> usize {
        self.row_stride
    }

    /// Returns the distance in bytes between the starts of consecutive samples in a row.
    pub const fn pixel_stride(&self) -> usize {
        self.pixel_stride
    }

    fn sample(&self, x: usize, y: usize) -> u8 {
        self.data[y * self.row_stride + x * self.pixel_stride]
    }

    fn samples_from(&self, x: usize, y: usize) -> &'a [u8] {
        &self.data[y * self.row_stride + x * self.pixel_stride..]
    }
}

impl fmt::Debug for Plane<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plane")
            .field("len", &self.data.len())
            .field("row_stride", &self.row_stride)
            .field("pixel_stride", &self.pixel_stride)
            .finish()
    }
}

/// Zero-copy view of a [`Frame`]'s pixel planes in their native layout.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum PixelFormat<'a> {
    /// 4:2:0 YUV in three planes; `u` and `v` with pixel stride `2` describe semi-planar
    /// interleaved chroma.
    Yuv420 {
        /// Full-resolution luma plane.
        y: Plane<'a>,
        /// Half-resolution `U` (Cb) chroma plane.
        u: Plane<'a>,
        /// Half-resolution `V` (Cr) chroma plane.
        v: Plane<'a>,
    },
    /// 4:2:0 YUV with a luma plane and one interleaved `U, V` chroma plane.
    Nv12 {
        /// Full-resolution luma plane.
        y: Plane<'a>,
        /// Half-resolution interleaved `U, V` chroma plane; each sample is a 2-byte pair.
        uv: Plane<'a>,
    },
    /// Packed `B, G, R, A` pixels; each sample is 4 bytes.
    Bgra(Plane<'a>),
    /// Packed 4:2:2 `Y0, U, Y1, V` pixels with a pixel stride of exactly `2`.
    Yuy2(Plane<'a>),
}

impl PixelFormat<'_> {
    /// Returns the layout of this view without its pixel data.
    pub const fn kind(&self) -> PixelFormatKind {
        match self {
            Self::Yuv420 { .. } => PixelFormatKind::Yuv420,
            Self::Nv12 { .. } => PixelFormatKind::Nv12,
            Self::Bgra(_) => PixelFormatKind::Bgra,
            Self::Yuy2(_) => PixelFormatKind::Yuy2,
        }
    }
}

/// A rectangle in [`Frame`] pixel coordinates as stored, before [`Frame::rotation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, JsObject)]
#[non_exhaustive]
pub struct FrameRect {
    /// Left edge in pixels.
    pub x: u32,
    /// Top edge in pixels.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl FrameRect {
    /// Creates a rectangle whose top-left pixel is (`x`, `y`).
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

enum LumaSource<'a> {
    Stored(Plane<'a>),
    DerivedFromBgra(Plane<'a>),
}

#[derive(Clone, Copy)]
struct Grid {
    columns: usize,
    rows: usize,
}

struct Crop {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Crop {
    fn area(&self) -> usize {
        self.width * self.height
    }
}

/// A single captured image transiently lent to a Frame Consumer and reclaimed when the
/// consumer callback returns.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    width: u32,
    height: u32,
    pixels: PixelFormat<'a>,
    color_range: ColorRange,
    rotation: Rotation,
    timestamp: Duration,
}

impl<'a> Frame<'a> {
    /// Creates a `width` × `height` frame over borrowed `pixels`, with [`ColorRange::Limited`],
    /// [`Rotation::Upright`], and a zero timestamp.
    ///
    /// Fails with [`crate::EINVAL`] when a dimension is zero, a pixel stride is smaller than its
    /// sample, rows overlap, or a plane ends before its last sample.
    pub fn new(width: u32, height: u32, pixels: PixelFormat<'a>) -> Result<Self, CameraError> {
        if width == 0 || height == 0 {
            return Err(invalid(format!(
                "frame dimensions {width}x{height} must be non-zero"
            )));
        }
        let luma = Grid {
            columns: width as usize,
            rows: height as usize,
        };
        let chroma = Grid {
            columns: luma.columns.div_ceil(2),
            rows: luma.rows.div_ceil(2),
        };
        match pixels {
            PixelFormat::Yuv420 { y, u, v } => {
                validate_plane("Y", &y, luma, 1)?;
                validate_plane("U", &u, chroma, 1)?;
                validate_plane("V", &v, chroma, 1)?;
            }
            PixelFormat::Nv12 { y, uv } => {
                validate_plane("Y", &y, luma, 1)?;
                validate_plane("UV", &uv, chroma, 2)?;
            }
            PixelFormat::Bgra(bgra) => {
                validate_plane("BGRA", &bgra, luma, 4)?;
            }
            PixelFormat::Yuy2(yuy2) => {
                if yuy2.pixel_stride != 2 {
                    return Err(invalid(format!(
                        "YUY2 plane pixel stride {} must be 2",
                        yuy2.pixel_stride
                    )));
                }
                let pairs = Grid {
                    columns: chroma.columns,
                    rows: luma.rows,
                };
                validate_extent("YUY2", &yuy2, pairs, 4, 4)?;
            }
        }
        Ok(Self {
            width,
            height,
            pixels,
            color_range: ColorRange::default(),
            rotation: Rotation::default(),
            timestamp: Duration::ZERO,
        })
    }

    /// Sets the value range of the YUV samples.
    pub const fn with_color_range(mut self, color_range: ColorRange) -> Self {
        self.color_range = color_range;
        self
    }

    /// Sets the clockwise turn that stands the frame upright.
    pub const fn with_rotation(mut self, rotation: Rotation) -> Self {
        self.rotation = rotation;
        self
    }

    /// Sets the capture timestamp measured on the backend's monotonic capture clock.
    pub const fn with_timestamp(mut self, timestamp: Duration) -> Self {
        self.timestamp = timestamp;
        self
    }

    /// Returns the frame width in pixels as stored, before [`Frame::rotation`].
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the frame height in pixels as stored, before [`Frame::rotation`].
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the zero-copy view of the pixel planes in their native layout.
    pub const fn pixels(&self) -> &PixelFormat<'a> {
        &self.pixels
    }

    /// Returns the value range of the YUV samples.
    pub const fn color_range(&self) -> ColorRange {
        self.color_range
    }

    /// Returns the clockwise turn that stands the frame upright.
    pub const fn rotation(&self) -> Rotation {
        self.rotation
    }

    /// Returns the capture timestamp measured on the backend's monotonic capture clock.
    pub const fn timestamp(&self) -> Duration {
        self.timestamp
    }

    /// Borrows the luma samples in place without copying.
    ///
    /// Returns the Y plane for [`PixelFormat::Yuv420`] and [`PixelFormat::Nv12`], the packed
    /// plane with pixel stride `2` for [`PixelFormat::Yuy2`], and `None` for
    /// [`PixelFormat::Bgra`].
    pub const fn luma_plane(&self) -> Option<Plane<'a>> {
        match self.luma_source() {
            LumaSource::Stored(luma) => Some(luma),
            LumaSource::DerivedFromBgra(_) => None,
        }
    }

    const fn luma_source(&self) -> LumaSource<'a> {
        match self.pixels {
            PixelFormat::Yuv420 { y, .. } | PixelFormat::Nv12 { y, .. } => LumaSource::Stored(y),
            PixelFormat::Yuy2(packed) => LumaSource::Stored(packed),
            PixelFormat::Bgra(bgra) => LumaSource::DerivedFromBgra(bgra),
        }
    }

    /// Copies the luma samples inside `rect` into the first `rect.width * rect.height` bytes
    /// of `dst`, row after row with no padding, without allocating.
    ///
    /// YUV frames copy their stored luma samples; [`PixelFormat::Bgra`] frames derive luma with
    /// BT.601 full-range weights. Fails with [`crate::EINVAL`] when `rect` reaches outside the frame or `dst` is too short,
    /// leaving `dst` untouched.
    pub fn crop_luma_into(&self, rect: FrameRect, dst: &mut [u8]) -> Result<(), CameraError> {
        let crop = self.crop(rect)?;
        let dst = destination(dst, crop.area(), 1)?;
        if crop.area() == 0 {
            return Ok(());
        }
        let rows = dst.chunks_exact_mut(crop.width).zip(crop.y..);
        match self.luma_source() {
            LumaSource::Stored(luma) => {
                for (out, y) in rows {
                    copy_samples(out, luma.samples_from(crop.x, y), luma.pixel_stride);
                }
            }
            LumaSource::DerivedFromBgra(bgra) => {
                for (out, y) in rows {
                    derive_bgra_luma(out, bgra.samples_from(crop.x, y), bgra.pixel_stride);
                }
            }
        }
        Ok(())
    }

    /// Converts the whole frame to packed 8-bit `R, G, B, A` pixels in the first
    /// `width * height * 4` bytes of `dst`, row after row with no padding, without allocating.
    ///
    /// YUV frames convert with BT.601 coefficients for [`Frame::color_range`] and opaque alpha;
    /// [`PixelFormat::Bgra`] frames reorder their channels and keep their alpha. Fails with
    /// [`crate::EINVAL`] when `dst` is too short, leaving `dst` untouched.
    pub fn rgba_into(&self, dst: &mut [u8]) -> Result<(), CameraError> {
        let width = self.width as usize;
        let pixels = width
            .checked_mul(self.height as usize)
            .ok_or_else(|| invalid("frame pixel count overflows usize".to_owned()))?;
        let dst = destination(dst, pixels, 4)?;
        let matrix = YuvMatrix::bt601(self.color_range);
        match self.pixels {
            PixelFormat::Bgra(bgra) => {
                for (y, row) in dst.chunks_exact_mut(width * 4).enumerate() {
                    let samples = &bgra.data[y * bgra.row_stride..];
                    for (out, pixel) in row
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(samples.chunks(bgra.pixel_stride))
                    {
                        *out = [pixel[2], pixel[1], pixel[0], pixel[3]];
                    }
                }
            }
            PixelFormat::Yuv420 { y: luma, u, v } => convert_yuv(dst, width, &matrix, |x, y| {
                (
                    luma.sample(x, y),
                    u.sample(x / 2, y / 2),
                    v.sample(x / 2, y / 2),
                )
            }),
            PixelFormat::Nv12 { y: luma, uv } => convert_yuv(dst, width, &matrix, |x, y| {
                let chroma = (y / 2) * uv.row_stride + (x / 2) * uv.pixel_stride;
                (luma.sample(x, y), uv.data[chroma], uv.data[chroma + 1])
            }),
            PixelFormat::Yuy2(packed) => convert_yuv(dst, width, &matrix, |x, y| {
                let row = y * packed.row_stride;
                let pair = row + (x / 2) * 4;
                (
                    packed.data[row + x * 2],
                    packed.data[pair + 1],
                    packed.data[pair + 3],
                )
            }),
        }
        Ok(())
    }

    fn crop(&self, rect: FrameRect) -> Result<Crop, CameraError> {
        let fits = |start: u32, length: u32, limit: u32| {
            start
                .checked_add(length)
                .is_some_and(|end| end <= limit && start < limit)
        };
        if !fits(rect.x, rect.width, self.width) || !fits(rect.y, rect.height, self.height) {
            return Err(invalid(format!(
                "crop {}x{} at ({}, {}) reaches outside the {}x{} frame",
                rect.width, rect.height, rect.x, rect.y, self.width, self.height
            )));
        }
        Ok(Crop {
            x: rect.x as usize,
            y: rect.y as usize,
            width: rect.width as usize,
            height: rect.height as usize,
        })
    }
}

struct YuvMatrix {
    luma_offset: i32,
    luma_scale: i32,
    red_cr: i32,
    green_cb: i32,
    green_cr: i32,
    blue_cb: i32,
}

impl YuvMatrix {
    const fn bt601(color_range: ColorRange) -> Self {
        match color_range {
            ColorRange::Limited => Self {
                luma_offset: 16,
                luma_scale: 76_309,
                red_cr: 104_597,
                green_cb: 25_675,
                green_cr: 53_279,
                blue_cb: 132_201,
            },
            ColorRange::Full => Self {
                luma_offset: 0,
                luma_scale: 65_536,
                red_cr: 91_881,
                green_cb: 22_554,
                green_cr: 46_802,
                blue_cb: 116_130,
            },
        }
    }

    fn rgba(&self, (y, cb, cr): (u8, u8, u8)) -> [u8; 4] {
        let luma = (i32::from(y) - self.luma_offset) * self.luma_scale + 32_768;
        let cb = i32::from(cb) - 128;
        let cr = i32::from(cr) - 128;
        let channel = |fixed: i32| (fixed >> 16).clamp(0, 255) as u8;
        [
            channel(luma + self.red_cr * cr),
            channel(luma - self.green_cb * cb - self.green_cr * cr),
            channel(luma + self.blue_cb * cb),
            255,
        ]
    }
}

fn convert_yuv(
    dst: &mut [u8],
    width: usize,
    matrix: &YuvMatrix,
    sample: impl Fn(usize, usize) -> (u8, u8, u8),
) {
    for (y, row) in dst.chunks_exact_mut(width * 4).enumerate() {
        for (x, out) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *out = matrix.rgba(sample(x, y));
        }
    }
}

fn copy_samples(out: &mut [u8], samples: &[u8], pixel_stride: usize) {
    if pixel_stride == 1 {
        out.copy_from_slice(&samples[..out.len()]);
        return;
    }
    for (out, &sample) in out.iter_mut().zip(samples.iter().step_by(pixel_stride)) {
        *out = sample;
    }
}

fn derive_bgra_luma(out: &mut [u8], samples: &[u8], pixel_stride: usize) {
    for (out, pixel) in out.iter_mut().zip(samples.chunks(pixel_stride)) {
        *out = bgra_luma(pixel[0], pixel[1], pixel[2]);
    }
}

fn bgra_luma(blue: u8, green: u8, red: u8) -> u8 {
    let weighted = 19_595 * u32::from(red) + 38_470 * u32::from(green) + 7_471 * u32::from(blue);
    ((weighted + 32_768) >> 16) as u8
}

fn destination(
    dst: &mut [u8],
    pixels: usize,
    bytes_per_pixel: usize,
) -> Result<&mut [u8], CameraError> {
    let needed = pixels
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| invalid("destination size overflows usize".to_owned()))?;
    let len = dst.len();
    dst.get_mut(..needed)
        .ok_or_else(|| invalid(format!("destination holds {len} bytes but needs {needed}")))
}

fn invalid(message: String) -> CameraError {
    CameraError::new(CameraErrorKind::InvalidArgument, message)
}

fn validate_plane(
    name: &str,
    plane: &Plane<'_>,
    grid: Grid,
    sample_bytes: usize,
) -> Result<(), CameraError> {
    if plane.pixel_stride < sample_bytes {
        return Err(invalid(format!(
            "{name} plane pixel stride {} is smaller than its {sample_bytes}-byte sample",
            plane.pixel_stride
        )));
    }
    validate_extent(name, plane, grid, plane.pixel_stride, sample_bytes)
}

fn validate_extent(
    name: &str,
    plane: &Plane<'_>,
    grid: Grid,
    column_step: usize,
    sample_bytes: usize,
) -> Result<(), CameraError> {
    let overflow = || invalid(format!("{name} plane extent overflows usize"));
    let row_extent = (grid.columns - 1)
        .checked_mul(column_step)
        .and_then(|bytes| bytes.checked_add(sample_bytes))
        .ok_or_else(overflow)?;
    if plane.row_stride < row_extent {
        return Err(invalid(format!(
            "{name} plane row stride {} is smaller than its {row_extent}-byte row",
            plane.row_stride
        )));
    }
    let needed = (grid.rows - 1)
        .checked_mul(plane.row_stride)
        .and_then(|bytes| bytes.checked_add(row_extent))
        .ok_or_else(overflow)?;
    if plane.data.len() < needed {
        return Err(invalid(format!(
            "{name} plane holds {} bytes but needs {needed}",
            plane.data.len()
        )));
    }
    Ok(())
}
