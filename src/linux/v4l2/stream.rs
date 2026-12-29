use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::discovery::{DiscoveredV4l2Device, V4l2ControlCaps};
use super::mapping::{
    RawV4l2Mode, SelectedV4l2Mode, V4l2FrameLayout, V4l2PixelLayout, borrow_v4l2_frame,
    decode_mjpeg_to_bgra, fps_to_frame_interval, map_v4l2_errno, select_v4l2_mode,
};
use super::sys::{
    MappedBuffer, V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_CID_AUTO_EXPOSURE_BIAS, V4L2_CID_EXPOSURE_AUTO,
    V4L2_CID_FLASH_LED_MODE, V4L2_CID_FOCUS_AUTO, V4L2_CID_ZOOM_ABSOLUTE,
    V4L2_EXPOSURE_APERTURE_PRIORITY, V4L2_EXPOSURE_AUTO, V4L2_EXPOSURE_MANUAL, V4L2_FIELD_ANY,
    V4L2_FLASH_LED_MODE_NONE, V4L2_FLASH_LED_MODE_TORCH, V4L2_MEMORY_MMAP,
    V4L2_QUANTIZATION_FULL_RANGE, V4l2Buffer, V4l2Capability, V4l2Control, V4l2Format,
    V4l2RequestBuffers, V4l2StreamParm, VIDIOC_DQBUF, VIDIOC_G_CTRL, VIDIOC_QBUF, VIDIOC_QUERYBUF,
    VIDIOC_QUERYCAP, VIDIOC_REQBUFS, VIDIOC_S_CTRL, VIDIOC_S_FMT, VIDIOC_S_PARM, VIDIOC_STREAMOFF,
    VIDIOC_STREAMON, WakeupPipe, ioctl_mut, ioctl_ref, open_video_device, zeroed_struct,
};
use crate::error::{CameraError, CameraErrorKind};
use crate::frame::{ColorRange, Frame, PixelFormat, PixelFormatKind, Plane};
use crate::linux::provider::{LinuxCaptureStream, LinuxStreamCallbacks, LinuxStreamRequest};
use crate::types::{CameraFormat, ExposureMode, FocusMode, TorchMode};

const MMAP_BUFFER_COUNT: u32 = 4;

type ReconfigureReply = Arc<(Mutex<Option<Result<(), CameraError>>>, Condvar)>;

enum StreamCommand {
    Reconfigure {
        format: CameraFormat,
        fps: f64,
        reply: ReconfigureReply,
    },
    SetPreferredPixelFormat(Option<PixelFormatKind>),
}

#[derive(Default)]
struct CommandQueue {
    closed: bool,
    pending: Vec<StreamCommand>,
}

struct ActivePipeline {
    mode: SelectedV4l2Mode,
    frame_layout: V4l2FrameLayout,
    buffers: Vec<MappedBuffer>,
    streaming: bool,
}

