use std::ffi::{CStr, CString, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use ndk_sys as sys;

use super::handles::{Handle, Owned};
use crate::error::{CameraError, CameraErrorKind};

const YUV_420_888: i32 = sys::AIMAGE_FORMATS::AIMAGE_FORMAT_YUV_420_888.0 as i32;
const STREAM_OUTPUT: i32 =
    sys::acamera_metadata_enum_acamera_scaler_available_stream_configurations::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS_OUTPUT.0 as i32;
const LENS_FACING_BACK: u8 =
    sys::acamera_metadata_enum_acamera_lens_facing::ACAMERA_LENS_FACING_BACK.0 as u8;
const HARDWARE_LEVEL_LEGACY: u8 =
    sys::acamera_metadata_enum_acamera_info_supported_hardware_level::ACAMERA_INFO_SUPPORTED_HARDWARE_LEVEL_LEGACY.0 as u8;
const TARGET_PIXELS: i64 = 640 * 480;
const MAX_EDGE: i32 = 1920;
const MAX_IMAGES: i32 = 4;
const LUMA_SAMPLE_STEP: usize = 16;
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Debug, Clone)]
pub(crate) struct CameraChoice {
    pub(crate) id: CString,
    pub(crate) size: Size,
    pub(crate) back_facing: bool,
    pub(crate) hardware_level: u8,
    pub(crate) sensor_orientation: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlaneLayout {
    pub(crate) row_stride: i32,
    pub(crate) pixel_stride: i32,
    pub(crate) length: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameSummary {
    pub(crate) size: Size,
    pub(crate) timestamp_ns: i64,
    pub(crate) planes: [PlaneLayout; 3],
    pub(crate) luma_min: u8,
    pub(crate) luma_max: u8,
}

#[derive(Debug, Clone)]
pub(crate) enum CaptureEvent {
    Frame(FrameSummary),
    InvalidFrame(String),
    Failed(CameraError),
}

pub(crate) type CaptureObserver = Box<dyn Fn(CaptureEvent) + Send + Sync>;

pub(crate) struct NdkCameras {
    manager: Owned<sys::ACameraManager>,
}

impl NdkCameras {
    pub(crate) fn new() -> Result<Self, CameraError> {
        // SAFETY: `ACameraManager_create` returns an owned manager or null, and
        // `ACameraManager_delete` frees it.
        let manager = unsafe {
            Owned::new(
                sys::ACameraManager_create(),
                sys::ACameraManager_delete,
                Handle::Manager,
            )
        }
        .ok_or_else(|| io_error("ACameraManager_create returned null"))?;
        Ok(Self { manager })
    }

    pub(crate) fn choose_back_camera(&self) -> Result<CameraChoice, CameraError> {
        let mut fallback = None;
        for id in self.camera_ids()? {
            let metadata = self.characteristics(&id)?;
            let hardware_level = metadata
                .u8(sys::acamera_metadata_tag::ACAMERA_INFO_SUPPORTED_HARDWARE_LEVEL)
                .unwrap_or(HARDWARE_LEVEL_LEGACY);
            if hardware_level == HARDWARE_LEVEL_LEGACY {
                continue;
            }
            let configurations = metadata
                .i32s(sys::acamera_metadata_tag::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS);
            let Some(size) = closest_yuv_size(&configurations) else {
                continue;
            };
            let back_facing = metadata.u8(sys::acamera_metadata_tag::ACAMERA_LENS_FACING)
                == Some(LENS_FACING_BACK);
            let choice = CameraChoice {
                id,
                size,
                back_facing,
                hardware_level,
                sensor_orientation: metadata
                    .i32s(sys::acamera_metadata_tag::ACAMERA_SENSOR_ORIENTATION)
                    .first()
                    .copied()
                    .unwrap_or(0),
            };
            if back_facing {
                return Ok(choice);
            }
            fallback.get_or_insert(choice);
        }
        fallback.ok_or_else(|| {
            CameraError::unavailable(
                "no camera with a LIMITED or better hardware level offers YUV_420_888 output",
            )
        })
    }

    fn camera_ids(&self) -> Result<Vec<CString>, CameraError> {
        let mut list = ptr::null_mut();
        // SAFETY: the manager is live and `list` receives an owned id list.
        status(
            unsafe { sys::ACameraManager_getCameraIdList(self.manager.as_ptr(), &mut list) },
            "ACameraManager_getCameraIdList",
        )?;
        // SAFETY: a list the call above returned, freed once by `ACameraManager_deleteCameraIdList`.
        let list =
            unsafe { Owned::new(list, sys::ACameraManager_deleteCameraIdList, Handle::IdList) }
                .ok_or_else(|| io_error("ACameraManager_getCameraIdList returned no list"))?;
        // SAFETY: the list stays live until `list` drops at the end of this function.
        let raw = unsafe { &*list.as_ptr() };
        let count = usize::try_from(raw.numCameras).unwrap_or(0);
        Ok((0..count)
            .map(|index| {
                // SAFETY: `cameraIds` holds `numCameras` NUL-terminated strings owned by the list.
                unsafe { CStr::from_ptr(*raw.cameraIds.add(index)) }.to_owned()
            })
            .collect())
    }

    fn characteristics(&self, id: &CStr) -> Result<Metadata, CameraError> {
        let mut metadata = ptr::null_mut();
        // SAFETY: the manager is live, `id` is NUL-terminated and `metadata` receives an owned copy.
        status(
            unsafe {
                sys::ACameraManager_getCameraCharacteristics(
                    self.manager.as_ptr(),
                    id.as_ptr(),
                    &mut metadata,
                )
            },
            "ACameraManager_getCameraCharacteristics",
        )?;
        // SAFETY: metadata the call above returned, freed once by `ACameraMetadata_free`.
        unsafe { Owned::new(metadata, sys::ACameraMetadata_free, Handle::Metadata) }
            .map(Metadata)
            .ok_or_else(|| io_error("ACameraManager_getCameraCharacteristics returned null"))
    }
}

struct Metadata(Owned<sys::ACameraMetadata>);

impl Metadata {
    fn entry(&self, tag: sys::acamera_metadata_tag) -> Option<sys::ACameraMetadata_const_entry> {
        // SAFETY: an all-zero entry is a valid output buffer of plain integers and pointers.
        let mut entry: sys::ACameraMetadata_const_entry = unsafe { std::mem::zeroed() };
        // SAFETY: the metadata is live and `entry` is a writable output buffer.
        let found =
            unsafe { sys::ACameraMetadata_getConstEntry(self.0.as_ptr(), tag.0, &mut entry) };
        (found == sys::camera_status_t::ACAMERA_OK && entry.count > 0).then_some(entry)
    }

    fn u8(&self, tag: sys::acamera_metadata_tag) -> Option<u8> {
        let entry = self.entry(tag)?;
        // SAFETY: a byte-typed entry with `count > 0` points at `count` bytes owned by the metadata.
        Some(unsafe { *entry.data.u8_ })
    }

    fn i32s(&self, tag: sys::acamera_metadata_tag) -> Vec<i32> {
        let Some(entry) = self.entry(tag) else {
            return Vec::new();
        };
        let count = usize::try_from(entry.count).unwrap_or(0);
        // SAFETY: an int32-typed entry points at `count` integers owned by the metadata.
        unsafe { std::slice::from_raw_parts(entry.data.i32_, count) }.to_vec()
    }
}

fn closest_yuv_size(configurations: &[i32]) -> Option<Size> {
    configurations
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|&&[format, _, _, direction]| format == YUV_420_888 && direction == STREAM_OUTPUT)
        .map(|&[_, width, height, _]| Size { width, height })
        .filter(|size| size.width > 0 && size.height > 0)
        .filter(|size| size.width <= MAX_EDGE && size.height <= MAX_EDGE)
        .min_by_key(|size| {
            let pixels = i64::from(size.width) * i64::from(size.height);
            ((pixels - TARGET_PIXELS).abs(), -pixels)
        })
}

struct CallbackContext {
    observer: CaptureObserver,
    session_closed: Mutex<bool>,
    closed: Condvar,
}

impl CallbackContext {
    fn mark_closed(&self) {
        *self
            .session_closed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.closed.notify_all();
    }

