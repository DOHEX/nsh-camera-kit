#[cfg(target_os = "android")]
mod android;

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use nsh_camera_kit::{CameraSession, Frame, FrameSubscription, PixelFormat, Rotation};
use nsh_core::prelude::*;

const LUMA_SAMPLE_STEP: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, JsObject)]
pub struct FrameStats {
    pub count: u64,
    pub width: u32,
    pub height: u32,
    pub layout: String,
    pub luma_row_stride: u32,
    pub chroma_row_stride: u32,
    pub chroma_pixel_stride: u32,
    #[prop(nullable)]
    pub rotation: Option<Rotation>,
    pub luma_varied: bool,
    pub timestamps_increase: bool,
}

#[derive(Debug, Clone, Default, PartialEq, JsObject)]
pub struct PreviewSample {
    pub width: u32,
    pub height: u32,
    pub shown: bool,
    pub luma_min: u32,
    pub luma_max: u32,
    pub checksum: u32,
    pub texture_timestamp: u64,
}

struct Tally {
    stats: FrameStats,
    last_timestamp: Option<Duration>,
}

static TALLY: Mutex<Tally> = Mutex::new(Tally {
    stats: FrameStats {
        count: 0,
        width: 0,
        height: 0,
        layout: String::new(),
        luma_row_stride: 0,
        chroma_row_stride: 0,
        chroma_pixel_stride: 0,
        rotation: None,
        luma_varied: false,
        timestamps_increase: true,
    },
    last_timestamp: None,
});

static WATCHED: Mutex<Option<FrameSubscription>> = Mutex::new(None);

fn tally() -> MutexGuard<'static, Tally> {
    TALLY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn record(frame: &Frame<'_>) {
    let (layout, luma_row_stride, chroma_row_stride, chroma_pixel_stride) = match frame.pixels() {
        PixelFormat::Yuv420 { y, u, .. } if u.pixel_stride() == 2 => {
            ("yuv420:semiPlanar", y.row_stride(), u.row_stride(), 2)
        }
        PixelFormat::Yuv420 { y, u, .. } => ("yuv420:planar", y.row_stride(), u.row_stride(), 1),
        PixelFormat::Nv12 { y, uv } => ("nv12", y.row_stride(), uv.row_stride(), uv.pixel_stride()),
        PixelFormat::Bgra(plane) => ("bgra", plane.row_stride(), 0, 0),
        PixelFormat::Yuy2(plane) => ("yuy2", plane.row_stride(), 0, 0),
        _ => ("other", 0, 0, 0),
    };
    let varied = frame.luma_plane().is_some_and(|luma| {
        let (low, high) = (0..frame.height() as usize)
            .step_by(LUMA_SAMPLE_STEP)
            .flat_map(|row| {
                let start = row * luma.row_stride();
                luma.data()[start..start + frame.width() as usize]
                    .iter()
                    .step_by(LUMA_SAMPLE_STEP)
                    .copied()
            })
            .fold((u8::MAX, u8::MIN), |(low, high), sample| {
                (low.min(sample), high.max(sample))
            });
        high > low
    });
    let mut tally = tally();
    let increasing = tally
        .last_timestamp
        .is_none_or(|previous| frame.timestamp() > previous);
    tally.last_timestamp = Some(frame.timestamp());
    let stats = &mut tally.stats;
    stats.count += 1;
    stats.width = frame.width();
    stats.height = frame.height();
    stats.layout = layout.to_owned();
    stats.luma_row_stride = luma_row_stride as u32;
    stats.chroma_row_stride = chroma_row_stride as u32;
    stats.chroma_pixel_stride = chroma_pixel_stride as u32;
    stats.rotation = Some(frame.rotation());
    stats.luma_varied |= varied;
    stats.timestamps_increase &= increasing;
}

#[module]
pub struct Probe;

#[module]
impl Probe {
    pub fn watch(session: CameraSession) {
        let subscription = session.on_frame(record);
        *WATCHED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(subscription);
    }

    pub fn frames() -> FrameStats {
        tally().stats.clone()
    }

    pub async fn previews() -> Vec<PreviewSample> {
        run_on_main_thread(sample_previews)
            .await
            .unwrap_or_default()
    }

    pub fn open_cameras() -> Vec<String> {
        open_camera_ids()
    }
}

#[cfg(target_os = "android")]
fn sample_previews() -> Vec<PreviewSample> {
    android::sample_previews()
}

#[cfg(not(target_os = "android"))]
fn sample_previews() -> Vec<PreviewSample> {
    Vec::new()
}

#[cfg(target_os = "android")]
fn open_camera_ids() -> Vec<String> {
    android::open_camera_ids()
}

#[cfg(not(target_os = "android"))]
fn open_camera_ids() -> Vec<String> {
    Vec::new()
}

#[native_module("camera-probe")]
fn native(registry: &mut Registry) {
    registry.module::<Probe>();
}
