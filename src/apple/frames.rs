use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use objc2::rc::Retained;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVCaptureConnection, AVCaptureOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
};
use objc2_core_media::{CMSampleBuffer, CMTimeFlags};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount,
    CVPixelBufferGetWidth, CVPixelBufferIsPlanar, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVReturnSuccess,
};
use objc2_foundation::{NSObject, NSObjectProtocol};

use super::mapping::{classify_pixel_format, cmtime_to_duration, plane_byte_len};
use crate::backend::{FrameSink, PreferredPixelFormat};
use crate::frame::{Frame, PixelFormat, PixelFormatKind, Plane, Rotation};

pub(crate) type PixelFormatChangedCallback = Arc<dyn Fn(Option<PixelFormatKind>) + Send + Sync>;

pub(crate) struct FrameBridge {
    pub(crate) sink: FrameSink,
    pub(crate) paused: Arc<AtomicBool>,
    pub(crate) rotation: Arc<AtomicU8>,
    pub(crate) preferred_pixel_format: Arc<PreferredPixelFormat>,
    pub(crate) applied_preference: Arc<AtomicU8>,
    pub(crate) on_pixel_format_changed: PixelFormatChangedCallback,
}

pub(crate) struct DelegateIvars {
    bridge: Mutex<Option<Arc<FrameBridge>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = DelegateIvars]
    #[name = "NshCameraKitSampleBufferDelegate"]
    pub(crate) struct SampleBufferDelegate;

    unsafe impl NSObjectProtocol for SampleBufferDelegate {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for SampleBufferDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        unsafe fn capture_output_did_output_sample_buffer(
            &self,
            _output: &AVCaptureOutput,
            sample_buffer: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            let bridge = self
                .ivars()
                .bridge
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let Some(bridge) = bridge else {
                return;
            };
            if bridge.paused.load(Ordering::Acquire) {
                return;
            }
            let delivered = catch_unwind(AssertUnwindSafe(|| {
                let preferred = bridge.preferred_pixel_format.get();
                let encoded = encode_pixel_format_preference(preferred);
                if bridge.applied_preference.swap(encoded, Ordering::AcqRel) != encoded {
                    (bridge.on_pixel_format_changed)(preferred);
                }
                let rotation = rotation_from_u8(bridge.rotation.load(Ordering::Acquire));
                lend_sample_buffer(sample_buffer, rotation, &bridge.sink);
            }));
            if delivered.is_err() {
                log::error!("nsh-camera-kit: a Frame Consumer panicked on the Apple sample queue");
            }
        }
    }
);

impl SampleBufferDelegate {
    pub(crate) fn new(bridge: Arc<FrameBridge>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            bridge: Mutex::new(Some(bridge)),
        });
        // SAFETY: `NSObject`'s `init` initializes the newly allocated delegate instance.
        unsafe { msg_send![super(this), init] }
    }

    pub(crate) fn detach(&self) {
        self.ivars()
            .bridge
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

pub(crate) const fn encode_pixel_format_preference(preferred: Option<PixelFormatKind>) -> u8 {
    match preferred {
        None => 0,
        Some(PixelFormatKind::Yuv420) => 1,
        Some(PixelFormatKind::Nv12) => 2,
        Some(PixelFormatKind::Bgra) => 3,
        Some(PixelFormatKind::Yuy2) => 4,
    }
}

pub(crate) const fn rotation_to_u8(rotation: Rotation) -> u8 {
    match rotation {
        Rotation::Upright => 0,
        Rotation::Clockwise90 => 1,
        Rotation::Clockwise180 => 2,
        Rotation::Clockwise270 => 3,
    }
}

pub(crate) const fn rotation_from_u8(raw: u8) -> Rotation {
    match raw {
        1 => Rotation::Clockwise90,
        2 => Rotation::Clockwise180,
        3 => Rotation::Clockwise270,
        _ => Rotation::Upright,
    }
}

struct PixelBufferLock<'a> {
    buffer: &'a CVPixelBuffer,
}

impl<'a> PixelBufferLock<'a> {
    fn acquire(buffer: &'a CVPixelBuffer) -> Option<Self> {
        // SAFETY: locking a live `CVPixelBuffer` for read-only CPU access; paired with unlock in `Drop`.
        let status =
            unsafe { CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) };
        (status == kCVReturnSuccess).then_some(Self { buffer })
    }
}

impl Drop for PixelBufferLock<'_> {
    fn drop(&mut self) {
        // SAFETY: paired with the successful read-only lock acquired in `PixelBufferLock::acquire`.
        let _ = unsafe {
            CVPixelBufferUnlockBaseAddress(self.buffer, CVPixelBufferLockFlags::ReadOnly)
        };
    }
}

