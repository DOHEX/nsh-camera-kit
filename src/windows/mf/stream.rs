use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer2, IMFAttributes, IMFMediaBuffer, IMFMediaEvent, IMFMediaSource, IMFMediaType,
    IMFSample, IMFSourceReader, IMFSourceReaderCallback, IMFSourceReaderCallback_Impl,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ASYNC_CALLBACK,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF2DBuffer_LockFlags_Read, MFCreateAttributes, MFCreateDeviceSource,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFMediaType_Video,
};
use windows_core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, Ref, implement};

use super::com::{ComGuard, ShutdownSourceGuard, ensure_mf_started, hresult_to_camera_error};
use super::controls::{MfControlCaps, MfControls, probe_controls};
use super::discovery::{DiscoveredMfDevice, enumerate_native_modes, parse_media_type};
use crate::error::{CameraError, CameraErrorKind};
use crate::frame::{ColorRange, PixelFormatKind};
use crate::types::{CameraFormat, ExposureMode, FocusMode, TorchMode};
use crate::windows::mapping::{
    MfFrameLayout, MfPixelLayout, RawMfMode, SelectedMfMode, borrow_mf_frame, flip_bottom_up_into,
    fps_to_ratio, hns_to_duration, map_mf_hresult, pack_u64_pair, select_mf_mode,
};
use crate::windows::provider::{
    WindowsCaptureStream, WindowsStreamCallbacks, WindowsStreamRequest,
};

const FIRST_VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const FLUSH_TIMEOUT: Duration = Duration::from_millis(500);
const STARTUP_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

type Reply<T> = Arc<(Mutex<Option<T>>, Condvar)>;

struct MtaCom<T>(T);

// SAFETY: Instances are created inside a Multithreaded Apartment (MTA) and only accessed from MTA threads.
unsafe impl<T> Send for MtaCom<T> {}
// SAFETY: MTA COM interfaces are free-threaded across MTA threads.
unsafe impl<T> Sync for MtaCom<T> {}

enum WorkerCommand {
    Reconfigure {
        format: CameraFormat,
        fps: f64,
        reply: Reply<Result<(), CameraError>>,
    },
    SetPreferredPixelFormat(Option<PixelFormatKind>),
    SetZoom {
        zoom: f64,
        reply: Reply<Result<f64, CameraError>>,
    },
    SetTorch {
        mode: TorchMode,
        reply: Reply<Result<(), CameraError>>,
    },
    SetTorchLevel {
        level: f64,
        reply: Reply<Result<f64, CameraError>>,
    },
    SetFocusMode {
        mode: FocusMode,
        reply: Reply<Result<(), CameraError>>,
    },
    SetExposureMode {
        mode: ExposureMode,
        reply: Reply<Result<(), CameraError>>,
    },
    SetExposureBias {
        ev: f64,
        reply: Reply<Result<f64, CameraError>>,
    },
    FatalError(CameraError),
    Stop,
}

#[derive(Clone)]
enum StartupProbe {
    Pending,
    Ready,
    Failed(CameraError),
}

struct SharedReaderState {
    reader: Mutex<Option<MtaCom<IMFSourceReader>>>,
    layout: Mutex<MfFrameLayout>,
    scratch: Mutex<Vec<u8>>,
    stopped: AtomicBool,
    flushing: AtomicBool,
    error_reported: AtomicBool,
    flush_signal: (Mutex<bool>, Condvar),
    startup_probe: (Mutex<StartupProbe>, Condvar),
    queue: Arc<CommandQueue>,
    callbacks: WindowsStreamCallbacks,
}

impl SharedReaderState {
    fn set_layout(&self, layout: MfFrameLayout) {
        *self
            .layout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = layout;
    }

    fn current_layout(&self) -> MfFrameLayout {
        *self
            .layout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn settle_startup_ready(&self) {
        let mut probe = self
            .startup_probe
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*probe, StartupProbe::Pending) {
            *probe = StartupProbe::Ready;
            self.startup_probe.1.notify_all();
        }
    }