impl ActivePipeline {
    fn start(fd: RawFd, mode: SelectedV4l2Mode) -> Result<Self, CameraError> {
        let mut fmt: V4l2Format = zeroed_struct();
        fmt.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        fmt.fmt.pix.width = mode.width;
        fmt.fmt.pix.height = mode.height;
        fmt.fmt.pix.pixelformat = mode.fourcc;
        fmt.fmt.pix.field = V4L2_FIELD_ANY;
        ioctl_mut(fd, VIDIOC_S_FMT, &mut fmt)
            .map_err(|err| io_error_to_camera(err, "set V4L2 capture format"))?;

        // SAFETY: `fmt.type_` is `V4L2_BUF_TYPE_VIDEO_CAPTURE`.
        let pix = unsafe { fmt.fmt.pix };
        let Some(layout) = V4l2PixelLayout::from_fourcc(pix.pixelformat) else {
            return Err(CameraError::new(
                CameraErrorKind::Io,
                format!(
                    "V4L2 driver negotiated unsupported pixel format 0x{:08x}",
                    pix.pixelformat
                ),
            ));
        };
        if pix.width != mode.width || pix.height != mode.height {
            return Err(CameraError::new(
                CameraErrorKind::InvalidArgument,
                format!(
                    "V4L2 driver negotiated {}x{} instead of requested {}x{}",
                    pix.width, pix.height, mode.width, mode.height
                ),
            ));
        }
        let color_range = if pix.quantization == V4L2_QUANTIZATION_FULL_RANGE {
            ColorRange::Full
        } else {
            ColorRange::Limited
        };

        let (num, den) = fps_to_frame_interval(mode.fps);
        let mut parm: V4l2StreamParm = zeroed_struct();
        parm.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        parm.parm.capture.timeperframe.numerator = num;
        parm.parm.capture.timeperframe.denominator = den;
        let _ = ioctl_mut(fd, VIDIOC_S_PARM, &mut parm);

        let mut req: V4l2RequestBuffers = zeroed_struct();
        req.count = MMAP_BUFFER_COUNT;
        req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        req.memory = V4L2_MEMORY_MMAP;
        ioctl_mut(fd, VIDIOC_REQBUFS, &mut req)
            .map_err(|err| io_error_to_camera(err, "request V4L2 capture buffers"))?;
        if req.count == 0 {
            return Err(CameraError::new(
                CameraErrorKind::Io,
                "V4L2 driver allocated zero capture buffers",
            ));
        }

        let mut buffers = Vec::with_capacity(req.count as usize);
        for index in 0..req.count {
            let mut buf: V4l2Buffer = zeroed_struct();
            buf.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            buf.memory = V4L2_MEMORY_MMAP;
            buf.index = index;
            if let Err(err) = ioctl_mut(fd, VIDIOC_QUERYBUF, &mut buf) {
                release_buffers(fd, &mut buffers, false);
                return Err(io_error_to_camera(err, "query V4L2 capture buffer"));
            }
            // SAFETY: `buf.memory` is `V4L2_MEMORY_MMAP`.
            let offset = unsafe { buf.m.offset };
            let mapped = match MappedBuffer::map(fd, buf.length as usize, offset) {
                Ok(mapped) => mapped,
                Err(err) => {
                    release_buffers(fd, &mut buffers, false);
                    return Err(io_error_to_camera(err, "mmap V4L2 capture buffer"));
                }
            };
            buffers.push(mapped);
        }

        for index in 0..buffers.len() {
            let mut buf: V4l2Buffer = zeroed_struct();
            buf.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            buf.memory = V4L2_MEMORY_MMAP;
            buf.index = index as u32;
            if let Err(err) = ioctl_mut(fd, VIDIOC_QBUF, &mut buf) {
                release_buffers(fd, &mut buffers, false);
                return Err(io_error_to_camera(err, "queue V4L2 capture buffer"));
            }
        }

        let stream_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if let Err(err) = ioctl_ref(fd, VIDIOC_STREAMON, &stream_type) {
            release_buffers(fd, &mut buffers, false);
            return Err(io_error_to_camera(err, "start V4L2 capture stream"));
        }

        Ok(Self {
            mode,
            frame_layout: V4l2FrameLayout {
                layout,
                width: pix.width,
                height: pix.height,
                bytes_per_line: pix.bytesperline as usize,
                color_range,
            },
            buffers,
            streaming: true,
        })
    }

    fn teardown(&mut self, fd: RawFd) {
        release_buffers(fd, &mut self.buffers, self.streaming);
        self.streaming = false;
    }
}

fn release_buffers(fd: RawFd, buffers: &mut Vec<MappedBuffer>, streaming: bool) {
    if streaming {
        let stream_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        let _ = ioctl_ref(fd, VIDIOC_STREAMOFF, &stream_type);
    }
    buffers.clear();
    let mut req: V4l2RequestBuffers = zeroed_struct();
    req.count = 0;
    req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    let _ = ioctl_mut(fd, VIDIOC_REQBUFS, &mut req);
}