fn lend_sample_buffer(sample_buffer: &CMSampleBuffer, rotation: Rotation, sink: &FrameSink) {
    // SAFETY: `image_buffer` borrows the underlying `CVImageBuffer` (alias `CVPixelBuffer`) owned by `sample_buffer`.
    let Some(buffer) = (unsafe { sample_buffer.image_buffer() }) else {
        return;
    };
    let Some(_lock) = PixelBufferLock::acquire(&buffer) else {
        return;
    };
    let width = CVPixelBufferGetWidth(&buffer);
    let height = CVPixelBufferGetHeight(&buffer);
    let (Ok(width_u32), Ok(height_u32)) = (u32::try_from(width), u32::try_from(height)) else {
        return;
    };
    let fourcc = CVPixelBufferGetPixelFormatType(&buffer);
    let Some((kind, color_range)) = classify_pixel_format(fourcc) else {
        return;
    };
    let Some(pixels) = build_pixel_format(&buffer, kind, height) else {
        return;
    };
    // SAFETY: `sample_buffer` is a live `CMSampleBuffer` borrowed for the delegate callback.
    let pts = unsafe { sample_buffer.presentation_time_stamp() };
    let valid =
        pts.flags.contains(CMTimeFlags::Valid) && !pts.flags.contains(CMTimeFlags::Indefinite);
    let timestamp = cmtime_to_duration(pts.value, pts.timescale, valid);
    let Ok(frame) = Frame::new(width_u32, height_u32, pixels) else {
        return;
    };
    let frame = frame
        .with_color_range(color_range)
        .with_rotation(rotation)
        .with_timestamp(timestamp);
    let _ = (sink)(&frame);
}

fn build_pixel_format<'a>(
    buffer: &'a CVPixelBuffer,
    kind: PixelFormatKind,
    height: usize,
) -> Option<PixelFormat<'a>> {
    match kind {
        PixelFormatKind::Nv12 => {
            if !CVPixelBufferIsPlanar(buffer) || CVPixelBufferGetPlaneCount(buffer) < 2 {
                return None;
            }
            let y = planar_plane(buffer, 0, 1)?;
            let uv = planar_plane(buffer, 1, 2)?;
            Some(PixelFormat::Nv12 { y, uv })
        }
        PixelFormatKind::Yuv420 => {
            if !CVPixelBufferIsPlanar(buffer) || CVPixelBufferGetPlaneCount(buffer) < 3 {
                return None;
            }
            let y = planar_plane(buffer, 0, 1)?;
            let u = planar_plane(buffer, 1, 1)?;
            let v = planar_plane(buffer, 2, 1)?;
            Some(PixelFormat::Yuv420 { y, u, v })
        }
        PixelFormatKind::Bgra => {
            let plane = packed_plane(buffer, height, 4)?;
            Some(PixelFormat::Bgra(plane))
        }
        PixelFormatKind::Yuy2 => {
            let plane = packed_plane(buffer, height, 2)?;
            Some(PixelFormat::Yuy2(plane))
        }
    }
}

fn planar_plane<'a>(
    buffer: &'a CVPixelBuffer,
    plane_index: usize,
    pixel_stride: usize,
) -> Option<Plane<'a>> {
    // SAFETY: `buffer` is locked read-only for `'a` and `plane_index` was bounds-checked against `CVPixelBufferGetPlaneCount`.
    unsafe {
        plane_from_raw(
            CVPixelBufferGetBaseAddressOfPlane(buffer, plane_index),
            CVPixelBufferGetHeightOfPlane(buffer, plane_index),
            CVPixelBufferGetBytesPerRowOfPlane(buffer, plane_index),
            pixel_stride,
        )
    }
}

fn packed_plane<'a>(
    buffer: &'a CVPixelBuffer,
    rows: usize,
    pixel_stride: usize,
) -> Option<Plane<'a>> {
    // SAFETY: `buffer` is locked read-only for `'a` and `rows` is the buffer's pixel height.
    unsafe {
        plane_from_raw(
            CVPixelBufferGetBaseAddress(buffer),
            rows,
            CVPixelBufferGetBytesPerRow(buffer),
            pixel_stride,
        )
    }
}

/// # Safety
///
/// `base` must be null or point to at least `rows * row_stride` readable bytes valid for `'a`.
unsafe fn plane_from_raw<'a>(
    base: *mut std::ffi::c_void,
    rows: usize,
    row_stride: usize,
    pixel_stride: usize,
) -> Option<Plane<'a>> {
    if base.is_null() {
        return None;
    }
    let byte_len = plane_byte_len(rows, row_stride)?;
    // SAFETY: guaranteed by the caller's precondition on `base`, `rows`, and `row_stride`.
    let bytes = unsafe { slice::from_raw_parts(base.cast::<u8>(), byte_len) };
    Some(Plane::new(bytes, row_stride, pixel_stride))
}