    fn signal_fatal_error(&self, error: CameraError) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        {
            let mut probe = self
                .startup_probe
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if matches!(*probe, StartupProbe::Pending) {
                *probe = StartupProbe::Failed(error);
                self.error_reported.store(true, Ordering::Release);
                self.startup_probe.1.notify_all();
                return;
            }
        }
        if self.error_reported.swap(true, Ordering::AcqRel) {
            return;
        }
        self.queue.push(WorkerCommand::FatalError(error));
    }

    fn wait_initial_probe(&self) -> Result<(), CameraError> {
        let mut probe = self
            .startup_probe
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*probe, StartupProbe::Pending) {
            let (next, _) = self
                .startup_probe
                .1
                .wait_timeout(probe, STARTUP_PROBE_TIMEOUT)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            probe = next;
        }
        match &*probe {
            StartupProbe::Failed(err) => Err(err.clone()),
            StartupProbe::Pending => {
                *probe = StartupProbe::Ready;
                Ok(())
            }
            StartupProbe::Ready => Ok(()),
        }
    }

    fn request_next_sample(&self) {
        if self.stopped.load(Ordering::Acquire) || self.flushing.load(Ordering::Acquire) {
            return;
        }
        let reader = self
            .reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|entry| entry.0.clone());
        let Some(reader) = reader else {
            return;
        };
        // SAFETY: Issues an asynchronous `ReadSample` request on the live `IMFSourceReader`.
        let result = unsafe { reader.ReadSample(FIRST_VIDEO_STREAM, 0, None, None, None, None) };
        if let Err(err) = result {
            self.signal_fatal_error(hresult_to_camera_error(
                &err,
                "request next Media Foundation sample",
            ));
        }
    }

    fn flush_and_wait(&self, reader: &IMFSourceReader) {
        self.flushing.store(true, Ordering::Release);
        {
            let mut done = self
                .flush_signal
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *done = false;
        }
        // SAFETY: Cancels any pending asynchronous `ReadSample` calls on the live `IMFSourceReader`.
        let flush_ok = unsafe { reader.Flush(FIRST_VIDEO_STREAM) }.is_ok();
        if flush_ok {
            let mut done = self
                .flush_signal
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*done {
                let (next, timeout) = self
                    .flush_signal
                    .1
                    .wait_timeout(done, FLUSH_TIMEOUT)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                done = next;
                if timeout.timed_out() {
                    break;
                }
            }
        }
    }
}

#[implement(IMFSourceReaderCallback)]
struct ReaderCallback {
    state: Arc<SharedReaderState>,
}

impl IMFSourceReaderCallback_Impl for ReaderCallback_Impl {
    fn OnReadSample(
        &self,
        hrstatus: HRESULT,
        _dwstreamindex: u32,
        dwstreamflags: u32,
        lltimestamp: i64,
        psample: Ref<IMFSample>,
    ) -> windows_core::Result<()> {
        if self.state.stopped.load(Ordering::Acquire) || self.state.flushing.load(Ordering::Acquire)
        {
            return Ok(());
        }

        if hrstatus.is_err() {
            let kind = map_mf_hresult(hrstatus.0);
            self.state.signal_fatal_error(CameraError::new(
                kind,
                format!(
                    "Media Foundation capture failed with HRESULT 0x{:08x}",
                    hrstatus.0 as u32
                ),
            ));
            return Ok(());
        }

        if (dwstreamflags & MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
            self.state.signal_fatal_error(CameraError::new(
                CameraErrorKind::Io,
                "Media Foundation stream signaled an internal capture error",
            ));
            return Ok(());
        }

        if (dwstreamflags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            self.state.signal_fatal_error(CameraError::new(
                CameraErrorKind::DeviceNotFound,
                "Media Foundation capture device ended its stream",
            ));
            return Ok(());
        }

        if (dwstreamflags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            let reader = self
                .state
                .reader
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .map(|entry| entry.0.clone());
            if let Some(reader) = reader
                && let Some(updated) = read_active_layout(&reader)
            {
                self.state.set_layout(updated);
            }
        }

        if let Some(sample) = psample.as_ref() {
            self.state.settle_startup_ready();
            let layout = self.state.current_layout();
            let timestamp = hns_to_duration(lltimestamp);
            deliver_sample(
                sample,
                layout,
                timestamp,
                &self.state.scratch,
                &self.state.callbacks,
            );
        }

        self.state.request_next_sample();
        Ok(())
    }

    fn OnFlush(&self, _dwstreamindex: u32) -> windows_core::Result<()> {
        let mut done = self
            .state
            .flush_signal
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done = true;
        self.state.flush_signal.1.notify_all();
        Ok(())
    }

    fn OnEvent(
        &self,
        _dwstreamindex: u32,
        _pevent: Ref<IMFMediaEvent>,
    ) -> windows_core::Result<()> {
        Ok(())
    }
}

struct CommandQueue {
    items: Mutex<Vec<WorkerCommand>>,
    wake: Condvar,
}

