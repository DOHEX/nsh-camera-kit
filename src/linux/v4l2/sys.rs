use std::ffi::{CStr, CString};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::ptr;
use std::slice;

pub(crate) const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub(crate) const V4L2_MEMORY_MMAP: u32 = 1;
pub(crate) const V4L2_FIELD_ANY: u32 = 0;

pub(crate) const V4L2_FRMSIZE_TYPE_DISCRETE: u32 = 1;
pub(crate) const V4L2_FRMSIZE_TYPE_CONTINUOUS: u32 = 2;
pub(crate) const V4L2_FRMSIZE_TYPE_STEPWISE: u32 = 3;

pub(crate) const V4L2_FRMIVAL_TYPE_DISCRETE: u32 = 1;
pub(crate) const V4L2_FRMIVAL_TYPE_CONTINUOUS: u32 = 2;
pub(crate) const V4L2_FRMIVAL_TYPE_STEPWISE: u32 = 3;

pub(crate) const V4L2_QUANTIZATION_FULL_RANGE: u32 = 1;

pub(crate) const V4L2_CTRL_TYPE_INTEGER: u32 = 1;
pub(crate) const V4L2_CTRL_TYPE_INTEGER_MENU: u32 = 9;
pub(crate) const V4L2_CTRL_FLAG_DISABLED: u32 = 0x0001;
pub(crate) const V4L2_CTRL_FLAG_READ_ONLY: u32 = 0x0004;

pub(crate) const V4L2_CID_EXPOSURE_AUTO: u32 = 0x009a_0901;
pub(crate) const V4L2_CID_FOCUS_AUTO: u32 = 0x009a_090c;
pub(crate) const V4L2_CID_ZOOM_ABSOLUTE: u32 = 0x009a_090d;
pub(crate) const V4L2_CID_AUTO_EXPOSURE_BIAS: u32 = 0x009a_0913;
pub(crate) const V4L2_CID_FLASH_LED_MODE: u32 = 0x009c_0901;

pub(crate) const V4L2_EXPOSURE_AUTO: i32 = 0;
pub(crate) const V4L2_EXPOSURE_MANUAL: i32 = 1;
pub(crate) const V4L2_EXPOSURE_APERTURE_PRIORITY: i32 = 3;

pub(crate) const V4L2_FLASH_LED_MODE_NONE: i32 = 0;
pub(crate) const V4L2_FLASH_LED_MODE_TORCH: i32 = 2;

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << IOC_DIRSHIFT)
        | ((ty as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)
}

const fn ior<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_READ, ty, nr, size_of::<T>())
}

const fn iow<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_WRITE, ty, nr, size_of::<T>())
}

const fn iowr<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_READ | IOC_WRITE, ty, nr, size_of::<T>())
}

