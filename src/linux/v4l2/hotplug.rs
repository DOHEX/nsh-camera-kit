use std::ffi::CString;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use super::mapping::parse_video_node_index;
use super::sys::{WakeupPipe, cstr_from_bytes};

const INOTIFY_DEBOUNCE_MS: i32 = 120;

pub(crate) struct HotplugWatcher {
    stop: Arc<AtomicBool>,
    wakeup: Arc<WakeupPipe>,
    thread: Option<JoinHandle<()>>,
}

impl HotplugWatcher {
    pub(crate) fn start(on_change: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        // SAFETY: `inotify_init1` initializes a new non-blocking close-on-exec inotify descriptor.
        let raw_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a valid freshly opened file descriptor.
        let inotify_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let dev_path = CString::new("/dev").expect("static path has no NUL");
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_TO
            | libc::IN_MOVED_FROM
            | libc::IN_ATTRIB;
        // SAFETY: `inotify_fd` is valid and `dev_path` is a NUL-terminated string.
        let wd =
            unsafe { libc::inotify_add_watch(inotify_fd.as_raw_fd(), dev_path.as_ptr(), mask) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }

        let wakeup = Arc::new(WakeupPipe::new()?);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let wakeup_thread = wakeup.clone();
        let thread = thread::Builder::new()
            .name("nsh-camera-kit-v4l2-hotplug".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&on_change));
                watch_loop(inotify_fd, &wakeup_thread, &stop_thread, &on_change);
            })?;

        Ok(Self {
            stop,
            wakeup,
            thread: Some(thread),
        })
    }
}

impl Drop for HotplugWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wakeup.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn watch_loop(
    inotify_fd: OwnedFd,
    wakeup: &WakeupPipe,
    stop: &AtomicBool,
    on_change: &(dyn Fn() + Send + Sync),
) {
    let mut pending_notify = false;
    let mut buf = [0u8; 4096];

    while !stop.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd {
                fd: inotify_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wakeup.read_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = if pending_notify {
            INOTIFY_DEBOUNCE_MS
        } else {
            -1
        };
        // SAFETY: `fds` points to 2 valid `pollfd` entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if stop.load(Ordering::Acquire) || (fds[1].revents & libc::POLLIN) != 0 {
            wakeup.drain();
            if stop.load(Ordering::Acquire) {
                break;
            }
        }
        if rc == 0 && pending_notify {
            pending_notify = false;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(on_change));
            continue;
        }
        if (fds[0].revents & libc::POLLIN) != 0
            && read_video_events(inotify_fd.as_raw_fd(), &mut buf)
        {
            pending_notify = true;
        }
    }
}

fn read_video_events(fd: libc::c_int, buf: &mut [u8]) -> bool {
    let mut matched = false;
    loop {
        // SAFETY: reading inotify events from valid non-blocking `fd` into `buf`.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
        let n = n as usize;
        let mut offset = 0;
        let header_size = size_of::<libc::inotify_event>();
        while offset + header_size <= n {
            // SAFETY: `offset + header_size <= n`; reading unaligned `inotify_event` header.
            let event = unsafe {
                buf.as_ptr()
                    .add(offset)
                    .cast::<libc::inotify_event>()
                    .read_unaligned()
            };
            let name_len = event.len as usize;
            let name_start = offset + header_size;
            let next_offset = name_start.saturating_add(name_len);
            if next_offset > n {
                break;
            }
            if name_len > 0
                && let Some(name) = cstr_from_bytes(&buf[name_start..next_offset])
                && parse_video_node_index(name).is_some()
            {
                matched = true;
            }
            offset = next_offset;
        }
    }
    matched
}