impl CommandQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(Vec::new()),
            wake: Condvar::new(),
        }
    }

    fn push(&self, command: WorkerCommand) {
        self.items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(command);
        self.wake.notify_all();
    }

    fn take_blocking(&self) -> Vec<WorkerCommand> {
        let mut guard = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while guard.is_empty() {
            guard = self
                .wake
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        std::mem::take(&mut *guard)
    }
}

pub(crate) struct MfStream {
    stopped: Arc<AtomicBool>,
    queue: Arc<CommandQueue>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl MfStream {
    pub(crate) fn open(
        discovered: &DiscoveredMfDevice,
        request: WindowsStreamRequest,
        callbacks: WindowsStreamCallbacks,
        on_unplugged: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, CameraError> {
        let startup_reply: Reply<Result<(), CameraError>> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let queue = Arc::new(CommandQueue::new());
        let stopped = Arc::new(AtomicBool::new(false));

        let worker_queue = queue.clone();
        let worker_stopped = stopped.clone();
        let worker_reply = startup_reply.clone();
        let symbolic_link = discovered.symbolic_link.clone();
        let cached_modes = discovered.raw_modes.clone();
        let cached_controls = discovered.controls.clone();

        let thread = thread::Builder::new()
            .name("nsh-camera-kit-mf-capture".to_owned())
            .spawn(move || {
                run_worker(WorkerInit {
                    symbolic_link,
                    cached_modes,
                    cached_controls,
                    request,
                    callbacks,
                    on_unplugged,
                    stopped: worker_stopped,
                    queue: worker_queue,
                    startup_reply: worker_reply,
                });
            })
            .map_err(|err| {
                CameraError::new(
                    CameraErrorKind::Io,
                    format!("failed to spawn Media Foundation capture thread: {err}"),
                )
            })?;

        let start_result = wait_reply(&startup_reply).unwrap_or_else(|| {
            Err(CameraError::new(
                CameraErrorKind::Io,
                "Media Foundation capture thread exited before startup completed",
            ))
        });

        if let Err(err) = start_result {
            stopped.store(true, Ordering::Release);
            queue.push(WorkerCommand::Stop);
            let _ = thread.join();
            return Err(err);
        }

        Ok(Self {
            stopped,
            queue,
            thread: Mutex::new(Some(thread)),
        })
    }

    fn send_command<T>(
        &self,
        make: impl FnOnce(Reply<Result<T, CameraError>>) -> WorkerCommand,
    ) -> Result<T, CameraError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(CameraError::new(
                CameraErrorKind::Io,
                "Media Foundation capture stream has stopped",
            ));
        }
        let reply = Arc::new((Mutex::new(None), Condvar::new()));
        self.queue.push(make(reply.clone()));
        wait_reply(&reply).unwrap_or_else(|| {
            Err(CameraError::new(
                CameraErrorKind::Io,
                "Media Foundation capture stream stopped before completing command",
            ))
        })
    }
}

impl Drop for MfStream {
    fn drop(&mut self) {
        self.stop();
    }
}

impl WindowsCaptureStream for MfStream {
    fn reconfigure(&self, format: CameraFormat, fps: f64) -> Result<(), CameraError> {
        self.send_command(|reply| WorkerCommand::Reconfigure { format, fps, reply })
    }

    fn set_preferred_pixel_format(&self, preferred: Option<PixelFormatKind>) {
        if !self.stopped.load(Ordering::Acquire) {
            self.queue
                .push(WorkerCommand::SetPreferredPixelFormat(preferred));
        }
    }

    fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError> {
        self.send_command(|reply| WorkerCommand::SetZoom { zoom, reply })
    }

    fn set_torch(&self, mode: TorchMode) -> Result<(), CameraError> {
        self.send_command(|reply| WorkerCommand::SetTorch { mode, reply })
    }

    fn set_torch_level(&self, level: f64) -> Result<f64, CameraError> {
        self.send_command(|reply| WorkerCommand::SetTorchLevel { level, reply })
    }

    fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
        self.send_command(|reply| WorkerCommand::SetFocusMode { mode, reply })
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
        self.send_command(|reply| WorkerCommand::SetExposureMode { mode, reply })
    }

    fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError> {
        self.send_command(|reply| WorkerCommand::SetExposureBias { ev, reply })
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.queue.push(WorkerCommand::Stop);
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

struct WorkerInit {
    symbolic_link: String,
    cached_modes: Vec<RawMfMode>,
    cached_controls: MfControlCaps,
    request: WindowsStreamRequest,
    callbacks: WindowsStreamCallbacks,
    on_unplugged: Arc<dyn Fn() + Send + Sync>,
    stopped: Arc<AtomicBool>,
    queue: Arc<CommandQueue>,
    startup_reply: Reply<Result<(), CameraError>>,
}

struct LivePipeline {
    source: IMFMediaSource,
    reader: IMFSourceReader,
    shared: Arc<SharedReaderState>,
    raw_modes: Vec<RawMfMode>,
    controls: MfControlCaps,
    current_format: CameraFormat,
    current_fps: f64,
    preferred: Option<PixelFormatKind>,
    active_mode: SelectedMfMode,
}

fn run_worker(init: WorkerInit) {
    let _com = match ComGuard::enter().and_then(|guard| ensure_mf_started().map(|()| guard)) {
        Ok(guard) => guard,
        Err(err) => {
            resolve_reply(&init.startup_reply, Err(err));
            return;
        }
    };

    let on_unplugged = init.on_unplugged;
    let mut pipeline = match open_live_pipeline(
        &init.symbolic_link,
        &init.cached_modes,
        &init.cached_controls,
        &init.request,
        init.callbacks,
        init.queue.clone(),
    ) {
        Ok(live) => {
            resolve_reply(&init.startup_reply, Ok(()));
            live
        }
        Err(err) => {
            resolve_reply(&init.startup_reply, Err(err));
            return;
        }
    };

    let mut fatal_error: Option<CameraError> = None;

    'worker: loop {
        let commands = init.queue.take_blocking();
        for command in commands {
            match command {
                WorkerCommand::Reconfigure { format, fps, reply } => {
                    let preferred = pipeline.preferred;
                    let result = reconfigure_pipeline(&mut pipeline, format, fps, preferred);
                    resolve_reply(&reply, result);
                }
                WorkerCommand::SetPreferredPixelFormat(preferred) => {
                    if pipeline.preferred != preferred {
                        pipeline.preferred = preferred;
                        let format = pipeline.current_format;
                        let fps = pipeline.current_fps;
                        if let Some(next_mode) =
                            select_mf_mode(&pipeline.raw_modes, format, fps, preferred)
                            && (next_mode.native_index != pipeline.active_mode.native_index
                                || next_mode.output_layout != pipeline.active_mode.output_layout)
                        {
                            let _ = reconfigure_pipeline(&mut pipeline, format, fps, preferred);
                        }
                    }
                }
                WorkerCommand::SetZoom { zoom, reply } => {
                    let result =
                        MfControls::new(&pipeline.source, &pipeline.controls).set_zoom(zoom);
                    resolve_reply(&reply, result);
                }
                WorkerCommand::SetTorch { mode, reply } => {
                    let result =
                        MfControls::new(&pipeline.source, &pipeline.controls).set_torch(mode);
                    resolve_reply(&reply, result);
                }
                WorkerCommand::SetTorchLevel { level, reply } => {
                    let result = MfControls::new(&pipeline.source, &pipeline.controls)
                        .set_torch_level(level);
                    resolve_reply(&reply, result);
                }
                WorkerCommand::SetFocusMode { mode, reply } => {
                    let result =
                        MfControls::new(&pipeline.source, &pipeline.controls).set_focus_mode(mode);
                    resolve_reply(&reply, result);
                }
                WorkerCommand::SetExposureMode { mode, reply } => {
                    let result = MfControls::new(&pipeline.source, &pipeline.controls)
                        .set_exposure_mode(mode);
                    resolve_reply(&reply, result);
                }
                WorkerCommand::SetExposureBias { ev, reply } => {
                    let result =
                        MfControls::new(&pipeline.source, &pipeline.controls).set_exposure_bias(ev);
                    resolve_reply(&reply, result);
                }
                WorkerCommand::FatalError(error) => {
                    fatal_error = Some(error);
                    break 'worker;
                }
                WorkerCommand::Stop => break 'worker,
            }
        }
        if init.stopped.load(Ordering::Acquire) {
            break;
        }
    }

    let on_error_cb = pipeline.shared.callbacks.on_error.clone();
    init.stopped.store(true, Ordering::Release);
    pipeline.shared.stopped.store(true, Ordering::Release);
    pipeline.shared.flush_and_wait(&pipeline.reader);
    *pipeline
        .shared
        .reader
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    {
        let _shutdown = ShutdownSourceGuard::new(&pipeline.source);
    }
    drop(pipeline);
    drain_stopped_commands(&init.queue);

    if let Some(error) = fatal_error {
        let unplugged = error.kind() == CameraErrorKind::DeviceNotFound;
        on_error_cb(error);
        if unplugged {
            on_unplugged();
        }
    }
}