pub(crate) const VIDIOC_QUERYCAP: u32 = ior::<V4l2Capability>(b'V', 0);
pub(crate) const VIDIOC_ENUM_FMT: u32 = iowr::<V4l2FmtDesc>(b'V', 2);
pub(crate) const VIDIOC_S_FMT: u32 = iowr::<V4l2Format>(b'V', 5);
pub(crate) const VIDIOC_REQBUFS: u32 = iowr::<V4l2RequestBuffers>(b'V', 8);
pub(crate) const VIDIOC_QUERYBUF: u32 = iowr::<V4l2Buffer>(b'V', 9);
pub(crate) const VIDIOC_QBUF: u32 = iowr::<V4l2Buffer>(b'V', 15);
pub(crate) const VIDIOC_DQBUF: u32 = iowr::<V4l2Buffer>(b'V', 17);
pub(crate) const VIDIOC_STREAMON: u32 = iow::<u32>(b'V', 18);
pub(crate) const VIDIOC_STREAMOFF: u32 = iow::<u32>(b'V', 19);
pub(crate) const VIDIOC_G_PARM: u32 = iowr::<V4l2StreamParm>(b'V', 21);
pub(crate) const VIDIOC_S_PARM: u32 = iowr::<V4l2StreamParm>(b'V', 22);
pub(crate) const VIDIOC_G_CTRL: u32 = iowr::<V4l2Control>(b'V', 27);
pub(crate) const VIDIOC_S_CTRL: u32 = iowr::<V4l2Control>(b'V', 28);
pub(crate) const VIDIOC_QUERYCTRL: u32 = iowr::<V4l2QueryCtrl>(b'V', 36);
pub(crate) const VIDIOC_QUERYMENU: u32 = iowr::<V4l2QueryMenu>(b'V', 37);
pub(crate) const VIDIOC_ENUM_FRAMESIZES: u32 = iowr::<V4l2FrmSizeEnum>(b'V', 74);
pub(crate) const VIDIOC_ENUM_FRAMEINTERVALS: u32 = iowr::<V4l2FrmIvalEnum>(b'V', 75);

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2Capability {
    pub(crate) driver: [u8; 16],
    pub(crate) card: [u8; 32],
    pub(crate) bus_info: [u8; 32],
    pub(crate) version: u32,
    pub(crate) capabilities: u32,
    pub(crate) device_caps: u32,
    pub(crate) reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2FmtDesc {
    pub(crate) index: u32,
    pub(crate) type_: u32,
    pub(crate) flags: u32,
    pub(crate) description: [u8; 32],
    pub(crate) pixelformat: u32,
    pub(crate) mbus_code: u32,
    pub(crate) reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2FrmSizeDiscrete {
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2FrmSizeStepwise {
    pub(crate) min_width: u32,
    pub(crate) max_width: u32,
    pub(crate) step_width: u32,
    pub(crate) min_height: u32,
    pub(crate) max_height: u32,
    pub(crate) step_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union V4l2FrmSizeUnion {
    pub(crate) discrete: V4l2FrmSizeDiscrete,
    pub(crate) stepwise: V4l2FrmSizeStepwise,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2FrmSizeEnum {
    pub(crate) index: u32,
    pub(crate) pixel_format: u32,
    pub(crate) type_: u32,
    pub(crate) size: V4l2FrmSizeUnion,
    pub(crate) reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2Fract {
    pub(crate) numerator: u32,
    pub(crate) denominator: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2FrmIvalStepwise {
    pub(crate) min: V4l2Fract,
    pub(crate) max: V4l2Fract,
    pub(crate) step: V4l2Fract,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union V4l2FrmIvalUnion {
    pub(crate) discrete: V4l2Fract,
    pub(crate) stepwise: V4l2FrmIvalStepwise,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2FrmIvalEnum {
    pub(crate) index: u32,
    pub(crate) pixel_format: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) type_: u32,
    pub(crate) interval: V4l2FrmIvalUnion,
    pub(crate) reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2PixFormat {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixelformat: u32,
    pub(crate) field: u32,
    pub(crate) bytesperline: u32,
    pub(crate) sizeimage: u32,
    pub(crate) colorspace: u32,
    pub(crate) priv_: u32,
    pub(crate) flags: u32,
    pub(crate) ycbcr_enc: u32,
    pub(crate) quantization: u32,
    pub(crate) xfer_func: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union V4l2FmtUnion {
    pub(crate) pix: V4l2PixFormat,
    pub(crate) raw_data: [u8; 200],
    _align: *mut libc::c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2Format {
    pub(crate) type_: u32,
    pub(crate) fmt: V4l2FmtUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2CaptureParm {
    pub(crate) capability: u32,
    pub(crate) capturemode: u32,
    pub(crate) timeperframe: V4l2Fract,
    pub(crate) extendedmode: u32,
    pub(crate) readbuffers: u32,
    pub(crate) reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union V4l2StreamParmUnion {
    pub(crate) capture: V4l2CaptureParm,
    pub(crate) raw_data: [u8; 200],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2StreamParm {
    pub(crate) type_: u32,
    pub(crate) parm: V4l2StreamParmUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2RequestBuffers {
    pub(crate) count: u32,
    pub(crate) type_: u32,
    pub(crate) memory: u32,
    pub(crate) capabilities: u32,
    pub(crate) flags: u8,
    pub(crate) reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2Timecode {
    pub(crate) type_: u32,
    pub(crate) flags: u32,
    pub(crate) frames: u8,
    pub(crate) seconds: u8,
    pub(crate) minutes: u8,
    pub(crate) hours: u8,
    pub(crate) userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union V4l2BufferM {
    pub(crate) offset: u32,
    pub(crate) userptr: libc::c_ulong,
    pub(crate) fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2Buffer {
    pub(crate) index: u32,
    pub(crate) type_: u32,
    pub(crate) bytesused: u32,
    pub(crate) flags: u32,
    pub(crate) field: u32,
    pub(crate) timestamp: libc::timeval,
    pub(crate) timecode: V4l2Timecode,
    pub(crate) sequence: u32,
    pub(crate) memory: u32,
    pub(crate) m: V4l2BufferM,
    pub(crate) length: u32,
    pub(crate) reserved2: u32,
    pub(crate) request_fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2QueryCtrl {
    pub(crate) id: u32,
    pub(crate) type_: u32,
    pub(crate) name: [u8; 32],
    pub(crate) minimum: i32,
    pub(crate) maximum: i32,
    pub(crate) step: i32,
    pub(crate) default_value: i32,
    pub(crate) flags: u32,
    pub(crate) reserved: [u32; 2],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) union V4l2QueryMenuUnion {
    pub(crate) name: [u8; 32],
    pub(crate) value: i64,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2QueryMenu {
    pub(crate) id: u32,
    pub(crate) index: u32,
    pub(crate) value: V4l2QueryMenuUnion,
    pub(crate) reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct V4l2Control {
    pub(crate) id: u32,
    pub(crate) value: i32,
}

pub(crate) fn c_bytes_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

pub(crate) fn open_video_device(path: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `c_path` is a valid NUL-terminated path passed to `open` with standard flags.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened valid file descriptor owned exclusively by this caller.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn ioctl_raw(fd: RawFd, request: u32, arg: *mut libc::c_void) -> io::Result<()> {
    loop {
        // SAFETY: `fd` is a live V4L2 descriptor and `arg` matches the kernel ABI for `request`.
        let rc = unsafe { libc::ioctl(fd, request as libc::Ioctl, arg) };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(error);
    }
}

pub(crate) fn ioctl_mut<T>(fd: RawFd, request: u32, value: &mut T) -> io::Result<()> {
    ioctl_raw(fd, request, (value as *mut T).cast::<libc::c_void>())
}

pub(crate) fn ioctl_ref<T>(fd: RawFd, request: u32, value: &T) -> io::Result<()> {
    ioctl_raw(
        fd,
        request,
        (value as *const T).cast_mut().cast::<libc::c_void>(),
    )
}

pub(crate) fn zeroed_struct<T>() -> T {
    // SAFETY: all V4L2 UAPI C structs in this module are plain-old-data where all-zero is valid.
    unsafe { zeroed() }
}

pub(crate) struct MappedBuffer {
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: `MappedBuffer` exclusively owns its mmap region and only exposes shared slices while dequeued.
unsafe impl Send for MappedBuffer {}

impl MappedBuffer {
    pub(crate) fn map(fd: RawFd, length: usize, offset: u32) -> io::Result<Self> {
        // SAFETY: mapping a V4L2 MMAP capture buffer reported by `VIDIOC_QUERYBUF` on `fd`.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                libc::off_t::from(offset),
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ptr, len: length })
    }

    pub(crate) fn as_slice(&self, bytes_used: usize) -> &[u8] {
        let len = bytes_used.min(self.len);
        // SAFETY: `self.ptr` points to a valid live `mmap` region of `self.len` bytes.
        unsafe { slice::from_raw_parts(self.ptr.cast::<u8>(), len) }
    }
}

impl Drop for MappedBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            // SAFETY: `self.ptr` and `self.len` were returned by `libc::mmap` in `MappedBuffer::map`.
            let _ = unsafe { libc::munmap(self.ptr, self.len) };
        }
    }
}

pub(crate) struct WakeupPipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl WakeupPipe {
    pub(crate) fn new() -> io::Result<Self> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` is a valid 2-element array passed to `pipe2`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe2` succeeded and returned two freshly opened owned file descriptors.
        let (read_fd, write_fd) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Ok(Self { read_fd, write_fd })
    }

    pub(crate) fn read_raw_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    pub(crate) fn wake(&self) {
        let byte: u8 = 1;
        // SAFETY: writing a single byte to the non-blocking pipe write end.
        let _ = unsafe {
            libc::write(
                self.write_fd.as_raw_fd(),
                (&raw const byte).cast::<libc::c_void>(),
                1,
            )
        };
    }

    pub(crate) fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: draining bytes from the non-blocking pipe read end into `buf`.
            let n = unsafe {
                libc::read(
                    self.read_fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

pub(crate) fn cstr_from_bytes(bytes: &[u8]) -> Option<&str> {
    let nul = bytes.iter().position(|&b| b == 0)?;
    CStr::from_bytes_with_nul(&bytes[..=nul])
        .ok()?
        .to_str()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn v4l2_uapi_struct_sizes_and_ioctl_numbers_match_linux_abi() {
        assert_eq!(size_of::<V4l2Capability>(), 104);
        assert_eq!(size_of::<V4l2FmtDesc>(), 64);
        assert_eq!(size_of::<V4l2FrmSizeEnum>(), 44);
        assert_eq!(size_of::<V4l2FrmIvalEnum>(), 52);
        assert_eq!(size_of::<V4l2PixFormat>(), 48);
        assert_eq!(size_of::<V4l2StreamParm>(), 204);
        assert_eq!(size_of::<V4l2RequestBuffers>(), 20);
        assert_eq!(size_of::<V4l2QueryCtrl>(), 68);
        assert_eq!(size_of::<V4l2QueryMenu>(), 44);
        assert_eq!(size_of::<V4l2Control>(), 8);

        assert_eq!(VIDIOC_QUERYCAP, 0x8068_5600);
        assert_eq!(VIDIOC_ENUM_FMT, 0xc040_5602);
        assert_eq!(VIDIOC_REQBUFS, 0xc014_5608);
        assert_eq!(VIDIOC_STREAMON, 0x4004_5612);
        assert_eq!(VIDIOC_STREAMOFF, 0x4004_5613);
        assert_eq!(VIDIOC_G_PARM, 0xc0cc_5615);
        assert_eq!(VIDIOC_S_PARM, 0xc0cc_5616);
        assert_eq!(VIDIOC_G_CTRL, 0xc008_561b);
        assert_eq!(VIDIOC_S_CTRL, 0xc008_561c);
        assert_eq!(VIDIOC_QUERYCTRL, 0xc044_5624);
        assert_eq!(VIDIOC_QUERYMENU, 0xc02c_5625);
        assert_eq!(VIDIOC_ENUM_FRAMESIZES, 0xc02c_564a);
        assert_eq!(VIDIOC_ENUM_FRAMEINTERVALS, 0xc034_564b);

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<V4l2Format>(), 208);
            assert_eq!(offset_of!(V4l2Format, fmt), 8);
            assert_eq!(size_of::<V4l2Buffer>(), 88);
            assert_eq!(offset_of!(V4l2Buffer, timestamp), 24);
            assert_eq!(offset_of!(V4l2Buffer, m), 64);
            assert_eq!(offset_of!(V4l2Buffer, length), 72);
            assert_eq!(VIDIOC_S_FMT, 0xc0d0_5605);
            assert_eq!(VIDIOC_QUERYBUF, 0xc058_5609);
            assert_eq!(VIDIOC_QBUF, 0xc058_560f);
            assert_eq!(VIDIOC_DQBUF, 0xc058_5611);
        }
    }
}