pub(crate) struct V4l2Stream {
    fd: Arc<OwnedFd>,
    controls: V4l2ControlCaps,
    stop: Arc<AtomicBool>,
    wakeup: Arc<WakeupPipe>,
    commands: Arc<Mutex<CommandQueue>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl V4l2Stream {
    pub(crate) fn open(
        discovered: &DiscoveredV4l2Device,
        request: LinuxStreamRequest,
        callbacks: LinuxStreamCallbacks,
        on_unplugged: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, CameraError> {
        let selected = select_v4l2_mode(
            &discovered.raw_modes,
            request.format,
            request.fps,
            request.preferred_pixel_format,
        )
        .ok_or_else(|| {
            CameraError::new(
                CameraErrorKind::InvalidArgument,
                format!(
                    "no V4L2 capture mode matches {}x{} at {} fps",
                    request.format.width, request.format.height, request.fps
                ),
            )
        })?;

        let fd = Arc::new(
            open_video_device(&discovered.path)
                .map_err(|err| io_error_to_camera(err, "open V4L2 device"))?,
        );
        let pipeline = ActivePipeline::start(fd.as_raw_fd(), selected)?;
        let wakeup = Arc::new(
            WakeupPipe::new().map_err(|err| io_error_to_camera(err, "create V4L2 wakeup pipe"))?,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let commands = Arc::new(Mutex::new(CommandQueue::default()));

        let thread_fd = fd.clone();
        let thread_stop = stop.clone();
        let thread_wakeup = wakeup.clone();
        let thread_commands = commands.clone();
        let raw_modes = discovered.raw_modes.clone();
        let dev_path = discovered.path.clone();
        let initial_format = request.format;
        let initial_fps = request.fps;
        let initial_preferred = request.preferred_pixel_format;

        let handle = thread::Builder::new()
            .name("nsh-camera-kit-v4l2".to_owned())
            .spawn(move || {
                capture_loop(CaptureLoopArgs {
                    fd: thread_fd,
                    dev_path,
                    raw_modes,
                    current_format: initial_format,
                    current_fps: initial_fps,
                    preferred: initial_preferred,
                    pipeline,
                    stop: thread_stop,
                    wakeup: thread_wakeup,
                    commands: thread_commands,
                    callbacks,
                    on_unplugged,
                });
            })
            .map_err(|err| {
                CameraError::new(
                    CameraErrorKind::Io,
                    format!("failed to spawn V4L2 capture thread: {err}"),
                )
            })?;

        Ok(Self {
            fd,
            controls: discovered.controls.clone(),
            stop,
            wakeup,
            commands,
            thread: Mutex::new(Some(handle)),
        })
    }

    fn set_ctrl(&self, id: u32, value: i32, action: &str) -> Result<i32, CameraError> {
        if self.stop.load(Ordering::Acquire) {
            return Err(CameraError::new(
                CameraErrorKind::Io,
                "V4L2 capture stream has stopped",
            ));
        }
        let mut ctrl = V4l2Control { id, value };
        ioctl_mut(self.fd.as_raw_fd(), VIDIOC_S_CTRL, &mut ctrl)
            .map_err(|err| io_error_to_camera(err, action))?;
        let mut readback = V4l2Control { id, value: 0 };
        if ioctl_mut(self.fd.as_raw_fd(), VIDIOC_G_CTRL, &mut readback).is_ok() {
            Ok(readback.value)
        } else {
            Ok(ctrl.value)
        }
    }
}

impl Drop for V4l2Stream {
    fn drop(&mut self) {
        self.stop();
    }
}

impl LinuxCaptureStream for V4l2Stream {
    fn reconfigure(&self, format: CameraFormat, fps: f64) -> Result<(), CameraError> {
        let reply = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let mut queue = self
                .commands
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.closed || self.stop.load(Ordering::Acquire) {
                return Err(CameraError::new(
                    CameraErrorKind::Io,
                    "V4L2 capture stream has stopped",
                ));
            }
            queue.pending.push(StreamCommand::Reconfigure {
                format,
                fps,
                reply: reply.clone(),
            });
        }
        self.wakeup.wake();
        let mut guard = reply
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while guard.is_none() {
            guard = reply
                .1
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        guard.take().unwrap_or_else(|| {
            Err(CameraError::new(
                CameraErrorKind::Io,
                "V4L2 capture stream stopped before reconfigure completed",
            ))
        })
    }

    fn set_preferred_pixel_format(&self, preferred: Option<PixelFormatKind>) {
        let mut queue = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if queue.closed || self.stop.load(Ordering::Acquire) {
            return;
        }
        queue
            .pending
            .push(StreamCommand::SetPreferredPixelFormat(preferred));
        drop(queue);
        self.wakeup.wake();
    }

    fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError> {
        let Some(spec) = &self.controls.zoom else {
            return Ok(1.0);
        };
        let raw = spec.zoom_to_raw(zoom);
        let applied_raw = self.set_ctrl(V4L2_CID_ZOOM_ABSOLUTE, raw, "set V4L2 zoom")?;
        Ok(spec.raw_to_zoom(applied_raw))
    }

    fn set_torch(&self, mode: TorchMode) -> Result<(), CameraError> {
        if !self.controls.has_torch {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "active V4L2 device does not have a torch",
            ));
        }
        let value = match mode {
            TorchMode::Off => V4L2_FLASH_LED_MODE_NONE,
            TorchMode::On => V4L2_FLASH_LED_MODE_TORCH,
        };
        self.set_ctrl(V4L2_CID_FLASH_LED_MODE, value, "set V4L2 torch")?;
        Ok(())
    }

    fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
        if !self.controls.has_focus_auto {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "active V4L2 device does not support focus mode control",
            ));
        }
        let value = match mode {
            FocusMode::ContinuousAuto => 1,
            FocusMode::Locked => 0,
        };
        self.set_ctrl(V4L2_CID_FOCUS_AUTO, value, "set V4L2 focus mode")?;
        Ok(())
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
        if !self.controls.has_exposure_auto {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "active V4L2 device does not support exposure mode control",
            ));
        }
        match mode {
            ExposureMode::ContinuousAuto => {
                if self
                    .set_ctrl(
                        V4L2_CID_EXPOSURE_AUTO,
                        V4L2_EXPOSURE_APERTURE_PRIORITY,
                        "set V4L2 auto exposure",
                    )
                    .is_err()
                {
                    self.set_ctrl(
                        V4L2_CID_EXPOSURE_AUTO,
                        V4L2_EXPOSURE_AUTO,
                        "set V4L2 auto exposure",
                    )?;
                }
            }
            ExposureMode::Locked => {
                self.set_ctrl(
                    V4L2_CID_EXPOSURE_AUTO,
                    V4L2_EXPOSURE_MANUAL,
                    "lock V4L2 exposure",
                )?;
            }
        }
        Ok(())
    }

    fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError> {
        let Some(spec) = &self.controls.exposure_bias else {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "active V4L2 device does not support exposure bias",
            ));
        };
        let (raw, expected_ev) = spec.ev_to_raw(ev);
        let applied_raw =
            self.set_ctrl(V4L2_CID_AUTO_EXPOSURE_BIAS, raw, "set V4L2 exposure bias")?;
        Ok(spec.raw_to_ev(applied_raw).unwrap_or(expected_ev))
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wakeup.wake();
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = thread
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