fn open_live_pipeline(
    symbolic_link: &str,
    cached_modes: &[RawMfMode],
    cached_controls: &MfControlCaps,
    request: &WindowsStreamRequest,
    callbacks: WindowsStreamCallbacks,
    queue: Arc<CommandQueue>,
) -> Result<LivePipeline, CameraError> {
    let source = create_device_source(symbolic_link)?;
    let mut shutdown_guard = ShutdownSourceGuard::new(&source);
    let controls = {
        let probed = probe_controls(&source);
        if probed == MfControlCaps::default() {
            cached_controls.clone()
        } else {
            probed
        }
    };

    let shared = Arc::new(SharedReaderState {
        reader: Mutex::new(None),
        layout: Mutex::new(MfFrameLayout {
            layout: MfPixelLayout::Nv12,
            width: request.format.width,
            height: request.format.height,
            stride: 0,
            color_range: ColorRange::Limited,
        }),
        scratch: Mutex::new(Vec::new()),
        stopped: AtomicBool::new(false),
        flushing: AtomicBool::new(false),
        error_reported: AtomicBool::new(false),
        flush_signal: (Mutex::new(false), Condvar::new()),
        startup_probe: (Mutex::new(StartupProbe::Pending), Condvar::new()),
        queue,
        callbacks,
    });

    let callback: IMFSourceReaderCallback = ReaderCallback {
        state: shared.clone(),
    }
    .into();

    let reader = create_async_source_reader(&source, &callback)?;
    let live_modes = enumerate_native_modes(&reader);
    let raw_modes = if live_modes.is_empty() {
        cached_modes.to_vec()
    } else {
        live_modes
    };

    let selected = select_mf_mode(
        &raw_modes,
        request.format,
        request.fps,
        request.preferred_pixel_format,
    )
    .ok_or_else(|| {
        CameraError::new(
            CameraErrorKind::InvalidArgument,
            format!(
                "no Media Foundation capture mode matches {}x{} at {} fps",
                request.format.width, request.format.height, request.fps
            ),
        )
    })?;

    configure_reader_mode(&reader, selected)?;

    let layout = read_active_layout(&reader).unwrap_or(MfFrameLayout {
        layout: selected.output_layout,
        width: selected.width,
        height: selected.height,
        stride: selected.default_stride,
        color_range: selected.color_range,
    });
    shared.set_layout(layout);
    *shared
        .reader
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(MtaCom(reader.clone()));

    // SAFETY: Triggers the first asynchronous `ReadSample` call on the configured `IMFSourceReader`.
    if let Err(err) = unsafe { reader.ReadSample(FIRST_VIDEO_STREAM, 0, None, None, None, None) } {
        *shared
            .reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        return Err(hresult_to_camera_error(
            &err,
            "start Media Foundation capture stream",
        ));
    }

    if let Err(err) = shared.wait_initial_probe() {
        shared.stopped.store(true, Ordering::Release);
        shared.flush_and_wait(&reader);
        *shared
            .reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        return Err(err);
    }

    shutdown_guard.disarm();
    drop(shutdown_guard);
    Ok(LivePipeline {
        source,
        reader,
        shared,
        raw_modes,
        controls,
        current_format: request.format,
        current_fps: request.fps,
        preferred: request.preferred_pixel_format,
        active_mode: selected,
    })
}

fn create_device_source(symbolic_link: &str) -> Result<IMFMediaSource, CameraError> {
    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: Creates an `IMFAttributes` store for opening the capture device by symbolic link.
    unsafe { MFCreateAttributes(&mut attrs, 2) }
        .map_err(|err| hresult_to_camera_error(&err, "create Media Foundation attributes"))?;
    let attrs = attrs.ok_or_else(|| {
        CameraError::new(
            CameraErrorKind::Io,
            "MFCreateAttributes returned null attributes",
        )
    })?;
    let wide_link = HSTRING::from(symbolic_link);
    // SAFETY: Populates video capture source type and symbolic link attributes.
    unsafe {
        attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(|err| hresult_to_camera_error(&err, "set video capture source type"))?;
        attrs
            .SetString(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                PCWSTR::from_raw(wide_link.as_ptr()),
            )
            .map_err(|err| hresult_to_camera_error(&err, "set video capture symbolic link"))?;
        MFCreateDeviceSource(&attrs)
            .map_err(|err| hresult_to_camera_error(&err, "open Media Foundation camera device"))
    }
}