    fn wait_closed(&self) -> bool {
        let closed = self
            .session_closed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (closed, _) = self
            .closed
            .wait_timeout_while(closed, SESSION_CLOSE_TIMEOUT, |closed| !*closed)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *closed
    }
}

pub(crate) struct Capture {
    session: Option<Owned<sys::ACameraCaptureSession>>,
    request: Owned<sys::ACaptureRequest>,
    _preview_target: Owned<sys::ACameraOutputTarget>,
    _reader_target: Owned<sys::ACameraOutputTarget>,
    _device: Owned<sys::ACameraDevice>,
    _container: Owned<sys::ACaptureSessionOutputContainer>,
    _preview_output: Owned<sys::ACaptureSessionOutput>,
    _reader_output: Owned<sys::ACaptureSessionOutput>,
    reader: Owned<sys::AImageReader>,
    _cameras: NdkCameras,
    registrations: Option<Box<Registrations>>,
    context: Arc<CallbackContext>,
}

struct Registrations {
    listener: sys::AImageReader_ImageListener,
    device: sys::ACameraDevice_StateCallbacks,
    session: sys::ACameraCaptureSession_stateCallbacks,
}

// SAFETY: the registrations only hold the `CallbackContext` pointer and NDK callback
// function pointers; the context is `Send + Sync` and the functions are thread-safe.
unsafe impl Send for Registrations {}
// SAFETY: as above; the NDK only reads the registrations.
unsafe impl Sync for Registrations {}

impl Capture {
    pub(crate) fn start(
        cameras: NdkCameras,
        choice: &CameraChoice,
        preview_window: *mut sys::ANativeWindow,
        observer: CaptureObserver,
    ) -> Result<Self, CameraError> {
        let context = Arc::new(CallbackContext {
            observer,
            session_closed: Mutex::new(false),
            closed: Condvar::new(),
        });
        let raw_context = Arc::as_ptr(&context).cast_mut().cast::<c_void>();
        let mut registrations = Box::new(Registrations {
            listener: sys::AImageReader_ImageListener {
                context: raw_context,
                onImageAvailable: Some(image_available),
            },
            device: sys::ACameraDevice_StateCallbacks {
                context: raw_context,
                onDisconnected: Some(device_disconnected),
                onError: Some(device_error),
            },
            session: sys::ACameraCaptureSession_stateCallbacks {
                context: raw_context,
                onClosed: Some(session_closed),
                onReady: None,
                onActive: None,
            },
        });

        let mut reader = ptr::null_mut();
        // SAFETY: `reader` receives an owned reader for a supported YUV size.
        media_status(
            unsafe {
                sys::AImageReader_new(
                    choice.size.width,
                    choice.size.height,
                    YUV_420_888,
                    MAX_IMAGES,
                    &mut reader,
                )
            },
            "AImageReader_new",
        )?;
        // SAFETY: a reader the call above returned, freed once by `AImageReader_delete`.
        let reader = unsafe { Owned::new(reader, sys::AImageReader_delete, Handle::Reader) }
            .ok_or_else(|| io_error("AImageReader_new returned null"))?;
        // SAFETY: the reader is live; the registrations and their context outlive the reader
        // because `Capture` drops the reader before them.
        media_status(
            unsafe {
                sys::AImageReader_setImageListener(reader.as_ptr(), &mut registrations.listener)
            },
            "AImageReader_setImageListener",
        )?;
        let mut reader_window = ptr::null_mut();
        // SAFETY: the reader is live; the window it returns stays owned by the reader.
        media_status(
            unsafe { sys::AImageReader_getWindow(reader.as_ptr(), &mut reader_window) },
            "AImageReader_getWindow",
        )?;

        let mut device = ptr::null_mut();
        // SAFETY: the manager is live, the id is NUL-terminated, and the registrations and
        // their context outlive the device because `Capture` closes the device before them.
        status(
            unsafe {
                sys::ACameraManager_openCamera(
                    cameras.manager.as_ptr(),
                    choice.id.as_ptr(),
                    &mut registrations.device,
                    &mut device,
                )
            },
            "ACameraManager_openCamera",
        )?;
        // SAFETY: a device the call above opened, closed once by `close_device`.
        let device = unsafe { Owned::new(device, close_device, Handle::Device) }
            .ok_or_else(|| io_error("ACameraManager_openCamera returned null"))?;

        let mut container = ptr::null_mut();
        // SAFETY: `container` receives an owned output container.
        status(
            unsafe { sys::ACaptureSessionOutputContainer_create(&mut container) },
            "ACaptureSessionOutputContainer_create",
        )?;
        // SAFETY: a container the call above returned, freed once by its free function.
        let container = unsafe {
            Owned::new(
                container,
                sys::ACaptureSessionOutputContainer_free,
                Handle::OutputContainer,
            )
        }
        .ok_or_else(|| io_error("ACaptureSessionOutputContainer_create returned null"))?;
        let preview_output = session_output(preview_window)?;
        let reader_output = session_output(reader_window)?;
        for output in [&preview_output, &reader_output] {
            // SAFETY: the container and the output are live.
            status(
                unsafe {
                    sys::ACaptureSessionOutputContainer_add(container.as_ptr(), output.as_ptr())
                },
                "ACaptureSessionOutputContainer_add",
            )?;
        }

        let mut request = ptr::null_mut();
        // SAFETY: the device is live and `request` receives an owned request.
        status(
            unsafe {
                sys::ACameraDevice_createCaptureRequest(
                    device.as_ptr(),
                    sys::ACameraDevice_request_template::TEMPLATE_PREVIEW,
                    &mut request,
                )
            },
            "ACameraDevice_createCaptureRequest",
        )?;
        // SAFETY: a request the call above returned, freed once by `ACaptureRequest_free`.
        let request = unsafe { Owned::new(request, sys::ACaptureRequest_free, Handle::Request) }
            .ok_or_else(|| io_error("ACameraDevice_createCaptureRequest returned null"))?;
        let preview_target = output_target(preview_window)?;
        let reader_target = output_target(reader_window)?;
        for target in [&preview_target, &reader_target] {
            // SAFETY: the request and the target are live.
            status(
                unsafe { sys::ACaptureRequest_addTarget(request.as_ptr(), target.as_ptr()) },
                "ACaptureRequest_addTarget",
            )?;
        }

        let mut session = ptr::null_mut();
        // SAFETY: the device and the container are live, and the registrations and their
        // context outlive the session because `Capture` waits for `onClosed` before dropping them.
        status(
            unsafe {
                sys::ACameraDevice_createCaptureSession(
                    device.as_ptr(),
                    container.as_ptr(),
                    &registrations.session,
                    &mut session,
                )
            },
            "ACameraDevice_createCaptureSession",
        )?;
        // SAFETY: a session the call above returned, closed once by `ACameraCaptureSession_close`.
        let session =
            unsafe { Owned::new(session, sys::ACameraCaptureSession_close, Handle::Session) }
                .ok_or_else(|| io_error("ACameraDevice_createCaptureSession returned null"))?;

        let capture = Self {
            session: Some(session),
            request,
            _preview_target: preview_target,
            _reader_target: reader_target,
            _device: device,
            _container: container,
            _preview_output: preview_output,
            _reader_output: reader_output,
            reader,
            _cameras: cameras,
            registrations: Some(registrations),
            context,
        };
        capture.repeat()?;
        Ok(capture)
    }

