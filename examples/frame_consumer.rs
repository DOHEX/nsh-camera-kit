use std::env;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use nsh_camera_kit::{
    Authorization, Camera, CameraDevice, CameraError, CameraFacing, CameraFormat, CameraSession,
    CameraSessionConfig, ColorRange, FakeCamera, Frame, FrameRect, Lens, PixelFormat, Plane,
    Rotation,
};

struct RoiWorkerSlot {
    width: u32,
    height: u32,
    luma: Vec<u8>,
    mean_luma: u8,
    processed_frames: usize,
}

impl RoiWorkerSlot {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            luma: vec![0u8; (width * height) as usize],
            mean_luma: 0,
            processed_frames: 0,
        }
    }
}

fn block_on_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match pin!(future).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected future to resolve immediately"),
    }
}

fn run_with_fake_camera() -> Result<(), CameraError> {
    let fake = FakeCamera::empty();
    fake.set_authorization(Authorization::NotDetermined);
    fake.set_request_authorization_outcome(Authorization::Granted);
    fake.plug_device(
        CameraDevice::new("demo-back", "Demo Back", CameraFacing::Back, Lens::Wide)
            .with_default(true)
            .with_formats(vec![CameraFormat::new(640, 360, 15.0, 30.0)]),
    );
    let _guard = fake.enter();

    if !block_on_ready(Camera::available()) {
        println!("camera unavailable");
        return Ok(());
    }

    let mut auth = block_on_ready(Camera::authorization());
    if auth == Authorization::NotDetermined {
        auth = block_on_ready(Camera::request_authorization());
    }
    if auth != Authorization::Granted {
        println!("camera authorization not granted: {auth:?}");
        return Ok(());
    }

    let session = CameraSession::new(CameraSessionConfig::new().with_facing(CameraFacing::Back));
    let session_events = session.events();

    let roi_slot = Arc::new(Mutex::new(RoiWorkerSlot::new(160, 120)));
    let dropped_frames = Arc::new(AtomicUsize::new(0));
    let native_luma_seen = Arc::new(AtomicUsize::new(0));
    let roi_for_callback = roi_slot.clone();
    let dropped_for_callback = dropped_frames.clone();
    let native_luma_for_callback = native_luma_seen.clone();

    let frame_sub = session.on_frame(move |frame| {
        let Ok(mut slot) = roi_for_callback.try_lock() else {
            dropped_for_callback.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let crop_w = slot.width.min(frame.width());
        let crop_h = slot.height.min(frame.height());
        let rect = FrameRect::new(
            (frame.width() - crop_w) / 2,
            (frame.height() - crop_h) / 2,
            crop_w,
            crop_h,
        );
        let needed = (crop_w * crop_h) as usize;
        if slot.luma.len() < needed {
            return;
        }
        if frame.luma_plane().is_some() {
            native_luma_for_callback.fetch_add(1, Ordering::Relaxed);
        }
        if frame.crop_luma_into(rect, &mut slot.luma[..needed]).is_ok() {
            let sum: u64 = slot.luma[..needed].iter().map(|&v| u64::from(v)).sum();
            slot.mean_luma = (sum / needed as u64) as u8;
            slot.processed_frames += 1;
        }
    });

    block_on_ready(session.start())?;

    let width = 640u32;
    let height = 360u32;
    let y_data = vec![140u8; (width * height) as usize];
    let uv_data = vec![128u8; (width * height / 2) as usize];
    let frame = Frame::new(
        width,
        height,
        PixelFormat::Nv12 {
            y: Plane::new(&y_data, width as usize, 1),
            uv: Plane::new(&uv_data, width as usize, 2),
        },
    )?
    .with_color_range(ColorRange::Limited)
    .with_rotation(Rotation::Upright)
    .with_timestamp(Duration::from_millis(33));

    assert_eq!(fake.push_frame("demo-back", &frame), 1);

    {
        let slot = roi_slot.lock().unwrap();
        assert_eq!(slot.processed_frames, 1);
        assert_eq!(slot.mean_luma, 140);
        println!(
            "processed={} native_luma={} roi={}x{} mean_luma={}",
            slot.processed_frames,
            native_luma_seen.load(Ordering::Relaxed) > 0,
            slot.width,
            slot.height,
            slot.mean_luma,
        );
    }
    assert_eq!(dropped_frames.load(Ordering::Relaxed), 0);

    while let Some(event) = session_events.try_recv() {
        println!("session event: {event:?}");
    }

    frame_sub.unsubscribe();
    session_events.unsubscribe();
    block_on_ready(session.close());
    Ok(())
}

fn main() -> Result<(), CameraError> {
    if env::args().any(|arg| arg == "--help") {
        println!("Runs a headless Rust Frame Consumer walkthrough using FakeCamera.");
        return Ok(());
    }
    run_with_fake_camera()
}