struct CaptureLoopArgs {
    fd: Arc<OwnedFd>,
    dev_path: PathBuf,
    raw_modes: Vec<RawV4l2Mode>,
    current_format: CameraFormat,
    current_fps: f64,
    preferred: Option<PixelFormatKind>,
    pipeline: ActivePipeline,
    stop: Arc<AtomicBool>,
    wakeup: Arc<WakeupPipe>,
    commands: Arc<Mutex<CommandQueue>>,
    callbacks: LinuxStreamCallbacks,
    on_unplugged: Arc<dyn Fn() + Send + Sync>,
}

impl CaptureLoopArgs {
    fn probe_poll_error(&self, fd: RawFd) -> io::Error {
        let mut cap: V4l2Capability = zeroed_struct();
        if let Err(err) = ioctl_mut(fd, VIDIOC_QUERYCAP, &mut cap) {
            return err;
        }
        if !self.dev_path.exists() {
            io::Error::from_raw_os_error(libc::ENODEV)
        } else {
            io::Error::from_raw_os_error(libc::EIO)
        }
    }

    fn failure_error(&self, error: io::Error) -> CameraError {
        let raw = error.raw_os_error().unwrap_or(libc::EIO);
        let kind = if !self.dev_path.exists() {
            CameraErrorKind::DeviceNotFound
        } else {
            map_v4l2_errno(raw)
        };
        CameraError::new(
            kind,
            format!(
                "V4L2 capture stream error on {}: {error}",
                self.dev_path.display()
            ),
        )
    }

