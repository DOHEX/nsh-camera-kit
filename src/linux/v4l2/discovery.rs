use std::fs;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

use super::mapping::{
    RawV4l2Mode, classify_v4l2_device, discover_v4l2_formats, has_video_capture_streaming,
    is_supported_fourcc, parse_video_node_index, select_default_device_index,
    stable_v4l2_device_id,
};
use super::sys::{
    V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_CID_AUTO_EXPOSURE_BIAS, V4L2_CID_EXPOSURE_AUTO,
    V4L2_CID_FLASH_LED_MODE, V4L2_CID_FOCUS_AUTO, V4L2_CID_ZOOM_ABSOLUTE, V4L2_CTRL_FLAG_DISABLED,
    V4L2_CTRL_FLAG_READ_ONLY, V4L2_CTRL_TYPE_INTEGER, V4L2_CTRL_TYPE_INTEGER_MENU,
    V4L2_FRMIVAL_TYPE_CONTINUOUS, V4L2_FRMIVAL_TYPE_DISCRETE, V4L2_FRMIVAL_TYPE_STEPWISE,
    V4L2_FRMSIZE_TYPE_CONTINUOUS, V4L2_FRMSIZE_TYPE_DISCRETE, V4L2_FRMSIZE_TYPE_STEPWISE,
    V4l2Capability, V4l2FmtDesc, V4l2FrmIvalEnum, V4l2FrmSizeEnum, V4l2QueryCtrl, V4l2QueryMenu,
    V4l2StreamParm, VIDIOC_ENUM_FMT, VIDIOC_ENUM_FRAMEINTERVALS, VIDIOC_ENUM_FRAMESIZES,
    VIDIOC_G_PARM, VIDIOC_QUERYCAP, VIDIOC_QUERYCTRL, VIDIOC_QUERYMENU, c_bytes_to_string,
    ioctl_mut, open_video_device, zeroed_struct,
};
use crate::types::{CameraDevice, CameraFacing, ExposureBiasRange};

const STEPWISE_FALLBACK_SIZES: &[(u32, u32)] = &[
    (1920, 1080),
    (1280, 720),
    (960, 540),
    (640, 480),
    (640, 360),
    (320, 240),
];

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ZoomControlSpec {
    min_raw: i32,
    max_raw: i32,
    max_zoom: f64,
}