    fn repeat(&self) -> Result<(), CameraError> {
        let Some(session) = &self.session else {
            return Err(io_error("the capture session is closed"));
        };
        let mut requests = [self.request.as_ptr()];
        // SAFETY: the session and the request are live; the NDK copies the request list.
        status(
            unsafe {
                sys::ACameraCaptureSession_setRepeatingRequest(
                    session.as_ptr(),
                    ptr::null_mut(),
                    1,
                    requests.as_mut_ptr(),
                    ptr::null_mut(),
                )
            },
            "ACameraCaptureSession_setRepeatingRequest",
        )
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: the reader is live; a null listener unregisters the image callback.
        unsafe { sys::AImageReader_setImageListener(self.reader.as_ptr(), ptr::null_mut()) };
        let Some(session) = self.session.take() else {
            return;
        };
        // SAFETY: the session is live until it is closed below.
        unsafe { sys::ACameraCaptureSession_stopRepeating(session.as_ptr()) };
        let session = session.into_raw();
        // SAFETY: `into_raw` handed over the only owner of the live session.
        unsafe { sys::ACameraCaptureSession_close(session) };
        if self.context.wait_closed() {
            Handle::Session.closed();
            return;
        }
        log::error!(
            "nsh-camera-kit: the capture session did not report onClosed in time; its callback \
             registrations stay allocated"
        );
        if let Some(registrations) = self.registrations.take() {
            Box::leak(registrations);
        }
        std::mem::forget(Arc::clone(&self.context));
    }
}

fn session_output(
    window: *mut sys::ANativeWindow,
) -> Result<Owned<sys::ACaptureSessionOutput>, CameraError> {
    let mut output = ptr::null_mut();
    // SAFETY: `window` is a live native window and `output` receives an owned output.
    status(
        unsafe { sys::ACaptureSessionOutput_create(window, &mut output) },
        "ACaptureSessionOutput_create",
    )?;
    // SAFETY: an output the call above returned, freed once by `ACaptureSessionOutput_free`.
    unsafe {
        Owned::new(
            output,
            sys::ACaptureSessionOutput_free,
            Handle::SessionOutput,
        )
    }
    .ok_or_else(|| io_error("ACaptureSessionOutput_create returned null"))
}

fn output_target(
    window: *mut sys::ANativeWindow,
) -> Result<Owned<sys::ACameraOutputTarget>, CameraError> {
    let mut target = ptr::null_mut();
    // SAFETY: `window` is a live native window and `target` receives an owned target.
    status(
        unsafe { sys::ACameraOutputTarget_create(window, &mut target) },
        "ACameraOutputTarget_create",
    )?;
    // SAFETY: a target the call above returned, freed once by `ACameraOutputTarget_free`.
    unsafe { Owned::new(target, sys::ACameraOutputTarget_free, Handle::OutputTarget) }
        .ok_or_else(|| io_error("ACameraOutputTarget_create returned null"))
}

unsafe extern "C" fn close_device(device: *mut sys::ACameraDevice) {
    // SAFETY: the caller passes a device it owns and never uses again.
    let closed = unsafe { sys::ACameraDevice_close(device) };
    if closed != sys::camera_status_t::ACAMERA_OK {
        log::warn!(
            "nsh-camera-kit: ACameraDevice_close failed with {}",
            closed.0
        );
    }
}

/// # Safety
///
/// `context` is the `CallbackContext` pointer that `Capture::start` registered, which
/// `Capture` keeps alive until every callback carrying it is unregistered.
unsafe fn callback_context<'a>(context: *mut c_void) -> &'a CallbackContext {
    // SAFETY: guaranteed by the caller.
    unsafe { &*context.cast::<CallbackContext>() }
}

unsafe extern "C" fn image_available(context: *mut c_void, reader: *mut sys::AImageReader) {
    // SAFETY: the NDK passes back the context `Capture::start` registered.
    let context = unsafe { callback_context(context) };
    let delivered = catch_unwind(AssertUnwindSafe(|| {
        let mut image = ptr::null_mut();
        // SAFETY: the reader is live while its listener runs.
        let acquired = unsafe { sys::AImageReader_acquireNextImage(reader, &mut image) };
        if acquired != sys::media_status_t::AMEDIA_OK {
            return;
        }
        // SAFETY: an image the call above acquired, returned once by `AImage_delete`.
        let Some(image) = (unsafe { Owned::new(image, sys::AImage_delete, Handle::Image) }) else {
            return;
        };
        let event = match summarize(&image) {
            Ok(frame) => CaptureEvent::Frame(frame),
            Err(reason) => CaptureEvent::InvalidFrame(reason),
        };
        drop(image);
        (context.observer)(event);
    }));
    if delivered.is_err() {
        log::error!("nsh-camera-kit: the image listener panicked");
    }
}

unsafe extern "C" fn device_disconnected(context: *mut c_void, _device: *mut sys::ACameraDevice) {
    // SAFETY: the NDK passes back the context `Capture::start` registered.
    let context = unsafe { callback_context(context) };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        (context.observer)(CaptureEvent::Failed(CameraError::new(
            CameraErrorKind::DeviceNotFound,
            "the camera device disconnected",
        )));
    }));
}

