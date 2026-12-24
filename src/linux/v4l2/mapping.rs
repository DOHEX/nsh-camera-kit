use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

#[cfg(target_os = "linux")]
use crate::error::CameraErrorKind;
use crate::frame::{ColorRange, Frame, PixelFormat, PixelFormatKind, Plane};
use crate::types::{CameraFacing, CameraFormat, Lens};

pub(crate) const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

pub(crate) const V4L2_PIX_FMT_NV12: u32 = fourcc(b'N', b'V', b'1', b'2');
pub(crate) const V4L2_PIX_FMT_YUV420: u32 = fourcc(b'Y', b'U', b'1', b'2');
pub(crate) const V4L2_PIX_FMT_YVU420: u32 = fourcc(b'Y', b'V', b'1', b'2');
pub(crate) const V4L2_PIX_FMT_YUYV: u32 = fourcc(b'Y', b'U', b'Y', b'V');
pub(crate) const V4L2_PIX_FMT_ABGR32: u32 = fourcc(b'A', b'R', b'2', b'4');
pub(crate) const V4L2_PIX_FMT_XBGR32: u32 = fourcc(b'X', b'R', b'2', b'4');
pub(crate) const V4L2_PIX_FMT_BGR32: u32 = fourcc(b'B', b'G', b'R', b'4');
pub(crate) const V4L2_PIX_FMT_MJPEG: u32 = fourcc(b'M', b'J', b'P', b'G');
pub(crate) const V4L2_PIX_FMT_JPEG: u32 = fourcc(b'J', b'P', b'E', b'G');

pub(crate) const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
pub(crate) const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
pub(crate) const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