impl ZoomControlSpec {
    pub(crate) fn zoom_to_raw(&self, zoom: f64) -> i32 {
        if self.max_zoom <= 1.0 || self.max_raw <= self.min_raw {
            return self.min_raw;
        }
        let ratio =
            ((zoom.clamp(1.0, self.max_zoom) - 1.0) / (self.max_zoom - 1.0)).clamp(0.0, 1.0);
        let span = f64::from(self.max_raw - self.min_raw);
        (f64::from(self.min_raw) + ratio * span).round() as i32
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
enum ExposureBiasKind {
    Menu(Vec<(i32, f64)>),
    Integer,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExposureBiasSpec {
    kind: ExposureBiasKind,
    range: ExposureBiasRange,
}

impl ExposureBiasSpec {
    pub(crate) fn ev_to_raw(&self, ev: f64) -> (i32, f64) {
        let clamped = ev.clamp(self.range.min, self.range.max);
        match &self.kind {
            ExposureBiasKind::Menu(entries) => entries
                .iter()
                .copied()
                .min_by(|(_, a), (_, b)| (a - clamped).abs().total_cmp(&(b - clamped).abs()))
                .unwrap_or((0, 0.0)),
            ExposureBiasKind::Integer => ((clamped * 1000.0).round() as i32, clamped),
        }
    }

    pub(crate) fn raw_to_ev(&self, raw: i32) -> Option<f64> {
        match &self.kind {
            ExposureBiasKind::Menu(entries) => entries
                .iter()
                .find(|(idx, _)| *idx == raw)
                .map(|(_, ev)| *ev),
            ExposureBiasKind::Integer => Some(f64::from(raw) / 1000.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct V4l2ControlCaps {
    pub(crate) zoom: Option<ZoomControlSpec>,
    pub(crate) exposure_bias: Option<ExposureBiasSpec>,
    pub(crate) has_torch: bool,
    pub(crate) has_focus_auto: bool,
    pub(crate) has_exposure_auto: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DiscoveredV4l2Device {
    pub(crate) path: PathBuf,
    pub(crate) device: CameraDevice,
    pub(crate) raw_modes: Vec<RawV4l2Mode>,
    pub(crate) controls: V4l2ControlCaps,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DiscoverySnapshot {
    pub(crate) devices: Vec<DiscoveredV4l2Device>,
    pub(crate) all_permission_denied: bool,
}

pub(crate) fn discover_v4l2_devices() -> DiscoverySnapshot {
    let nodes = list_video_nodes(Path::new("/dev"));
    let any_video_node = !nodes.is_empty();
    let mut opened_any = false;
    let mut denied_any = false;
    let mut discovered = Vec::new();

    for (node_name, path) in nodes {
        match open_video_device(&path) {
            Ok(fd) => {
                opened_any = true;
                if let Some(entry) = probe_device(fd.as_raw_fd(), &node_name, path) {
                    discovered.push(entry);
                }
            }
            Err(error) => {
                if matches!(error.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM)) {
                    denied_any = true;
                }
            }
        }
    }

    let facings: Vec<CameraFacing> = discovered.iter().map(|entry| entry.device.facing).collect();
    if let Some(default_idx) = select_default_device_index(&facings)
        && let Some(entry) = discovered.get_mut(default_idx)
    {
        entry.device.is_default = true;
    }

    DiscoverySnapshot {
        devices: discovered,
        all_permission_denied: any_video_node && denied_any && !opened_any,
    }
}

fn list_video_nodes(dev_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dev_dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u32, String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let num = parse_video_node_index(&name)?;
            Some((num, name, entry.path()))
        })
        .collect();
    found.sort_by_key(|(num, _, _)| *num);
    found
        .into_iter()
        .map(|(_, name, path)| (name, path))
        .collect()
}

fn probe_device(fd: RawFd, node_name: &str, path: PathBuf) -> Option<DiscoveredV4l2Device> {
    let mut cap: V4l2Capability = zeroed_struct();
    ioctl_mut(fd, VIDIOC_QUERYCAP, &mut cap).ok()?;
    if !has_video_capture_streaming(cap.capabilities, cap.device_caps) {
        return None;
    }

    let raw_modes = enumerate_modes(fd);
    let formats = discover_v4l2_formats(&raw_modes);
    if formats.is_empty() {
        return None;
    }

    let card = c_bytes_to_string(&cap.card);
    let bus_info = c_bytes_to_string(&cap.bus_info);
    let label = if card.is_empty() {
        path.display().to_string()
    } else {
        card.clone()
    };

    let sysfs_dir = Path::new("/sys/class/video4linux").join(node_name);
    let index = fs::read_to_string(sysfs_dir.join("index"))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    let sysfs_device = fs::canonicalize(sysfs_dir.join("device"))
        .ok()
        .map(|resolved| resolved.display().to_string());
    let removable = fs::read_to_string(sysfs_dir.join("device/../removable")).ok();

    let id = stable_v4l2_device_id(
        sysfs_device.as_deref(),
        &bus_info,
        index,
        &path.display().to_string(),
    );
    let (facing, lens) = classify_v4l2_device(&bus_info, &card, removable.as_deref());
    let controls = probe_controls(fd);

    let max_zoom = controls.zoom.as_ref().map_or(1.0, |zoom| zoom.max_zoom);
    let exposure_bias_range = controls.exposure_bias.as_ref().map(|bias| bias.range);

    let device = CameraDevice::new(id, label, facing, lens)
        .with_torch(controls.has_torch)
        .with_zoom_range(1.0, max_zoom)
        .with_exposure_bias_range(exposure_bias_range)
        .with_formats(formats);

    Some(DiscoveredV4l2Device {
        path,
        device,
        raw_modes,
        controls,
    })
}

fn enumerate_modes(fd: RawFd) -> Vec<RawV4l2Mode> {
    let mut modes = Vec::new();
    let mut fmt_index = 0u32;
    loop {
        let mut desc: V4l2FmtDesc = zeroed_struct();
        desc.index = fmt_index;
        desc.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if ioctl_mut(fd, VIDIOC_ENUM_FMT, &mut desc).is_err() {
            break;
        }
        fmt_index += 1;
        let fourcc = desc.pixelformat;
        if !is_supported_fourcc(fourcc) {
            continue;
        }
        enumerate_sizes_for_fourcc(fd, fourcc, &mut modes);
    }
    modes
}

fn enumerate_sizes_for_fourcc(fd: RawFd, fourcc: u32, modes: &mut Vec<RawV4l2Mode>) {
    let mut size_index = 0u32;
    loop {
        let mut frmsize: V4l2FrmSizeEnum = zeroed_struct();
        frmsize.index = size_index;
        frmsize.pixel_format = fourcc;
        if ioctl_mut(fd, VIDIOC_ENUM_FRAMESIZES, &mut frmsize).is_err() {
            break;
        }
        size_index += 1;
        match frmsize.type_ {
            V4L2_FRMSIZE_TYPE_DISCRETE => {
                // SAFETY: `frmsize.type_` is `V4L2_FRMSIZE_TYPE_DISCRETE`.
                let discrete = unsafe { frmsize.size.discrete };
                if discrete.width > 0 && discrete.height > 0 {
                    let (min_fps, max_fps) =
                        enumerate_fps_range(fd, fourcc, discrete.width, discrete.height);
                    modes.push(RawV4l2Mode {
                        fourcc,
                        width: discrete.width,
                        height: discrete.height,
                        min_fps,
                        max_fps,
                    });
                }
            }
            V4L2_FRMSIZE_TYPE_STEPWISE | V4L2_FRMSIZE_TYPE_CONTINUOUS => {
                // SAFETY: `frmsize.type_` is stepwise or continuous.
                let stepwise = unsafe { frmsize.size.stepwise };
                for &(w, h) in STEPWISE_FALLBACK_SIZES {
                    if w >= stepwise.min_width
                        && w <= stepwise.max_width
                        && h >= stepwise.min_height
                        && h <= stepwise.max_height
                    {
                        let (min_fps, max_fps) = enumerate_fps_range(fd, fourcc, w, h);
                        modes.push(RawV4l2Mode {
                            fourcc,
                            width: w,
                            height: h,
                            min_fps,
                            max_fps,
                        });
                    }
                }
                break;
            }
            _ => break,
        }
    }
}

fn enumerate_fps_range(fd: RawFd, fourcc: u32, width: u32, height: u32) -> (f64, f64) {
    let mut min_fps = f64::INFINITY;
    let mut max_fps = 0.0f64;
    let mut index = 0u32;
    loop {
        let mut ival: V4l2FrmIvalEnum = zeroed_struct();
        ival.index = index;
        ival.pixel_format = fourcc;
        ival.width = width;
        ival.height = height;
        if ioctl_mut(fd, VIDIOC_ENUM_FRAMEINTERVALS, &mut ival).is_err() {
            break;
        }
        index += 1;
        match ival.type_ {
            V4L2_FRMIVAL_TYPE_DISCRETE => {
                // SAFETY: `ival.type_` is `V4L2_FRMIVAL_TYPE_DISCRETE`.
                let fract = unsafe { ival.interval.discrete };
                if let Some(fps) = fract_to_fps(fract.numerator, fract.denominator) {
                    min_fps = min_fps.min(fps);
                    max_fps = max_fps.max(fps);
                }
            }
            V4L2_FRMIVAL_TYPE_STEPWISE | V4L2_FRMIVAL_TYPE_CONTINUOUS => {
                // SAFETY: `ival.type_` is stepwise or continuous.
                let step = unsafe { ival.interval.stepwise };
                if let Some(high) = fract_to_fps(step.min.numerator, step.min.denominator) {
                    min_fps = min_fps.min(high);
                    max_fps = max_fps.max(high);
                }
                if let Some(low) = fract_to_fps(step.max.numerator, step.max.denominator) {
                    min_fps = min_fps.min(low);
                    max_fps = max_fps.max(low);
                }
                break;
            }
            _ => break,
        }
    }
    if min_fps.is_finite() && max_fps > 0.0 && max_fps >= min_fps {
        return (min_fps, max_fps);
    }
    let mut parm: V4l2StreamParm = zeroed_struct();
    parm.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    if ioctl_mut(fd, VIDIOC_G_PARM, &mut parm).is_ok() {
        // SAFETY: `parm.type_` is `V4L2_BUF_TYPE_VIDEO_CAPTURE`.
        let tpf = unsafe { parm.parm.capture.timeperframe };
        if let Some(fps) = fract_to_fps(tpf.numerator, tpf.denominator) {
            return (fps, fps);
        }
    }
    (1.0, 30.0)
}

fn fract_to_fps(numerator: u32, denominator: u32) -> Option<f64> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let fps = f64::from(denominator) / f64::from(numerator);
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

fn query_writable_ctrl(fd: RawFd, id: u32) -> Option<V4l2QueryCtrl> {
    let mut ctrl: V4l2QueryCtrl = zeroed_struct();
    ctrl.id = id;
    ioctl_mut(fd, VIDIOC_QUERYCTRL, &mut ctrl).ok()?;
    let blocked = V4L2_CTRL_FLAG_DISABLED | V4L2_CTRL_FLAG_READ_ONLY;
    if (ctrl.flags & blocked) != 0 {
        return None;
    }
    Some(ctrl)
}

fn probe_controls(fd: RawFd) -> V4l2ControlCaps {
    let zoom = query_writable_ctrl(fd, V4L2_CID_ZOOM_ABSOLUTE).and_then(|ctrl| {
        if ctrl.maximum <= ctrl.minimum {
            return None;
        }
        let max_zoom = if ctrl.minimum >= 100 && ctrl.maximum > ctrl.minimum {
            (f64::from(ctrl.maximum) / f64::from(ctrl.minimum)).clamp(1.0, 16.0)
        } else {
            let span = f64::from(ctrl.maximum - ctrl.minimum);
            (1.0 + (span / 100.0).clamp(0.5, 9.0)).clamp(1.0, 10.0)
        };
        Some(ZoomControlSpec {
            min_raw: ctrl.minimum,
            max_raw: ctrl.maximum,
            max_zoom,
        })
    });

    let exposure_bias = probe_exposure_bias(fd);
    let has_torch = query_writable_ctrl(fd, V4L2_CID_FLASH_LED_MODE).is_some();
    let has_focus_auto = query_writable_ctrl(fd, V4L2_CID_FOCUS_AUTO).is_some();
    let has_exposure_auto = query_writable_ctrl(fd, V4L2_CID_EXPOSURE_AUTO).is_some();

    V4l2ControlCaps {
        zoom,
        exposure_bias,
        has_torch,
        has_focus_auto,
        has_exposure_auto,
    }
}

fn probe_exposure_bias(fd: RawFd) -> Option<ExposureBiasSpec> {
    let ctrl = query_writable_ctrl(fd, V4L2_CID_AUTO_EXPOSURE_BIAS)?;
    if ctrl.maximum <= ctrl.minimum {
        return None;
    }
    if ctrl.type_ == V4L2_CTRL_TYPE_INTEGER_MENU {
        let mut entries = Vec::new();
        for index in ctrl.minimum..=ctrl.maximum {
            let Ok(idx) = u32::try_from(index) else {
                continue;
            };
            let mut menu: V4l2QueryMenu = zeroed_struct();
            menu.id = V4L2_CID_AUTO_EXPOSURE_BIAS;
            menu.index = idx;
            if ioctl_mut(fd, VIDIOC_QUERYMENU, &mut menu).is_ok() {
                // SAFETY: `ctrl.type_` is `V4L2_CTRL_TYPE_INTEGER_MENU`.
                let millistops = unsafe { menu.value.value };
                entries.push((index, (millistops as f64) / 1000.0));
            }
        }
        if entries.len() < 2 {
            return None;
        }
        let min_ev = entries
            .iter()
            .map(|(_, ev)| *ev)
            .fold(f64::INFINITY, f64::min);
        let max_ev = entries
            .iter()
            .map(|(_, ev)| *ev)
            .fold(f64::NEG_INFINITY, f64::max);
        return (min_ev.is_finite() && max_ev.is_finite() && max_ev > min_ev).then_some(
            ExposureBiasSpec {
                kind: ExposureBiasKind::Menu(entries),
                range: ExposureBiasRange::new(min_ev, max_ev),
            },
        );
    }
    if ctrl.type_ == V4L2_CTRL_TYPE_INTEGER {
        let min_ev = f64::from(ctrl.minimum) / 1000.0;
        let max_ev = f64::from(ctrl.maximum) / 1000.0;
        return (max_ev > min_ev).then_some(ExposureBiasSpec {
            kind: ExposureBiasKind::Integer,
            range: ExposureBiasRange::new(min_ev, max_ev),
        });
    }
    None
}