    fn report_failure(&self, camera_error: CameraError) {
        let unplugged = camera_error.kind() == CameraErrorKind::DeviceNotFound;
        (self.callbacks.on_error)(camera_error);
        if unplugged {
            (self.on_unplugged)();
        }
    }
}

struct CaptureLoopShutdown {
    stop: Arc<AtomicBool>,
    commands: Arc<Mutex<CommandQueue>>,
}

impl Drop for CaptureLoopShutdown {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        close_and_drain_pending_commands(&self.commands, stopped_stream_error());
    }
}

fn capture_loop(mut args: CaptureLoopArgs) {
    let _shutdown = CaptureLoopShutdown {
        stop: args.stop.clone(),
        commands: args.commands.clone(),
    };
    let mut mjpeg_scratch = Vec::new();
    let fd = args.fd.as_raw_fd();
    let mut failure: Option<io::Error> = None;

    while !args.stop.load(Ordering::Acquire) {
        if !process_commands(&mut args, fd) {
            break;
        }
        let mut fds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: args.wakeup.read_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to 2 valid `pollfd` entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 500) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            failure = Some(err);
            break;
        }
        if (fds[1].revents & libc::POLLIN) != 0 {
            args.wakeup.drain();
            if args.stop.load(Ordering::Acquire) {
                break;
            }
            if !process_commands(&mut args, fd) {
                break;
            }
        }
        if (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            failure = Some(args.probe_poll_error(fd));
            break;
        }
        if rc == 0 || (fds[0].revents & libc::POLLIN) == 0 {
            if !args.dev_path.exists() {
                failure = Some(io::Error::from_raw_os_error(libc::ENODEV));
                break;
            }
            continue;
        }

        let mut buf: V4l2Buffer = zeroed_struct();
        buf.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        buf.memory = V4L2_MEMORY_MMAP;
        match ioctl_mut(fd, VIDIOC_DQBUF, &mut buf) {
            Ok(()) => {
                let index = buf.index as usize;
                let timestamp = timeval_to_duration(buf.timestamp);
                if let Some(mapped) = args.pipeline.buffers.get(index) {
                    let bytes = mapped.as_slice(buf.bytesused as usize);
                    deliver_buffer(
                        &args.pipeline,
                        bytes,
                        timestamp,
                        &mut mjpeg_scratch,
                        &args.callbacks,
                    );
                }
                if let Err(err) = ioctl_mut(fd, VIDIOC_QBUF, &mut buf) {
                    failure = Some(err);
                    break;
                }
            }
            Err(err) if err.raw_os_error() == Some(libc::EAGAIN) => {}
            Err(err) => {
                failure = Some(err);
                break;
            }
        }
    }

    args.pipeline.teardown(fd);
    args.stop.store(true, Ordering::Release);
    if let Some(err) = failure {
        let camera_error = args.failure_error(err);
        args.report_failure(camera_error.clone());
        close_and_drain_pending_commands(&args.commands, camera_error);
    } else {
        close_and_drain_pending_commands(&args.commands, stopped_stream_error());
    }
}

fn process_commands(args: &mut CaptureLoopArgs, fd: RawFd) -> bool {
    let pending: Vec<StreamCommand> = {
        let mut guard = args
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut guard.pending)
    };
    for command in pending {
        match command {
            StreamCommand::Reconfigure { format, fps, reply } => {
                let result = apply_reconfigure(args, fd, format, fps, args.preferred);
                if result.is_ok() {
                    args.current_format = format;
                    args.current_fps = fps;
                }
                let mut slot = reply
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *slot = Some(result);
                reply.1.notify_all();
            }
            StreamCommand::SetPreferredPixelFormat(preferred) => {
                if args.preferred != preferred {
                    args.preferred = preferred;
                    if let Some(next_mode) = select_v4l2_mode(
                        &args.raw_modes,
                        args.current_format,
                        args.current_fps,
                        preferred,
                    ) && next_mode.fourcc != args.pipeline.mode.fourcc
                    {
                        let _ = apply_reconfigure(
                            args,
                            fd,
                            args.current_format,
                            args.current_fps,
                            preferred,
                        );
                    }
                }
            }
        }
    }
    !args.stop.load(Ordering::Acquire)
}

