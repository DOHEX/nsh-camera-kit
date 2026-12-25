use std::env;
use std::future::Future;
use std::hint::black_box;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use nsh_camera_kit::{
    Authorization, CameraDevice, CameraFacing, CameraFormat, CameraSession, CameraSessionConfig,
    ColorRange, FakeCamera, Frame, FrameRect, Lens, PixelFormat, Plane, Rotation,
};

const ROW_ALIGNMENT_PADDING: usize = 64;
const CROP_WIDTH: u32 = 640;
const CROP_HEIGHT: u32 = 360;
const DEFAULT_WARMUP: usize = 20;
const DEFAULT_LEND_ITERATIONS: usize = 50_000;
const DEFAULT_CROP_ITERATIONS: usize = 2_000;
const DEFAULT_RGBA_ITERATIONS: usize = 200;

struct SyntheticNv12 {
    width: u32,
    height: u32,
    y_row_stride: usize,
    uv_row_stride: usize,
    y_data: Vec<u8>,
    uv_data: Vec<u8>,
}

impl SyntheticNv12 {
    fn new(width: u32, height: u32) -> Self {
        let w = width as usize;
        let h = height as usize;
        let y_row_stride = w + ROW_ALIGNMENT_PADDING;
        let uv_rows = h.div_ceil(2);
        let uv_row_stride = w.div_ceil(2) * 2 + ROW_ALIGNMENT_PADDING;

        let mut y_data = vec![0u8; y_row_stride * h];
        for row in 0..h {
            let offset = row * y_row_stride;
            for col in 0..w {
                y_data[offset + col] = (16 + ((row * 7 + col * 3) % 220)) as u8;
            }
        }

        let mut uv_data = vec![128u8; uv_row_stride * uv_rows];
        for row in 0..uv_rows {
            let offset = row * uv_row_stride;
            for pair in 0..w.div_ceil(2) {
                uv_data[offset + pair * 2] = (64 + ((row * 5 + pair) % 128)) as u8;
                uv_data[offset + pair * 2 + 1] = (64 + ((row * 3 + pair * 5) % 128)) as u8;
            }
        }

        Self {
            width,
            height,
            y_row_stride,
            uv_row_stride,
            y_data,
            uv_data,
        }
    }

    fn frame(&self, timestamp: Duration) -> Frame<'_> {
        let y = Plane::new(&self.y_data, self.y_row_stride, 1);
        let uv = Plane::new(&self.uv_data, self.uv_row_stride, 2);
        Frame::new(self.width, self.height, PixelFormat::Nv12 { y, uv })
            .expect("valid synthetic NV12 frame")
            .with_color_range(ColorRange::Limited)
            .with_rotation(Rotation::Upright)
            .with_timestamp(timestamp)
    }

    fn centered_crop(&self) -> FrameRect {
        let x = (self.width - CROP_WIDTH) / 2;
        let y = (self.height - CROP_HEIGHT) / 2;
        FrameRect::new(x, y, CROP_WIDTH, CROP_HEIGHT)
    }

    fn expected_crop_checksum(&self, rect: FrameRect) -> u64 {
        let mut sum = 0u64;
        for row in 0..rect.height as usize {
            let src_y = rect.y as usize + row;
            let start = src_y * self.y_row_stride + rect.x as usize;
            for &sample in &self.y_data[start..start + rect.width as usize] {
                sum = sum.wrapping_add(u64::from(sample));
            }
        }
        sum
    }
}

struct BenchConfig {
    warmup: usize,
    lend_iterations: usize,
    crop_iterations: usize,
    rgba_iterations: usize,
}

impl BenchConfig {
    fn from_args() -> Self {
        let mut override_iterations: Option<usize> = None;
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--iterations"
                && let Some(raw) = args.next()
            {
                override_iterations = raw.parse::<usize>().ok().filter(|&n| n > 0);
            } else if let Some(raw) = arg.strip_prefix("--iterations=") {
                override_iterations = raw.parse::<usize>().ok().filter(|&n| n > 0);
            }
        }
        if let Some(n) = override_iterations {
            Self {
                warmup: n.min(DEFAULT_WARMUP),
                lend_iterations: n,
                crop_iterations: n,
                rgba_iterations: n,
            }
        } else {
            Self {
                warmup: DEFAULT_WARMUP,
                lend_iterations: DEFAULT_LEND_ITERATIONS,
                crop_iterations: DEFAULT_CROP_ITERATIONS,
                rgba_iterations: DEFAULT_RGBA_ITERATIONS,
            }
        }
    }
}

struct BenchResult {
    label: &'static str,
    iterations: usize,
    total: Duration,
    p50: Duration,
    p95: Duration,
    checksum: u64,
}

impl BenchResult {
    fn mean_us(&self) -> f64 {
        self.total.as_secs_f64() * 1_000_000.0 / self.iterations as f64
    }

    fn fps(&self) -> f64 {
        self.iterations as f64 / self.total.as_secs_f64()
    }
}