fn create_async_source_reader(
    source: &IMFMediaSource,
    callback: &IMFSourceReaderCallback,
) -> Result<IMFSourceReader, CameraError> {
    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: Creates an `IMFAttributes` store for configuring the asynchronous `IMFSourceReader`.
    unsafe { MFCreateAttributes(&mut attrs, 2) }
        .map_err(|err| hresult_to_camera_error(&err, "create source reader attributes"))?;
    let attrs = attrs.ok_or_else(|| {
        CameraError::new(
            CameraErrorKind::Io,
            "MFCreateAttributes returned null reader attributes",
        )
    })?;
    let callback_unknown: IUnknown = callback
        .cast()
        .map_err(|err| hresult_to_camera_error(&err, "cast IMFSourceReaderCallback to IUnknown"))?;
    // SAFETY: Configures asynchronous callback and Media Foundation video processing on `attrs`, then creates the reader.
    unsafe {
        attrs
            .SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback_unknown)
            .map_err(|err| hresult_to_camera_error(&err, "set async source reader callback"))?;
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|err| hresult_to_camera_error(&err, "enable MF video processing"))?;
        let reader = MFCreateSourceReaderFromMediaSource(source, &attrs).map_err(|err| {
            hresult_to_camera_error(&err, "create Media Foundation source reader")
        })?;
        let _ = reader.SetStreamSelection(ALL_STREAMS, false);
        reader
            .SetStreamSelection(FIRST_VIDEO_STREAM, true)
            .map_err(|err| hresult_to_camera_error(&err, "select video stream on source reader"))?;
        Ok(reader)
    }
}

fn configure_reader_mode(
    reader: &IMFSourceReader,
    selected: SelectedMfMode,
) -> Result<(), CameraError> {
    let (fps_num, fps_den) = fps_to_ratio(selected.fps);
    let packed_fps = pack_u64_pair(fps_num, fps_den);
    // SAFETY: Reads the chosen native media type from the live `IMFSourceReader`.
    let native_type =
        unsafe { reader.GetNativeMediaType(FIRST_VIDEO_STREAM, selected.native_index) }.map_err(
            |err| hresult_to_camera_error(&err, "query native Media Foundation media type"),
        )?;

    if !selected.needs_video_processing {
        if let Ok(tuned) = clone_media_type_with_fps(&native_type, packed_fps) {
            // SAFETY: Attempts to select the native media type with the requested frame rate.
            if unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &tuned) }.is_ok() {
                return Ok(());
            }
        }
        // SAFETY: Falls back to selecting the unmodified native media type directly.
        unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &native_type) }
            .map_err(|err| hresult_to_camera_error(&err, "set native capture media type"))?;
        return Ok(());
    }

    if let Ok(tuned) = clone_media_type_with_fps(&native_type, packed_fps) {
        // SAFETY: Configures the underlying sensor mode with the requested frame rate before decoded output.
        let _ = unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &tuned) };
    } else {
        // SAFETY: Configures the underlying sensor mode before requesting decoded output.
        let _ = unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &native_type) };
    }

    let candidates = [
        selected.output_layout,
        MfPixelLayout::Nv12,
        MfPixelLayout::Yuy2,
        MfPixelLayout::Bgra,
    ];
    let mut last_error = None;
    for layout in candidates {
        let output_type =
            build_output_media_type(layout, selected.width, selected.height, Some(packed_fps))?;
        // SAFETY: Requests decoded uncompressed output at the requested frame rate from `IMFSourceReader`.
        if unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &output_type) }.is_ok() {
            return Ok(());
        }
        let fallback_type = build_output_media_type(layout, selected.width, selected.height, None)?;
        // SAFETY: Retries decoded uncompressed output without explicit frame rate override.
        match unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &fallback_type) } {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_error = Some(hresult_to_camera_error(
                    &err,
                    "set decoded Media Foundation output media type",
                ));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        CameraError::new(
            CameraErrorKind::Io,
            "failed to negotiate uncompressed Media Foundation output type",
        )
    }))
}

fn clone_media_type_with_fps(
    source: &IMFMediaType,
    packed_fps: u64,
) -> windows_core::Result<IMFMediaType> {
    // SAFETY: Creates a fresh `IMFMediaType`, copies all attributes from `source`, and sets `MF_MT_FRAME_RATE`.
    unsafe {
        let cloned = MFCreateMediaType()?;
        source.CopyAllItems(&cloned)?;
        cloned.SetUINT64(&MF_MT_FRAME_RATE, packed_fps)?;
        Ok(cloned)
    }
}

