use std::ffi::{CStr, CString};
use std::mem::ManuallyDrop;
use std::ptr::{self, NonNull};

use ndk_sys as sys;

use crate::error::{CameraError, CameraErrorKind};

pub(crate) const YUV_420_888: i32 = sys::AIMAGE_FORMATS::AIMAGE_FORMAT_YUV_420_888.0 as i32;

pub(crate) type Release<T> = unsafe extern "C" fn(*mut T);

pub(crate) struct Owned<T> {
    ptr: NonNull<T>,
    release: Release<T>,
}

impl<T> Owned<T> {
    /// # Safety
    ///
    /// `ptr` is null or a live NDK object that `release` frees exactly once,
    /// from any thread.
    pub(crate) unsafe fn new(ptr: *mut T, release: Release<T>) -> Option<Self> {
        Some(Self {
            ptr: NonNull::new(ptr)?,
            release,
        })
    }

    pub(crate) fn as_ptr(&self) -> *mut T {
        self.ptr.as_ptr()
    }

    pub(crate) fn into_raw(self) -> *mut T {
        ManuallyDrop::new(self).ptr.as_ptr()
    }
}

impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: `new` took ownership of a live object that only this drop releases.
        unsafe { (self.release)(self.ptr.as_ptr()) };
    }
}

// SAFETY: the NDK camera, media and native-window objects wrapped here are
// documented as usable from any thread.
unsafe impl<T> Send for Owned<T> {}
// SAFETY: as above; shared access only passes the pointer back to the NDK.
unsafe impl<T> Sync for Owned<T> {}

pub(crate) struct Registration<T>(Box<T>);

impl<T> Registration<T> {
    pub(crate) fn new(callbacks: T) -> Self {
        Self(Box::new(callbacks))
    }