unsafe extern "C" fn device_error(
    context: *mut c_void,
    _device: *mut sys::ACameraDevice,
    error: c_int,
) {
    // SAFETY: the NDK passes back the context `Capture::start` registered.
    let context = unsafe { callback_context(context) };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        (context.observer)(CaptureEvent::Failed(CameraError::new(
            CameraErrorKind::Io,
            format!("the camera device reported error {error}"),
        )));
    }));
}

unsafe extern "C" fn session_closed(
    context: *mut c_void,
    _session: *mut sys::ACameraCaptureSession,
) {
    // SAFETY: the NDK passes back the context `Capture::start` registered.
    let context = unsafe { callback_context(context) };
    let _ = catch_unwind(AssertUnwindSafe(|| context.mark_closed()));
}

fn summarize(image: &Owned<sys::AImage>) -> Result<FrameSummary, String> {
    let image = image.as_ptr().cast_const();
    let read = |what: &str, get: &dyn Fn(*mut i32) -> sys::media_status_t| {
        let mut value = 0;
        if get(&mut value) == sys::media_status_t::AMEDIA_OK {
            Ok(value)
        } else {
            Err(format!("AImage_get{what} failed"))
        }
    };
    // SAFETY: the image is live for the whole summary and each getter writes one integer.
    let format = read("Format", &|out| unsafe {
        sys::AImage_getFormat(image, out)
    })?;
    // SAFETY: as above.
    let width = read("Width", &|out| unsafe { sys::AImage_getWidth(image, out) })?;
    // SAFETY: as above.
    let height = read("Height", &|out| unsafe {
        sys::AImage_getHeight(image, out)
    })?;
    // SAFETY: as above.
    let plane_count = read("NumberOfPlanes", &|out| unsafe {
        sys::AImage_getNumberOfPlanes(image, out)
    })?;
    let mut timestamp_ns = 0;
    // SAFETY: the image is live and the getter writes one integer.
    unsafe { sys::AImage_getTimestamp(image, &mut timestamp_ns) };
    if format != YUV_420_888 {
        return Err(format!("format {format:#x} is not YUV_420_888"));
    }
    if plane_count != 3 {
        return Err(format!("{plane_count} planes instead of 3"));
    }
    let mut planes = [PlaneLayout {
        row_stride: 0,
        pixel_stride: 0,
        length: 0,
    }; 3];
    let mut luma: &[u8] = &[];
    for (index, plane) in planes.iter_mut().enumerate() {
        let index = index as c_int;
        // SAFETY: the image is live, `index` is below the plane count and the getter writes one integer.
        plane.row_stride = read("PlaneRowStride", &|out| unsafe {
            sys::AImage_getPlaneRowStride(image, index, out)
        })?;
        // SAFETY: as above.
        plane.pixel_stride = read("PlanePixelStride", &|out| unsafe {
            sys::AImage_getPlanePixelStride(image, index, out)
        })?;
        let mut data = ptr::null_mut();
        let mut length = 0;
        // SAFETY: the image is live and `index` is below the plane count.
        let found = unsafe { sys::AImage_getPlaneData(image, index, &mut data, &mut length) };
        if found != sys::media_status_t::AMEDIA_OK || data.is_null() || length <= 0 {
            return Err(format!("plane {index} has no data"));
        }
        plane.length = length;
        if index == 0 {
            // SAFETY: the plane's `length` bytes stay valid until the image is deleted,
            // which happens after this summary returns.
            luma = unsafe { std::slice::from_raw_parts(data, length as usize) };
        }
    }
    let size = Size { width, height };
    validate_layout(size, &planes)?;
    let (luma_min, luma_max) = luma_range(luma, size, planes[0].row_stride);
    Ok(FrameSummary {
        size,
        timestamp_ns,
        planes,
        luma_min,
        luma_max,
    })
}