fn build_output_media_type(
    layout: MfPixelLayout,
    width: u32,
    height: u32,
    packed_fps: Option<u64>,
) -> Result<IMFMediaType, CameraError> {
    // SAFETY: Creates and configures a target uncompressed video `IMFMediaType`.
    unsafe {
        let mt = MFCreateMediaType()
            .map_err(|err| hresult_to_camera_error(&err, "create Media Foundation media type"))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| hresult_to_camera_error(&err, "set video major type"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &GUID::from_u128(layout.to_subtype()))
            .map_err(|err| hresult_to_camera_error(&err, "set video subtype"))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(width, height))
            .map_err(|err| hresult_to_camera_error(&err, "set video frame size"))?;
        if let Some(fps) = packed_fps {
            mt.SetUINT64(&MF_MT_FRAME_RATE, fps)
                .map_err(|err| hresult_to_camera_error(&err, "set video frame rate"))?;
        }
        Ok(mt)
    }
}

fn reconfigure_pipeline(
    pipeline: &mut LivePipeline,
    format: CameraFormat,
    fps: f64,
    preferred: Option<PixelFormatKind>,
) -> Result<(), CameraError> {
    let next_mode =
        select_mf_mode(&pipeline.raw_modes, format, fps, preferred).ok_or_else(|| {
            CameraError::new(
                CameraErrorKind::InvalidArgument,
                format!(
                    "no Media Foundation capture mode matches {}x{} at {} fps",
                    format.width, format.height, fps
                ),
            )
        })?;

    pipeline.shared.flush_and_wait(&pipeline.reader);
    let applied = configure_reader_mode(&pipeline.reader, next_mode);
    match applied {
        Ok(()) => {
            pipeline.current_format = format;
            pipeline.current_fps = fps;
            pipeline.active_mode = next_mode;
            if let Some(updated) = read_active_layout(&pipeline.reader) {
                pipeline.shared.set_layout(updated);
            }
            pipeline.shared.flushing.store(false, Ordering::Release);
            pipeline.shared.request_next_sample();
            Ok(())
        }
        Err(err) => {
            let _ = configure_reader_mode(&pipeline.reader, pipeline.active_mode);
            if let Some(restored) = read_active_layout(&pipeline.reader) {
                pipeline.shared.set_layout(restored);
            }
            pipeline.shared.flushing.store(false, Ordering::Release);
            pipeline.shared.request_next_sample();
            Err(err)
        }
    }
}

fn read_active_layout(reader: &IMFSourceReader) -> Option<MfFrameLayout> {
    // SAFETY: Queries the active media type on the live `IMFSourceReader`.
    let mt = unsafe { reader.GetCurrentMediaType(FIRST_VIDEO_STREAM) }.ok()?;
    let mode = parse_media_type(&mt, 0)?;
    let layout = MfPixelLayout::from_subtype(mode.subtype)?;
    Some(MfFrameLayout {
        layout,
        width: mode.width,
        height: mode.height,
        stride: mode.default_stride,
        color_range: mode.color_range,
    })
}