const STANDARD_MJPEG_DHT: &[u8] = &[
    0xFF, 0xC4, 0x01, 0xA2, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A,
    0x0B, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x10, 0x00,
    0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7D, 0x01,
    0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22,
    0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0, 0x24,
    0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28, 0x29,
    0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A,
    0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A,
    0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A,
    0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8,
    0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6,
    0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2, 0xE3,
    0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9,
    0xFA, 0x11, 0x00, 0x02, 0x01, 0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01,
    0x02, 0x77, 0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07,
    0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33,
    0x52, 0xF0, 0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19,
    0x1A, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46,
    0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66,
    0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85,
    0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3,
    0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA,
    0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8,
    0xD9, 0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6,
    0xF7, 0xF8, 0xF9, 0xFA,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum V4l2PixelLayout {
    Nv12,
    Yuv420,
    Yvu420,
    Yuyv,
    Bgra,
    Mjpeg,
}

impl V4l2PixelLayout {
    pub(crate) const fn from_fourcc(fourcc: u32) -> Option<Self> {
        match fourcc {
            V4L2_PIX_FMT_NV12 => Some(Self::Nv12),
            V4L2_PIX_FMT_YUV420 => Some(Self::Yuv420),
            V4L2_PIX_FMT_YVU420 => Some(Self::Yvu420),
            V4L2_PIX_FMT_YUYV => Some(Self::Yuyv),
            V4L2_PIX_FMT_ABGR32 | V4L2_PIX_FMT_XBGR32 | V4L2_PIX_FMT_BGR32 => Some(Self::Bgra),
            V4L2_PIX_FMT_MJPEG | V4L2_PIX_FMT_JPEG => Some(Self::Mjpeg),
            _ => None,
        }
    }

    const fn rank(self, preferred: Option<PixelFormatKind>) -> u8 {
        match preferred {
            Some(PixelFormatKind::Nv12) => match self {
                Self::Nv12 => 10,
                Self::Yuv420 | Self::Yvu420 => 8,
                Self::Yuyv => 6,
                Self::Bgra => 5,
                Self::Mjpeg => 3,
            },
            Some(PixelFormatKind::Yuv420) => match self {
                Self::Yuv420 | Self::Yvu420 => 10,
                Self::Nv12 => 8,
                Self::Yuyv => 6,
                Self::Bgra => 5,
                Self::Mjpeg => 3,
            },
            Some(PixelFormatKind::Yuy2) => match self {
                Self::Yuyv => 10,
                Self::Nv12 => 8,
                Self::Yuv420 | Self::Yvu420 => 7,
                Self::Bgra => 5,
                Self::Mjpeg => 3,
            },
            Some(PixelFormatKind::Bgra) => match self {
                Self::Bgra => 10,
                Self::Mjpeg => 8,
                Self::Nv12 => 6,
                Self::Yuyv => 5,
                Self::Yuv420 | Self::Yvu420 => 4,
            },
            None => match self {
                Self::Nv12 => 9,
                Self::Yuv420 | Self::Yvu420 => 8,
                Self::Yuyv => 7,
                Self::Bgra => 6,
                Self::Mjpeg => 4,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawV4l2Mode {
    pub(crate) fourcc: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) min_fps: f64,
    pub(crate) max_fps: f64,
}

impl RawV4l2Mode {
    fn valid_layout(&self) -> Option<V4l2PixelLayout> {
        if self.width == 0
            || self.height == 0
            || !self.min_fps.is_finite()
            || !self.max_fps.is_finite()
            || self.min_fps <= 0.0
            || self.max_fps < self.min_fps
        {
            return None;
        }
        V4l2PixelLayout::from_fourcc(self.fourcc)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SelectedV4l2Mode {
    pub(crate) fourcc: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct V4l2FrameLayout {
    pub(crate) layout: V4l2PixelLayout,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bytes_per_line: usize,
    pub(crate) color_range: ColorRange,
}

pub(crate) const fn has_video_capture_streaming(capabilities: u32, device_caps: u32) -> bool {
    let effective = if (capabilities & V4L2_CAP_DEVICE_CAPS) != 0 {
        device_caps
    } else {
        capabilities
    };
    let required = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
    (effective & required) == required
}

pub(crate) const fn is_supported_fourcc(fourcc: u32) -> bool {
    V4l2PixelLayout::from_fourcc(fourcc).is_some()
}

pub(crate) fn parse_video_node_index(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix("video")?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

pub(crate) fn discover_v4l2_formats(modes: &[RawV4l2Mode]) -> Vec<CameraFormat> {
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

pub(crate) fn select_v4l2_mode(
    modes: &[RawV4l2Mode],
    target: CameraFormat,
    fps: f64,
    preferred: Option<PixelFormatKind>,
) -> Option<SelectedV4l2Mode> {
    let target_fps = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        target.max_fps.max(1.0)
    };
    let mut best: Option<(bool, f64, u8, SelectedV4l2Mode)> = None;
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
        let candidate = SelectedV4l2Mode {
            fourcc: mode.fourcc,
            width: mode.width,
            height: mode.height,
            fps: clamped_fps,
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

pub(crate) fn classify_v4l2_device(
    bus_info: &str,
    card: &str,
    removable: Option<&str>,
) -> (CameraFacing, Lens) {
    let removable = removable.map(str::trim);
    let bus_lower = bus_info.to_ascii_lowercase();
    let card_lower = card.to_ascii_lowercase();

    if removable == Some("fixed") {
        let facing = if card_lower.contains("rear") || card_lower.contains("back") {
            CameraFacing::Back
        } else {
            CameraFacing::Front
        };
        return (facing, Lens::Wide);
    }
    if removable == Some("removable")
        || bus_lower.starts_with("usb-")
        || bus_lower.contains("usb")
        || bus_lower.starts_with("ieee1394")
    {
        return (CameraFacing::External, Lens::External);
    }
    if card_lower.contains("front") {
        return (CameraFacing::Front, Lens::Wide);
    }
    if card_lower.contains("rear") || card_lower.contains("back") {
        return (CameraFacing::Back, Lens::Wide);
    }
    (CameraFacing::Unknown, Lens::Unknown)
}

pub(crate) fn stable_v4l2_device_id(
    sysfs_device: Option<&str>,
    bus_info: &str,
    index: Option<u32>,
    dev_path: &str,
) -> String {
    if let Some(sysfs) = sysfs_device.map(str::trim).filter(|s| !s.is_empty()) {
        let suffix = index.unwrap_or(0);
        return format!("v4l2:{sysfs}:index{suffix}");
    }
    let bus = bus_info.trim();
    if !bus.is_empty() {
        let suffix = index.unwrap_or(0);
        return format!("v4l2:{bus}:index{suffix}");
    }
    format!("v4l2:{dev_path}")
}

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

#[cfg(target_os = "linux")]
pub(crate) const fn map_v4l2_errno(errno: i32) -> CameraErrorKind {
    match errno {
        libc::EBUSY => CameraErrorKind::Busy,
        libc::ENOENT | libc::ENODEV | libc::ENXIO => CameraErrorKind::DeviceNotFound,
        libc::EACCES | libc::EPERM => CameraErrorKind::Denied,
        libc::EINVAL => CameraErrorKind::InvalidArgument,
        _ => CameraErrorKind::Io,
    }
}

pub(crate) fn fps_to_frame_interval(fps: f64) -> (u32, u32) {
    if !fps.is_finite() || fps <= 0.0 {
        return (1, 30);
    }
    let rounded = fps.round();
    if (fps - rounded).abs() <= 1e-3 && rounded >= 1.0 && rounded <= f64::from(u32::MAX) {
        return (1, rounded as u32);
    }
    let scaled = (fps * 1000.0).round();
    if scaled >= 1.0 && scaled <= f64::from(u32::MAX) {
        (1000, scaled as u32)
    } else {
        (1, 30)
    }
}

pub(crate) fn borrow_v4l2_frame<'a>(
    spec: V4l2FrameLayout,
    timestamp: Duration,
    data: &'a [u8],
) -> Option<Frame<'a>> {
    if spec.width == 0 || spec.height == 0 {
        return None;
    }
    let w = spec.width as usize;
    let h = spec.height as usize;
    let pixels = match spec.layout {
        V4l2PixelLayout::Nv12 => {
            let y_stride = spec.bytes_per_line.max(w);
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
        V4l2PixelLayout::Yuv420 | V4l2PixelLayout::Yvu420 => {
            let y_stride = spec.bytes_per_line.max(w);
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
            if spec.layout == V4l2PixelLayout::Yvu420 {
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
        V4l2PixelLayout::Yuyv => {
            let min_stride = w.div_ceil(2).checked_mul(4)?;
            let stride = spec.bytes_per_line.max(min_stride);
            let total = stride.checked_mul(h)?;
            if data.len() < total {
                return None;
            }
            PixelFormat::Yuy2(Plane::new(&data[..total], stride, 2))
        }
        V4l2PixelLayout::Bgra => {
            let min_stride = w.checked_mul(4)?;
            let stride = spec.bytes_per_line.max(min_stride);
            let total = stride.checked_mul(h)?;
            if data.len() < total {
                return None;
            }
            PixelFormat::Bgra(Plane::new(&data[..total], stride, 4))
        }
        V4l2PixelLayout::Mjpeg => return None,
    };

    Frame::new(spec.width, spec.height, pixels)
        .ok()
        .map(|frame| {
            frame
                .with_color_range(spec.color_range)
                .with_timestamp(timestamp)
        })
}

pub(crate) fn ensure_jpeg_dht(jpeg: &[u8]) -> Cow<'_, [u8]> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return Cow::Borrowed(jpeg);
    }
    let mut pos = 2;
    let mut sos_offset = None;
    while pos + 1 < jpeg.len() {
        while pos < jpeg.len() && jpeg[pos] != 0xFF {
            pos += 1;
        }
        while pos < jpeg.len() && jpeg[pos] == 0xFF {
            pos += 1;
        }
        if pos >= jpeg.len() {
            break;
        }
        let marker = jpeg[pos];
        let marker_start = pos - 1;
        pos += 1;
        match marker {
            0xC4 => return Cow::Borrowed(jpeg),
            0xDA => {
                sos_offset = Some(marker_start);
                break;
            }
            0xD8 | 0xD9 | 0x01 | 0xD0..=0xD7 => {}
            _ => {
                if pos + 2 > jpeg.len() {
                    break;
                }
                let seg_len = usize::from(u16::from_be_bytes([jpeg[pos], jpeg[pos + 1]]));
                if seg_len < 2 || pos + seg_len > jpeg.len() {
                    break;
                }
                pos += seg_len;
            }
        }
    }
    let Some(insert_at) = sos_offset else {
        return Cow::Borrowed(jpeg);
    };
    let mut patched = Vec::with_capacity(jpeg.len() + STANDARD_MJPEG_DHT.len());
    patched.extend_from_slice(&jpeg[..insert_at]);
    patched.extend_from_slice(STANDARD_MJPEG_DHT);
    patched.extend_from_slice(&jpeg[insert_at..]);
    Cow::Owned(patched)
}

#[cfg(target_os = "linux")]
pub(crate) fn decode_mjpeg_to_bgra(
    jpeg: &[u8],
    scratch: &mut Vec<u8>,
) -> Option<(u32, u32, usize)> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let patched = ensure_jpeg_dht(jpeg);
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(patched.as_ref()), options);
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.dimensions()?;
    let needed = decoder.output_buffer_size()?;
    if scratch.len() < needed {
        scratch.resize(needed, 0);
    }
    decoder.decode_into(&mut scratch[..needed]).ok()?;
    let width_u32 = u32::try_from(width).ok()?;
    let height_u32 = u32::try_from(height).ok()?;
    let stride = width.checked_mul(4)?;
    Some((width_u32, height_u32, stride))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::PixelFormat;

    #[test]
    fn capability_filter_respects_device_caps_and_rejects_metadata_nodes() {
        let video_caps = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING | V4L2_CAP_DEVICE_CAPS;
        let video_device_caps = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
        let meta_device_caps = 0x04a0_0000;

        assert!(has_video_capture_streaming(video_caps, video_device_caps));
        assert!(!has_video_capture_streaming(video_caps, meta_device_caps));
        assert!(has_video_capture_streaming(
            V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
            0
        ));
        assert!(!has_video_capture_streaming(V4L2_CAP_VIDEO_CAPTURE, 0));
        assert_eq!(parse_video_node_index("video0"), Some(0));
        assert_eq!(parse_video_node_index("video12"), Some(12));
        assert_eq!(parse_video_node_index("video"), None);
        assert_eq!(parse_video_node_index("media0"), None);
    }

    #[test]
    fn format_discovery_and_mode_selection_handle_uncompressed_and_mjpeg() {
        let modes = vec![
            RawV4l2Mode {
                fourcc: fourcc(b'G', b'R', b'E', b'Y'),
                width: 640,
                height: 360,
                min_fps: 30.0,
                max_fps: 30.0,
            },
            RawV4l2Mode {
                fourcc: V4L2_PIX_FMT_MJPEG,
                width: 1280,
                height: 720,
                min_fps: 30.0,
                max_fps: 30.0,
            },
            RawV4l2Mode {
                fourcc: V4L2_PIX_FMT_YUYV,
                width: 640,
                height: 480,
                min_fps: 15.0,
                max_fps: 30.0,
            },
            RawV4l2Mode {
                fourcc: V4L2_PIX_FMT_NV12,
                width: 640,
                height: 480,
                min_fps: 15.0,
                max_fps: 30.0,
            },
            RawV4l2Mode {
                fourcc: V4L2_PIX_FMT_MJPEG,
                width: 640,
                height: 480,
                min_fps: 15.0,
                max_fps: 60.0,
            },
        ];

        assert!(!is_supported_fourcc(fourcc(b'G', b'R', b'E', b'Y')));
        assert!(is_supported_fourcc(V4L2_PIX_FMT_NV12));
        assert!(is_supported_fourcc(V4L2_PIX_FMT_MJPEG));
        assert_eq!(fps_to_frame_interval(30.0), (1, 30));
        assert_eq!(fps_to_frame_interval(29.97), (1000, 29_970));

        let formats = discover_v4l2_formats(&modes);
        assert_eq!(
            formats,
            vec![
                CameraFormat::new(1280, 720, 30.0, 30.0),
                CameraFormat::new(640, 480, 15.0, 60.0),
            ]
        );

        let hd = select_v4l2_mode(
            &modes,
            CameraFormat::new(1280, 720, 30.0, 30.0),
            30.0,
            Some(PixelFormatKind::Nv12),
        )
        .unwrap();
        assert_eq!(hd.fourcc, V4L2_PIX_FMT_MJPEG);

        let vga_nv12 = select_v4l2_mode(
            &modes,
            CameraFormat::new(640, 480, 15.0, 60.0),
            30.0,
            Some(PixelFormatKind::Nv12),
        )
        .unwrap();
        assert_eq!(vga_nv12.fourcc, V4L2_PIX_FMT_NV12);

        let vga_yuy2 = select_v4l2_mode(
            &modes,
            CameraFormat::new(640, 480, 15.0, 60.0),
            30.0,
            Some(PixelFormatKind::Yuy2),
        )
        .unwrap();
        assert_eq!(vga_yuy2.fourcc, V4L2_PIX_FMT_YUYV);

        let vga_60 = select_v4l2_mode(
            &modes,
            CameraFormat::new(640, 480, 15.0, 60.0),
            60.0,
            Some(PixelFormatKind::Nv12),
        )
        .unwrap();
        assert_eq!(vga_60.fourcc, V4L2_PIX_FMT_MJPEG);
        assert_eq!(vga_60.fps, 60.0);
    }

    #[test]
    fn device_classification_and_errno_mapping_are_deterministic() {
        assert_eq!(
            classify_v4l2_device("usb-0000:00:14.0-5", "HD Webcam", Some("fixed")),
            (CameraFacing::Front, Lens::Wide)
        );
        assert_eq!(
            classify_v4l2_device("usb-0000:00:14.0-2", "Logitech C920", Some("removable")),
            (CameraFacing::External, Lens::External)
        );
        assert_eq!(
            classify_v4l2_device("usb-0000:00:14.0-2", "USB Camera", None),
            (CameraFacing::External, Lens::External)
        );
        assert_eq!(
            classify_v4l2_device("platform:vivid-000", "vivid", None),
            (CameraFacing::Unknown, Lens::Unknown)
        );

        assert_eq!(
            stable_v4l2_device_id(
                Some("/sys/devices/usb1/1-5:1.0"),
                "usb-0000:00:14.0-5",
                Some(0),
                "/dev/video0",
            ),
            "v4l2:/sys/devices/usb1/1-5:1.0:index0"
        );
        assert_eq!(
            select_default_device_index(&[CameraFacing::External, CameraFacing::Front]),
            Some(1)
        );
        assert_eq!(
            select_default_device_index(&[CameraFacing::External]),
            Some(0)
        );

        #[cfg(target_os = "linux")]
        {
            assert_eq!(map_v4l2_errno(libc::EBUSY), CameraErrorKind::Busy);
            assert_eq!(
                map_v4l2_errno(libc::ENODEV),
                CameraErrorKind::DeviceNotFound
            );
            assert_eq!(
                map_v4l2_errno(libc::ENOENT),
                CameraErrorKind::DeviceNotFound
            );
            assert_eq!(map_v4l2_errno(libc::ENXIO), CameraErrorKind::DeviceNotFound);
            assert_eq!(map_v4l2_errno(libc::EACCES), CameraErrorKind::Denied);
            assert_eq!(map_v4l2_errno(libc::EPERM), CameraErrorKind::Denied);
            assert_eq!(
                map_v4l2_errno(libc::EINVAL),
                CameraErrorKind::InvalidArgument
            );
            assert_eq!(map_v4l2_errno(libc::EIO), CameraErrorKind::Io);
        }
    }

    #[test]
    fn borrow_v4l2_frame_handles_nv12_i420_yv12_yuyv_and_bgra_with_padded_strides() {
        let mut nv12 = vec![0u8; 6 * 2 + 6];
        nv12[0..4].copy_from_slice(&[10, 20, 30, 40]);
        nv12[6..10].copy_from_slice(&[50, 60, 70, 80]);
        nv12[12..16].copy_from_slice(&[128, 129, 130, 131]);
        let frame = borrow_v4l2_frame(
            V4l2FrameLayout {
                layout: V4l2PixelLayout::Nv12,
                width: 4,
                height: 2,
                bytes_per_line: 6,
                color_range: ColorRange::Limited,
            },
            Duration::from_millis(33),
            &nv12,
        )
        .expect("NV12 borrows");
        assert!(matches!(frame.pixels(), PixelFormat::Nv12 { .. }));
        assert_eq!(frame.timestamp(), Duration::from_millis(33));
        let mut luma = [0u8; 8];
        frame
            .crop_luma_into(crate::frame::FrameRect::new(0, 0, 4, 2), &mut luma)
            .unwrap();
        assert_eq!(luma, [10, 20, 30, 40, 50, 60, 70, 80]);

        let mut yv12 = vec![0u8; 4 * 2 + 2 + 2];
        yv12[0..8].fill(100);
        yv12[8..10].copy_from_slice(&[200, 201]);
        yv12[10..12].copy_from_slice(&[50, 51]);
        let frame = borrow_v4l2_frame(
            V4l2FrameLayout {
                layout: V4l2PixelLayout::Yvu420,
                width: 4,
                height: 2,
                bytes_per_line: 4,
                color_range: ColorRange::Full,
            },
            Duration::ZERO,
            &yv12,
        )
        .expect("YV12 borrows");
        match *frame.pixels() {
            PixelFormat::Yuv420 { u, v, .. } => {
                assert_eq!(u.data(), &[50, 51]);
                assert_eq!(v.data(), &[200, 201]);
            }
            _ => panic!("expected Yuv420"),
        }

        let yuyv = vec![
            16, 128, 32, 128, 48, 128, 64, 128, 0, 0, 80, 128, 96, 128, 112, 128, 128, 128, 0, 0,
        ];
        let frame = borrow_v4l2_frame(
            V4l2FrameLayout {
                layout: V4l2PixelLayout::Yuyv,
                width: 4,
                height: 2,
                bytes_per_line: 10,
                color_range: ColorRange::Limited,
            },
            Duration::ZERO,
            &yuyv,
        )
        .expect("YUYV borrows");
        assert!(matches!(frame.pixels(), PixelFormat::Yuy2(_)));

        let bgra = vec![10, 20, 30, 255, 40, 50, 60, 255];
        let frame = borrow_v4l2_frame(
            V4l2FrameLayout {
                layout: V4l2PixelLayout::Bgra,
                width: 2,
                height: 1,
                bytes_per_line: 8,
                color_range: ColorRange::Full,
            },
            Duration::ZERO,
            &bgra,
        )
        .expect("BGRA borrows");
        assert!(matches!(frame.pixels(), PixelFormat::Bgra(_)));
    }

    #[test]
    fn ensure_jpeg_dht_injects_standard_huffman_tables_only_when_missing() {
        let mjpeg_without_dht = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9];
        let patched = ensure_jpeg_dht(&mjpeg_without_dht);
        assert!(patched.windows(2).any(|w| w == [0xFF, 0xC4]));
        let sos_pos = patched.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        let dht_pos = patched.windows(2).position(|w| w == [0xFF, 0xC4]).unwrap();
        assert!(dht_pos < sos_pos);

        let jpeg_with_dht = [
            0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x02, 0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9,
        ];
        let untouched = ensure_jpeg_dht(&jpeg_with_dht);
        assert_eq!(untouched.as_ref(), &jpeg_with_dht);
    }
}