fn validate_layout(size: Size, planes: &[PlaneLayout; 3]) -> Result<(), String> {
    let Size { width, height } = size;
    if width <= 0 || height <= 0 {
        return Err(format!("frame size {width}x{height} is empty"));
    }
    let [luma, u, v] = planes;
    if luma.pixel_stride != 1 {
        return Err(format!("luma pixel stride {} is not 1", luma.pixel_stride));
    }
    if luma.row_stride < width {
        return Err(format!(
            "luma row stride {} is below the width {width}",
            luma.row_stride
        ));
    }
    let luma_needed = i64::from(luma.row_stride) * i64::from(height - 1) + i64::from(width);
    if i64::from(luma.length) < luma_needed {
        return Err(format!(
            "luma plane holds {} bytes, {luma_needed} needed",
            luma.length
        ));
    }
    let chroma_width = (width + 1) / 2;
    let chroma_height = (height + 1) / 2;
    for (name, plane) in [("u", u), ("v", v)] {
        if !matches!(plane.pixel_stride, 1 | 2) {
            return Err(format!(
                "{name} pixel stride {} is neither 1 nor 2",
                plane.pixel_stride
            ));
        }
        let row_span = i64::from(chroma_width - 1) * i64::from(plane.pixel_stride) + 1;
        if i64::from(plane.row_stride) < row_span {
            return Err(format!(
                "{name} row stride {} is below the row span {row_span}",
                plane.row_stride
            ));
        }
        let needed = i64::from(plane.row_stride) * i64::from(chroma_height - 1) + row_span;
        if i64::from(plane.length) < needed {
            return Err(format!(
                "{name} plane holds {} bytes, {needed} needed",
                plane.length
            ));
        }
    }
    if u.pixel_stride != v.pixel_stride || u.row_stride != v.row_stride {
        return Err("u and v planes disagree on their strides".into());
    }
    Ok(())
}