fn block_on_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match pin!(future).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("benchmark setup future must complete immediately"),
    }
}

fn start_fake_session(width: u32, height: u32) -> (FakeCamera, CameraSession) {
    let fake = FakeCamera::empty();
    fake.set_authorization(Authorization::Granted);
    fake.plug_device(
        CameraDevice::new(
            "bench-camera",
            "Synthetic Benchmark Camera",
            CameraFacing::Back,
            Lens::Wide,
        )
        .with_default(true)
        .with_formats(vec![CameraFormat::new(width, height, 30.0, 60.0)]),
    );
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("bench-camera")
            .with_format(CameraFormat::new(width, height, 30.0, 60.0)),
    );
    {
        let _guard = fake.enter();
        block_on_ready(session.start()).expect("benchmark session starts");
    }
    (fake, session)
}

fn summarize_samples(
    label: &'static str,
    samples: &mut [Duration],
    total: Duration,
    checksum: u64,
) -> BenchResult {
    samples.sort_unstable();
    let len = samples.len();
    let p50 = samples[len / 2];
    let p95 = samples[(len * 95) / 100];
    BenchResult {
        label,
        iterations: len,
        total,
        p50,
        p95,
        checksum,
    }
}

fn bench_minimal_lend(input: &SyntheticNv12, warmup: usize, iterations: usize) -> BenchResult {
    let (fake, session) = start_fake_session(input.width, input.height);
    let delivered = Arc::new(AtomicUsize::new(0));
    let digest = Arc::new(AtomicU64::new(0));
    let delivered_cb = delivered.clone();
    let digest_cb = digest.clone();

    let _sub = session.on_frame(move |frame| {
        let luma = frame.luma_plane().expect("NV12 exposes luma plane");
        let data = luma.data();
        let first = u64::from(data[0]);
        let last = u64::from(data[(frame.height() as usize - 1) * luma.row_stride()]);
        let acc = black_box(
            u64::from(frame.width())
                .wrapping_add(u64::from(frame.height()))
                .wrapping_add(first)
                .wrapping_add(last),
        );
        digest_cb.fetch_add(acc, Ordering::Relaxed);
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });

    for idx in 0..warmup {
        let frame = input.frame(Duration::from_millis(idx as u64));
        assert_eq!(fake.push_frame("bench-camera", &frame), 1);
    }

    delivered.store(0, Ordering::Relaxed);
    digest.store(0, Ordering::Relaxed);
    let mut samples = Vec::with_capacity(iterations);
    let total_start = Instant::now();
    for idx in 0..iterations {
        let frame = input.frame(Duration::from_micros(idx as u64 * 16_667));
        let start = Instant::now();
        let count = fake.push_frame("bench-camera", black_box(&frame));
        samples.push(start.elapsed());
        assert_eq!(count, 1);
    }
    let total = total_start.elapsed();

    assert_eq!(delivered.load(Ordering::Relaxed), iterations);
    let checksum = black_box(digest.load(Ordering::Relaxed));
    assert_ne!(checksum, 0);
    {
        let _guard = fake.enter();
        block_on_ready(session.close());
    }
    summarize_samples("lend_minimal_consumer", &mut samples, total, checksum)
}

fn bench_luma_crop(input: &SyntheticNv12, warmup: usize, iterations: usize) -> BenchResult {
    let (fake, session) = start_fake_session(input.width, input.height);
    let rect = input.centered_crop();
    let expected_sum = input.expected_crop_checksum(rect);
    let expected_bytes = (rect.width * rect.height) as usize;

    let delivered = Arc::new(AtomicUsize::new(0));
    let digest = Arc::new(AtomicU64::new(0));
    let delivered_cb = delivered.clone();
    let digest_cb = digest.clone();
    let dst = std::sync::Mutex::new(vec![0u8; expected_bytes]);

    let _sub = session.on_frame(move |frame| {
        let mut buf = dst.lock().unwrap();
        frame
            .crop_luma_into(rect, &mut buf)
            .expect("fixed luma crop succeeds");
        let probe = u64::from(buf[0])
            .wrapping_add(u64::from(buf[expected_bytes / 2]))
            .wrapping_add(u64::from(buf[expected_bytes - 1]));
        let _ = black_box(buf.as_slice());
        digest_cb.fetch_add(black_box(probe), Ordering::Relaxed);
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });

    let mut verify_buf = vec![0u8; expected_bytes];
    input
        .frame(Duration::ZERO)
        .crop_luma_into(rect, &mut verify_buf)
        .expect("verification crop succeeds");
    let actual_sum: u64 = verify_buf.iter().map(|&b| u64::from(b)).sum();
    assert_eq!(actual_sum, expected_sum);

    for idx in 0..warmup {
        let frame = input.frame(Duration::from_millis(idx as u64));
        assert_eq!(fake.push_frame("bench-camera", &frame), 1);
    }

    delivered.store(0, Ordering::Relaxed);
    digest.store(0, Ordering::Relaxed);
    let mut samples = Vec::with_capacity(iterations);
    let total_start = Instant::now();
    for idx in 0..iterations {
        let frame = input.frame(Duration::from_micros(idx as u64 * 16_667));
        let start = Instant::now();
        let count = fake.push_frame("bench-camera", black_box(&frame));
        samples.push(start.elapsed());
        assert_eq!(count, 1);
    }
    let total = total_start.elapsed();

    assert_eq!(delivered.load(Ordering::Relaxed), iterations);
    let checksum = black_box(digest.load(Ordering::Relaxed));
    assert_ne!(checksum, 0);
    {
        let _guard = fake.enter();
        block_on_ready(session.close());
    }
    summarize_samples("lend_and_luma_crop", &mut samples, total, checksum)
}