fn apply_reconfigure(
    args: &mut CaptureLoopArgs,
    fd: RawFd,
    format: CameraFormat,
    fps: f64,
    preferred: Option<PixelFormatKind>,
) -> Result<(), CameraError> {
    let next_mode = select_v4l2_mode(&args.raw_modes, format, fps, preferred).ok_or_else(|| {
        CameraError::new(
            CameraErrorKind::InvalidArgument,
            format!(
                "no V4L2 capture mode matches {}x{} at {} fps",
                format.width, format.height, fps
            ),
        )
    })?;
    args.pipeline.teardown(fd);
    match ActivePipeline::start(fd, next_mode) {
        Ok(pipeline) => {
            args.pipeline = pipeline;
            Ok(())
        }
        Err(error) => {
            if let Ok(restored) = ActivePipeline::start(fd, args.pipeline.mode) {
                args.pipeline = restored;
            }
            Err(error)
        }
    }
}

fn stopped_stream_error() -> CameraError {
    CameraError::new(CameraErrorKind::Io, "V4L2 capture stream stopped")
}

fn close_and_drain_pending_commands(commands: &Mutex<CommandQueue>, reason: CameraError) {
    let pending: Vec<StreamCommand> = {
        let mut guard = commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.closed = true;
        std::mem::take(&mut guard.pending)
    };
    for command in pending {
        if let StreamCommand::Reconfigure { reply, .. } = command {
            let mut slot = reply
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(Err(reason.clone()));
            reply.1.notify_all();
        }
    }
}

fn deliver_buffer(
    pipeline: &ActivePipeline,
    bytes: &[u8],
    timestamp: Duration,
    mjpeg_scratch: &mut Vec<u8>,
    callbacks: &LinuxStreamCallbacks,
) {
    if pipeline.frame_layout.layout == V4l2PixelLayout::Mjpeg {
        if let Some((width, height, stride)) = decode_mjpeg_to_bgra(bytes, mjpeg_scratch)
            && let Some(total) = stride.checked_mul(height as usize)
            && let Some(slice) = mjpeg_scratch.get(..total)
            && let Ok(frame) = Frame::new(
                width,
                height,
                PixelFormat::Bgra(Plane::new(slice, stride, 4)),
            )
        {
            let frame = frame
                .with_color_range(ColorRange::Full)
                .with_timestamp(timestamp);
            (callbacks.on_frame)(&frame);
        }
        return;
    }

    if let Some(frame) = borrow_v4l2_frame(pipeline.frame_layout, timestamp, bytes) {
        (callbacks.on_frame)(&frame);
    }
}

fn io_error_to_camera(error: io::Error, action: &str) -> CameraError {
    let kind = error
        .raw_os_error()
        .map_or(CameraErrorKind::Io, map_v4l2_errno);
    CameraError::new(kind, format!("{action} failed: {error}"))
}

fn timeval_to_duration(tv: libc::timeval) -> Duration {
    if tv.tv_sec < 0 || tv.tv_usec < 0 {
        return Duration::ZERO;
    }
    Duration::new(tv.tv_sec as u64, (tv.tv_usec as u32).saturating_mul(1_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_command_queue_settles_waiting_reconfigure_replies() {
        let commands = Arc::new(Mutex::new(CommandQueue::default()));
        let reply: ReconfigureReply = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let mut queue = commands.lock().unwrap();
            queue.pending.push(StreamCommand::Reconfigure {
                format: CameraFormat::new(640, 480, 15.0, 30.0),
                fps: 30.0,
                reply: reply.clone(),
            });
        }

        let waiter = thread::spawn({
            let reply = reply.clone();
            move || {
                let mut guard = reply.0.lock().unwrap();
                while guard.is_none() {
                    guard = reply.1.wait(guard).unwrap();
                }
                guard.take().unwrap()
            }
        });

        close_and_drain_pending_commands(
            &commands,
            CameraError::new(CameraErrorKind::DeviceNotFound, "unplugged"),
        );
        let result = waiter.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), CameraErrorKind::DeviceNotFound);
        assert!(commands.lock().unwrap().closed);
    }
}