fn deliver_sample(
    sample: &IMFSample,
    layout: MfFrameLayout,
    timestamp: Duration,
    scratch: &Mutex<Vec<u8>>,
    callbacks: &WindowsStreamCallbacks,
) {
    // SAFETY: Inspects buffer count and obtains a single contiguous `IMFMediaBuffer` from the live `IMFSample`.
    let buffer: IMFMediaBuffer = match unsafe { sample.GetBufferCount() } {
        Ok(1) => match unsafe { sample.GetBufferByIndex(0) } {
            Ok(buf) => buf,
            Err(_) => return,
        },
        Ok(n) if n > 1 => match unsafe { sample.ConvertToContiguousBuffer() } {
            Ok(buf) => buf,
            Err(_) => return,
        },
        _ => return,
    };

    if let Ok(buf2d2) = buffer.cast::<IMF2DBuffer2>() {
        let mut scanline0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        let mut buf_start = std::ptr::null_mut();
        let mut buf_len = 0u32;
        // SAFETY: Locks the 2D buffer for reading and unlocks via `Unlock2D2Guard` before returning.
        if unsafe {
            buf2d2.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scanline0,
                &mut pitch,
                &mut buf_start,
                &mut buf_len,
            )
        }
        .is_ok()
        {
            struct Unlock2D2Guard<'a>(&'a IMF2DBuffer2);
            impl Drop for Unlock2D2Guard<'_> {
                fn drop(&mut self) {
                    // SAFETY: Balances `Lock2DSize` on the live `IMF2DBuffer2`.
                    unsafe {
                        let _ = self.0.Unlock2D();
                    }
                }
            }
            let _unlock = Unlock2D2Guard(&buf2d2);
            if !buf_start.is_null() && buf_len > 0 {
                let start_addr = buf_start as usize;
                let end_addr = start_addr.saturating_add(buf_len as usize);
                if pitch >= 0 && !scanline0.is_null() {
                    let scan_addr = scanline0 as usize;
                    if scan_addr >= start_addr && scan_addr < end_addr {
                        let avail = end_addr - scan_addr;
                        // SAFETY: `scanline0..scanline0+avail` lies strictly inside the locked `IMF2DBuffer2` memory range.
                        let slice = unsafe { std::slice::from_raw_parts(scanline0, avail) };
                        lend_locked_slice(
                            MfFrameLayout {
                                stride: pitch,
                                ..layout
                            },
                            timestamp,
                            slice,
                            scratch,
                            callbacks,
                        );
                    }
                } else {
                    // SAFETY: `buf_start..buf_start+buf_len` is the full locked `IMF2DBuffer2` memory range.
                    let slice = unsafe { std::slice::from_raw_parts(buf_start, buf_len as usize) };
                    lend_locked_slice(
                        MfFrameLayout {
                            stride: pitch,
                            ..layout
                        },
                        timestamp,
                        slice,
                        scratch,
                        callbacks,
                    );
                }
            }
            return;
        }
    }

    let mut data_ptr = std::ptr::null_mut();
    let mut current_len = 0u32;
    // SAFETY: Locks the contiguous `IMFMediaBuffer` and unlocks via `Unlock1DGuard`.
    if unsafe { buffer.Lock(&mut data_ptr, None, Some(&mut current_len)) }.is_ok() {
        struct Unlock1DGuard<'a>(&'a IMFMediaBuffer);
        impl Drop for Unlock1DGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: Balances `Lock` on the live `IMFMediaBuffer`.
                unsafe {
                    let _ = self.0.Unlock();
                }
            }
        }
        let _unlock = Unlock1DGuard(&buffer);
        if !data_ptr.is_null() && current_len > 0 {
            // SAFETY: `data_ptr` is valid for `current_len` bytes while `IMFMediaBuffer` is locked.
            let slice = unsafe { std::slice::from_raw_parts(data_ptr, current_len as usize) };
            lend_locked_slice(layout, timestamp, slice, scratch, callbacks);
        }
    }
}

fn lend_locked_slice(
    layout: MfFrameLayout,
    timestamp: Duration,
    bytes: &[u8],
    scratch: &Mutex<Vec<u8>>,
    callbacks: &WindowsStreamCallbacks,
) {
    if layout.stride < 0 {
        let mut guard = scratch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(positive_stride) = flip_bottom_up_into(layout, bytes, &mut guard)
            && let Some(frame) = borrow_mf_frame(
                MfFrameLayout {
                    stride: positive_stride as i32,
                    ..layout
                },
                timestamp,
                &guard,
            )
        {
            (callbacks.on_frame)(&frame);
        }
        return;
    }

    if let Some(frame) = borrow_mf_frame(layout, timestamp, bytes) {
        (callbacks.on_frame)(&frame);
    }
}

fn resolve_reply<T>(reply: &Reply<T>, value: T) {
    let mut slot = reply
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(value);
    reply.1.notify_all();
}

fn wait_reply<T>(reply: &Reply<T>) -> Option<T> {
    let mut slot = reply
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while slot.is_none() {
        slot = reply
            .1
            .wait(slot)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    slot.take()
}

fn drain_stopped_commands(queue: &CommandQueue) {
    let pending = {
        let mut guard = queue
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    };
    let err = || {
        CameraError::new(
            CameraErrorKind::Io,
            "Media Foundation capture stream stopped",
        )
    };
    for command in pending {
        match command {
            WorkerCommand::Reconfigure { reply, .. } => resolve_reply(&reply, Err(err())),
            WorkerCommand::SetZoom { reply, .. } => resolve_reply(&reply, Err(err())),
            WorkerCommand::SetTorch { reply, .. } => resolve_reply(&reply, Err(err())),
            WorkerCommand::SetTorchLevel { reply, .. } => resolve_reply(&reply, Err(err())),
            WorkerCommand::SetFocusMode { reply, .. } => resolve_reply(&reply, Err(err())),
            WorkerCommand::SetExposureMode { reply, .. } => resolve_reply(&reply, Err(err())),
            WorkerCommand::SetExposureBias { reply, .. } => resolve_reply(&reply, Err(err())),
            WorkerCommand::SetPreferredPixelFormat(_)
            | WorkerCommand::FatalError(_)
            | WorkerCommand::Stop => {}
        }
    }
}