    pub(crate) fn as_ptr(&self) -> *const T {
        &*self.0
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut T {
        &mut *self.0
    }
}

// SAFETY: a registration holds NDK callback function pointers and a context that is an id cast
// to a pointer, which Rust never dereferences, so moving it across threads shares no memory.
unsafe impl<T> Send for Registration<T> {}
// SAFETY: as above; the NDK only reads the registration.
unsafe impl<T> Sync for Registration<T> {}

pub(crate) fn camera_status(status: sys::camera_status_t, call: &str) -> Result<(), CameraError> {
    if status == sys::camera_status_t::ACAMERA_OK {
        return Ok(());
    }
    let kind = match status {
        sys::camera_status_t::ACAMERA_ERROR_PERMISSION_DENIED => CameraErrorKind::Denied,
        sys::camera_status_t::ACAMERA_ERROR_CAMERA_DISABLED => CameraErrorKind::Unavailable,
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

pub(crate) fn media_status(status: sys::media_status_t, call: &str) -> Result<(), CameraError> {
    if status == sys::media_status_t::AMEDIA_OK {
        return Ok(());
    }
    Err(io_error(format!("{call} failed with {}", status.0)))
}

pub(crate) fn io_error(message: impl Into<String>) -> CameraError {
    CameraError::new(CameraErrorKind::Io, message)
}

pub(crate) struct CameraManager {
    manager: Owned<sys::ACameraManager>,
}

impl CameraManager {
    pub(crate) fn new() -> Result<Self, CameraError> {
        // SAFETY: `ACameraManager_create` returns an owned manager or null, and
        // `ACameraManager_delete` frees it.
        let manager =
            unsafe { Owned::new(sys::ACameraManager_create(), sys::ACameraManager_delete) }
                .ok_or_else(|| io_error("ACameraManager_create returned null"))?;
        Ok(Self { manager })
    }

    pub(crate) fn as_ptr(&self) -> *mut sys::ACameraManager {
        self.manager.as_ptr()
    }

    pub(crate) fn camera_ids(&self) -> Result<Vec<CString>, CameraError> {
        let mut list = ptr::null_mut();
        // SAFETY: the manager is live and `list` receives an owned id list.
        camera_status(
            unsafe { sys::ACameraManager_getCameraIdList(self.as_ptr(), &mut list) },
            "ACameraManager_getCameraIdList",
        )?;
        // SAFETY: a list the call above returned, freed once by `ACameraManager_deleteCameraIdList`.
        let list = unsafe { Owned::new(list, sys::ACameraManager_deleteCameraIdList) }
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

    pub(crate) fn characteristics(&self, id: &CStr) -> Result<Metadata, CameraError> {
        let mut metadata = ptr::null_mut();
        // SAFETY: the manager is live, `id` is NUL-terminated and `metadata` receives an owned copy.
        camera_status(
            unsafe {
                sys::ACameraManager_getCameraCharacteristics(
                    self.as_ptr(),
                    id.as_ptr(),
                    &mut metadata,
                )
            },
            "ACameraManager_getCameraCharacteristics",
        )?;
        // SAFETY: metadata the call above returned, freed once by `ACameraMetadata_free`.
        unsafe { Owned::new(metadata, sys::ACameraMetadata_free) }
            .map(Metadata)
            .ok_or_else(|| io_error("ACameraManager_getCameraCharacteristics returned null"))
    }
}

pub(crate) struct Metadata(Owned<sys::ACameraMetadata>);

impl Metadata {
    fn entry(&self, tag: sys::acamera_metadata_tag) -> Option<sys::ACameraMetadata_const_entry> {
        // SAFETY: an all-zero entry is a valid output buffer of plain integers and pointers.
        let mut entry: sys::ACameraMetadata_const_entry = unsafe { std::mem::zeroed() };
        // SAFETY: the metadata is live and `entry` is a writable output buffer.
        let found =
            unsafe { sys::ACameraMetadata_getConstEntry(self.0.as_ptr(), tag.0, &mut entry) };
        (found == sys::camera_status_t::ACAMERA_OK && entry.count > 0).then_some(entry)
    }

    fn values<T: Copy>(
        &self,
        tag: sys::acamera_metadata_tag,
        data: impl FnOnce(&sys::ACameraMetadata_const_entry) -> *const T,
    ) -> Vec<T> {
        let Some(entry) = self.entry(tag) else {
            return Vec::new();
        };
        let count = usize::try_from(entry.count).unwrap_or(0);
        let start = data(&entry);
        if start.is_null() {
            return Vec::new();
        }
        // SAFETY: an entry of the tag's type points at `count` values owned by the metadata,
        // which stays live while this copy is taken.
        unsafe { std::slice::from_raw_parts(start, count) }.to_vec()
    }

    pub(crate) fn u8s(&self, tag: sys::acamera_metadata_tag) -> Vec<u8> {
        // SAFETY: a byte-typed tag stores its values behind `u8_`.
        self.values(tag, |entry| unsafe { entry.data.u8_ })
    }

    pub(crate) fn i32s(&self, tag: sys::acamera_metadata_tag) -> Vec<i32> {
        // SAFETY: an int32-typed tag stores its values behind `i32_`.
        self.values(tag, |entry| unsafe { entry.data.i32_ })
    }

    pub(crate) fn i64s(&self, tag: sys::acamera_metadata_tag) -> Vec<i64> {
        // SAFETY: an int64-typed tag stores its values behind `i64_`.
        self.values(tag, |entry| unsafe { entry.data.i64_ })
    }

    pub(crate) fn f32s(&self, tag: sys::acamera_metadata_tag) -> Vec<f32> {
        // SAFETY: a float-typed tag stores its values behind `f`.
        self.values(tag, |entry| unsafe { entry.data.f })
    }

    pub(crate) fn rationals(
        &self,
        tag: sys::acamera_metadata_tag,
    ) -> Vec<sys::ACameraMetadata_rational> {
        // SAFETY: a rational-typed tag stores its values behind `r`.
        self.values(tag, |entry| unsafe { entry.data.r })
    }
}

pub(crate) struct CaptureRequest {
    request: Owned<sys::ACaptureRequest>,
}

impl CaptureRequest {
    pub(crate) fn new(device: *mut sys::ACameraDevice) -> Result<Self, CameraError> {
        let mut request = ptr::null_mut();
        // SAFETY: the caller passes a live device and `request` receives an owned request.
        camera_status(
            unsafe {
                sys::ACameraDevice_createCaptureRequest(
                    device,
                    sys::ACameraDevice_request_template::TEMPLATE_PREVIEW,
                    &mut request,
                )
            },
            "ACameraDevice_createCaptureRequest",
        )?;
        // SAFETY: a request the call above returned, freed once by `ACaptureRequest_free`.
        let request = unsafe { Owned::new(request, sys::ACaptureRequest_free) }
            .ok_or_else(|| io_error("ACameraDevice_createCaptureRequest returned null"))?;
        Ok(Self { request })
    }

    pub(crate) fn as_ptr(&self) -> *mut sys::ACaptureRequest {
        self.request.as_ptr()
    }

    pub(crate) fn add_target(
        &self,
        target: &Owned<sys::ACameraOutputTarget>,
    ) -> Result<(), CameraError> {
        // SAFETY: the request and the target are live.
        camera_status(
            unsafe { sys::ACaptureRequest_addTarget(self.as_ptr(), target.as_ptr()) },
            "ACaptureRequest_addTarget",
        )
    }

    pub(crate) fn remove_target(&self, target: &Owned<sys::ACameraOutputTarget>) {
        // SAFETY: the request and the target are live; removing an absent target is a no-op.
        unsafe { sys::ACaptureRequest_removeTarget(self.as_ptr(), target.as_ptr()) };
    }

    pub(crate) fn set_u8(
        &self,
        tag: sys::acamera_metadata_tag,
        value: u8,
    ) -> Result<(), CameraError> {
        // SAFETY: the request is live and the NDK copies the one value it reads.
        camera_status(
            unsafe { sys::ACaptureRequest_setEntry_u8(self.as_ptr(), tag.0, 1, &value) },
            "ACaptureRequest_setEntry_u8",
        )
    }

    pub(crate) fn set_i32s(
        &self,
        tag: sys::acamera_metadata_tag,
        values: &[i32],
    ) -> Result<(), CameraError> {
        let count = u32::try_from(values.len()).unwrap_or(u32::MAX);
        let data = if values.is_empty() {
            ptr::null()
        } else {
            values.as_ptr()
        };
        // SAFETY: the request is live and the NDK copies `count` values from `data`; a zero
        // count with a null pointer removes the entry.
        camera_status(
            unsafe { sys::ACaptureRequest_setEntry_i32(self.as_ptr(), tag.0, count, data) },
            "ACaptureRequest_setEntry_i32",
        )
    }

    pub(crate) fn set_f32(
        &self,
        tag: sys::acamera_metadata_tag,
        value: f32,
    ) -> Result<(), CameraError> {
        // SAFETY: the request is live and the NDK copies the one value it reads.
        camera_status(
            unsafe { sys::ACaptureRequest_setEntry_float(self.as_ptr(), tag.0, 1, &value) },
            "ACaptureRequest_setEntry_float",
        )
    }
}

pub(crate) fn output_target(
    window: *mut sys::ANativeWindow,
) -> Result<Owned<sys::ACameraOutputTarget>, CameraError> {
    let mut target = ptr::null_mut();
    // SAFETY: `window` is a live native window and `target` receives an owned target.
    camera_status(
        unsafe { sys::ACameraOutputTarget_create(window, &mut target) },
        "ACameraOutputTarget_create",
    )?;
    // SAFETY: a target the call above returned, freed once by `ACameraOutputTarget_free`.
    unsafe { Owned::new(target, sys::ACameraOutputTarget_free) }
        .ok_or_else(|| io_error("ACameraOutputTarget_create returned null"))
}

pub(crate) fn session_output(
    window: *mut sys::ANativeWindow,
) -> Result<Owned<sys::ACaptureSessionOutput>, CameraError> {
    let mut output = ptr::null_mut();
    // SAFETY: `window` is a live native window and `output` receives an owned output.
    camera_status(
        unsafe { sys::ACaptureSessionOutput_create(window, &mut output) },
        "ACaptureSessionOutput_create",
    )?;
    // SAFETY: an output the call above returned, freed once by `ACaptureSessionOutput_free`.
    unsafe { Owned::new(output, sys::ACaptureSessionOutput_free) }
        .ok_or_else(|| io_error("ACaptureSessionOutput_create returned null"))
}