fn luma_range(luma: &[u8], size: Size, row_stride: i32) -> (u8, u8) {
    let row_stride = row_stride as usize;
    let width = size.width as usize;
    (0..size.height as usize)
        .step_by(LUMA_SAMPLE_STEP)
        .flat_map(|row| {
            let start = row * row_stride;
            luma[start..start + width]
                .iter()
                .step_by(LUMA_SAMPLE_STEP)
                .copied()
        })
        .fold((u8::MAX, u8::MIN), |(low, high), sample| {
            (low.min(sample), high.max(sample))
        })
}

fn status(status: sys::camera_status_t, call: &str) -> Result<(), CameraError> {
    if status == sys::camera_status_t::ACAMERA_OK {
        return Ok(());
    }
    let kind = match status {
        sys::camera_status_t::ACAMERA_ERROR_PERMISSION_DENIED => CameraErrorKind::Denied,
        sys::camera_status_t::ACAMERA_ERROR_CAMERA_IN_USE
        | sys::camera_status_t::ACAMERA_ERROR_MAX_CAMERA_IN_USE => CameraErrorKind::Busy,
        sys::camera_status_t::ACAMERA_ERROR_CAMERA_DISCONNECTED => CameraErrorKind::DeviceNotFound,
        _ => CameraErrorKind::Io,
    };
    Err(CameraError::new(
        kind,
        format!("{call} failed with {}", status.0),
    ))
}

fn media_status(status: sys::media_status_t, call: &str) -> Result<(), CameraError> {
    if status == sys::media_status_t::AMEDIA_OK {
        return Ok(());
    }
    Err(io_error(format!("{call} failed with {}", status.0)))
}

fn io_error(message: impl Into<String>) -> CameraError {
    CameraError::new(CameraErrorKind::Io, message)
}