fn bench_full_rgba(input: &SyntheticNv12, warmup: usize, iterations: usize) -> BenchResult {
    let (fake, session) = start_fake_session(input.width, input.height);
    let expected_bytes = (input.width as usize) * (input.height as usize) * 4;

    let delivered = Arc::new(AtomicUsize::new(0));
    let digest = Arc::new(AtomicU64::new(0));
    let delivered_cb = delivered.clone();
    let digest_cb = digest.clone();
    let dst = std::sync::Mutex::new(vec![0u8; expected_bytes]);

    let _sub = session.on_frame(move |frame| {
        let mut buf = dst.lock().unwrap();
        frame
            .rgba_into(&mut buf)
            .expect("full-frame RGBA conversion succeeds");
        let probe = u64::from(buf[0])
            .wrapping_add(u64::from(buf[expected_bytes / 2]))
            .wrapping_add(u64::from(buf[expected_bytes - 1]));
        let _ = black_box(buf.as_slice());
        digest_cb.fetch_add(black_box(probe), Ordering::Relaxed);
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });

    let mut verify_buf = vec![0u8; expected_bytes];
    input
        .frame(Duration::ZERO)
        .rgba_into(&mut verify_buf)
        .expect("verification RGBA conversion succeeds");
    assert_eq!(verify_buf[3], 255);
    assert_eq!(verify_buf[expected_bytes - 1], 255);

    for idx in 0..warmup {
        let frame = input.frame(Duration::from_millis(idx as u64));
        assert_eq!(fake.push_frame("bench-camera", &frame), 1);
    }

    delivered.store(0, Ordering::Relaxed);
    digest.store(0, Ordering::Relaxed);
    let mut samples = Vec::with_capacity(iterations);
    let total_start = Instant::now();
    for idx in 0..iterations {
        let frame = input.frame(Duration::from_micros(idx as u64 * 16_667));
        let start = Instant::now();
        let count = fake.push_frame("bench-camera", black_box(&frame));
        samples.push(start.elapsed());
        assert_eq!(count, 1);
    }
    let total = total_start.elapsed();

    assert_eq!(delivered.load(Ordering::Relaxed), iterations);
    let checksum = black_box(digest.load(Ordering::Relaxed));
    assert_ne!(checksum, 0);
    {
        let _guard = fake.enter();
        block_on_ready(session.close());
    }
    summarize_samples("lend_and_full_rgba", &mut samples, total, checksum)
}

fn print_suite(input: &SyntheticNv12, config: &BenchConfig) {
    let crop = input.centered_crop();
    println!(
        "\n--- {}x{} nv12 (y_row_stride={}, y_pixel_stride=1, uv_row_stride={}, uv_pixel_stride=2, crop={}x{}@({},{})) ---",
        input.width,
        input.height,
        input.y_row_stride,
        input.uv_row_stride,
        crop.width,
        crop.height,
        crop.x,
        crop.y,
    );
    let results = [
        bench_minimal_lend(input, config.warmup, config.lend_iterations),
        bench_luma_crop(input, config.warmup, config.crop_iterations),
        bench_full_rgba(input, config.warmup, config.rgba_iterations),
    ];
    for result in results {
        println!(
            "{:<22} iters={:<6} total={:>8.2} ms  mean={:>8.2} us  p50={:>8.2} us  p95={:>8.2} us  throughput={:>10.1} fps  checksum={}",
            result.label,
            result.iterations,
            result.total.as_secs_f64() * 1_000.0,
            result.mean_us(),
            result.p50.as_secs_f64() * 1_000_000.0,
            result.p95.as_secs_f64() * 1_000_000.0,
            result.fps(),
            result.checksum,
        );
    }
}

fn main() {
    let config = BenchConfig::from_args();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!(
        "nsh-camera-kit synthetic frame pipeline benchmark (profile={profile}, warmup={})",
        config.warmup
    );

    let hd_720p = SyntheticNv12::new(1280, 720);
    let fhd_1080p = SyntheticNv12::new(1920, 1080);
    print_suite(&hd_720p, &config);
    print_suite(&fhd_1080p, &config);
}
