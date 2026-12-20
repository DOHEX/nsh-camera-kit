use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handle {
    Manager,
    Metadata,
    IdList,
    Device,
    Reader,
    Image,
    Window,
    Surface,
    OutputContainer,
    SessionOutput,
    OutputTarget,
    Request,
    Session,
}

impl Handle {
    const ALL: [Self; 13] = [
        Self::Manager,
        Self::Metadata,
        Self::IdList,
        Self::Device,
        Self::Reader,
        Self::Image,
        Self::Window,
        Self::Surface,
        Self::OutputContainer,
        Self::SessionOutput,
        Self::OutputTarget,
        Self::Request,
        Self::Session,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Manager => "ACameraManager",
            Self::Metadata => "ACameraMetadata",
            Self::IdList => "ACameraIdList",
            Self::Device => "ACameraDevice",
            Self::Reader => "AImageReader",
            Self::Image => "AImage",
            Self::Window => "ANativeWindow",
            Self::Surface => "android.view.Surface",
            Self::OutputContainer => "ACaptureSessionOutputContainer",
            Self::SessionOutput => "ACaptureSessionOutput",
            Self::OutputTarget => "ACameraOutputTarget",
            Self::Request => "ACaptureRequest",
            Self::Session => "ACameraCaptureSession",
        }
    }

    fn counter(self) -> &'static AtomicUsize {
        static LIVE: [AtomicUsize; Handle::ALL.len()] =
            [const { AtomicUsize::new(0) }; Handle::ALL.len()];
        &LIVE[self as usize]
    }

    pub(crate) fn opened(self) {
        self.counter().fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn closed(self) {
        self.counter().fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn live() -> Vec<(&'static str, usize)> {
    Handle::ALL
        .iter()
        .map(|handle| (handle.name(), handle.counter().load(Ordering::Acquire)))
        .filter(|&(_, count)| count > 0)
        .collect()
}

pub(crate) type Release<T> = unsafe extern "C" fn(*mut T);

pub(crate) struct Owned<T> {
    ptr: NonNull<T>,
    release: Release<T>,
    handle: Handle,
}

impl<T> Owned<T> {
    /// # Safety
    ///
    /// `ptr` is null or a live NDK object that `release` frees exactly once,
    /// from any thread.
    pub(crate) unsafe fn new(ptr: *mut T, release: Release<T>, handle: Handle) -> Option<Self> {
        let ptr = NonNull::new(ptr)?;
        handle.opened();
        Some(Self {
            ptr,
            release,
            handle,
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
        self.handle.closed();
    }
}

// SAFETY: the NDK camera, media and native-window objects wrapped here are
// documented as usable from any thread.
unsafe impl<T> Send for Owned<T> {}
// SAFETY: as above; shared access only passes the pointer back to the NDK.
unsafe impl<T> Sync for Owned<T> {}
