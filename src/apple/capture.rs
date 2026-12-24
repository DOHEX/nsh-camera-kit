use std::ffi::c_float;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::sel;
#[cfg(target_os = "ios")]
use objc2_av_foundation::AVCaptureSessionInterruptionReasonKey;
use objc2_av_foundation::{
    AVCaptureDevice, AVCaptureDeviceFormat, AVCaptureDeviceInput, AVCaptureExposureMode,
    AVCaptureFocusMode, AVCaptureSession, AVCaptureSessionErrorKey,
    AVCaptureSessionInterruptionEndedNotification, AVCaptureSessionRuntimeErrorNotification,
    AVCaptureSessionWasInterruptedNotification, AVCaptureTorchMode, AVCaptureVideoDataOutput,
    AVCaptureVideoStabilizationMode, AVMediaTypeVideo,
};
use objc2_core_foundation::{CFString, CGPoint};
use objc2_core_media::CMTime;
use objc2_core_video::kCVPixelBufferPixelFormatTypeKey;
use objc2_foundation::{
    NSDictionary, NSError, NSNotification, NSNotificationCenter, NSNumber, NSString,
};

#[cfg(target_os = "ios")]
use super::discovery::device_facing;
use super::discovery::{
    device_exposure_bias_range, device_zoom_bounds, find_device_by_id, read_raw_formats,
    supported_stabilization_modes,
};
use super::frames::{
    FrameBridge, SampleBufferDelegate, encode_pixel_format_preference, rotation_from_u8,
    rotation_to_u8,
};
use super::mapping::{
    ApplePlatformPolicy, TorchLevelCommand, choose_output_fourcc, fps_to_frame_duration,
    map_av_error_kind, map_interruption_reason, resolve_stabilization, resolve_torch_level,
    select_raw_format,
};
#[cfg(target_os = "ios")]
use super::mapping::{frame_rotation_for_preview_angle, ios_video_rotation_angle};
#[cfg(target_os = "ios")]
use super::preview_registry::SendDevice;
use super::preview_registry::{self, PreviewBinding, SendSession};
use super::worker::Worker;
#[cfg(target_os = "ios")]
use crate::backend::BackendSubscription;
use crate::backend::{
    AttachedPreviews, BackendFuture, BackendSessionEvent, CaptureHandle, CaptureStartRequest,
    FrameSink, PreferredPixelFormat, PreviewViewId, SessionEventObserver,
};
use crate::error::{CameraError, CameraErrorKind};
use crate::frame::{PixelFormatKind, Rotation};
#[cfg(target_os = "ios")]
use crate::types::CameraFacing;
use crate::types::{
    CameraFormat, ExposureMode, FocusMode, InterruptionReason, NormalizedPoint, StabilizationMode,
    TorchMode,
};

const STOP_TIMEOUT: Duration = Duration::from_secs(3);

static NEXT_CAPTURE_ID: AtomicU64 = AtomicU64::new(1);

struct SessionHardware {
    session: Retained<AVCaptureSession>,
    device: Retained<AVCaptureDevice>,
    input: Retained<AVCaptureDeviceInput>,
    output: Retained<AVCaptureVideoDataOutput>,
    delegate: Retained<SampleBufferDelegate>,
    _sample_queue: DispatchRetained<DispatchQueue>,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    #[cfg(target_os = "ios")]
    facing: CameraFacing,
    #[cfg(target_os = "ios")]
    _orientation_subscription: BackendSubscription,
}

// SAFETY: `SessionHardware` is only accessed while serialized by `CaptureState`'s mutex on the capture worker thread.
unsafe impl Send for SessionHardware {}

struct CaptureState {
    hardware: Option<SessionHardware>,
    stopped: bool,
    effective_stabilization: StabilizationMode,
    last_interruption_reason: InterruptionReason,
    pending_interruption: Option<InterruptionReason>,
}

impl CaptureState {
    fn active_hardware(&self) -> Result<&SessionHardware, CameraError> {
        if self.stopped {
            return Err(CameraError::new(
                CameraErrorKind::Io,
                "camera capture has stopped",
            ));
        }
        self.hardware.as_ref().ok_or_else(|| {
            CameraError::new(
                CameraErrorKind::Io,
                "camera capture has no active hardware device",
            )
        })
    }
}

struct CaptureShared {
    id: u64,
    worker: Worker,
    observer: SessionEventObserver,
    previews: Arc<AttachedPreviews>,
    preferred_pixel_format: Arc<PreferredPixelFormat>,
    paused: Arc<AtomicBool>,
    rotation: Arc<AtomicU8>,
    #[cfg(target_os = "ios")]
    output_rotation_bits: AtomicU64,
    applied_preference: Arc<AtomicU8>,
    configured_fourcc: Arc<AtomicU32>,
    state: Mutex<CaptureState>,
}

pub(crate) struct AppleCapture {
    shared: Arc<CaptureShared>,
}

impl AppleCapture {
    pub(crate) fn start(
        policy: ApplePlatformPolicy,
        request: CaptureStartRequest,
        observer: SessionEventObserver,
        frames: FrameSink,
    ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
        let worker = match Worker::spawn("nsh-camera-kit-apple") {
            Ok(worker) => worker,
            Err(error) => return Box::pin(std::future::ready(Err(error))),
        };
        let initial_preference = encode_pixel_format_preference(request.pixel_format.get());
        let shared = Arc::new(CaptureShared {
            id: NEXT_CAPTURE_ID.fetch_add(1, Ordering::Relaxed),
            worker,
            observer,
            previews: request.previews.clone(),
            preferred_pixel_format: request.pixel_format.clone(),
            paused: Arc::new(AtomicBool::new(false)),
            rotation: Arc::new(AtomicU8::new(rotation_to_u8(Rotation::Upright))),
            #[cfg(target_os = "ios")]
            output_rotation_bits: AtomicU64::new(0.0_f64.to_bits()),
            applied_preference: Arc::new(AtomicU8::new(initial_preference)),
            configured_fourcc: Arc::new(AtomicU32::new(0)),
            state: Mutex::new(CaptureState {
                hardware: None,
                stopped: false,
                effective_stabilization: StabilizationMode::Off,
                last_interruption_reason: InterruptionReason::Unknown,
                pending_interruption: None,
            }),
        });
        let opening = shared.clone();
        let handle = Arc::new(Self {
            shared: shared.clone(),
        });
        shared.worker.run(move || {
            opening.open(policy, request, frames)?;
            Ok(handle as Arc<dyn CaptureHandle>)
        })
    }
}

impl CaptureShared {
    fn lock(&self) -> MutexGuard<'_, CaptureState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(target_os = "ios")]
    fn update_preview_angle(&self, preview_angle_degrees: f64) {
        let output_rotation = f64::from_bits(self.output_rotation_bits.load(Ordering::Acquire));
        let next = frame_rotation_for_preview_angle(preview_angle_degrees, output_rotation);
        let encoded = rotation_to_u8(next);
        if self.rotation.swap(encoded, Ordering::AcqRel) != encoded {
            (self.observer)(BackendSessionEvent::RotationChanged(next));
        }
    }

    fn open(
        self: &Arc<Self>,
        policy: ApplePlatformPolicy,
        request: CaptureStartRequest,
        frames: FrameSink,
    ) -> Result<(), CameraError> {
        #[cfg(not(target_os = "ios"))]
        let _ = policy;
        let device = find_device_by_id(&request.device_id).ok_or_else(|| {
            CameraError::new(
                CameraErrorKind::DeviceNotFound,
                format!("camera device `{}` was not found", request.device_id),
            )
        })?;
        // SAFETY: `device` is a live retained `AVCaptureDevice`.
        if !unsafe { device.isConnected() } {
            return Err(CameraError::new(
                CameraErrorKind::DeviceNotFound,
                format!("camera device `{}` is disconnected", request.device_id),
            ));
        }
        // SAFETY: `device` is a live retained `AVCaptureDevice`.
        let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }
            .map_err(|error| map_ns_error(&error, "create camera input"))?;

        // SAFETY: `AVCaptureSession::new` allocates and initializes a new capture session.
        let session = unsafe { AVCaptureSession::new() };
        // SAFETY: `AVCaptureVideoDataOutput::new` allocates and initializes a new video output.
        let output = unsafe { AVCaptureVideoDataOutput::new() };
        // SAFETY: `output` is a live retained `AVCaptureVideoDataOutput`.
        unsafe { output.setAlwaysDiscardsLateVideoFrames(true) };

        let fourcc = configure_output_pixel_format(&output, request.pixel_format.get());
        self.configured_fourcc.store(fourcc, Ordering::Release);

        let sample_queue =
            DispatchQueue::new("nsh-camera-kit.sample-queue", DispatchQueueAttr::SERIAL);
        let weak_self = Arc::downgrade(self);
        let bridge = Arc::new(FrameBridge {
            sink: frames,
            paused: self.paused.clone(),
            rotation: self.rotation.clone(),
            preferred_pixel_format: self.preferred_pixel_format.clone(),
            applied_preference: self.applied_preference.clone(),
            on_pixel_format_changed: Arc::new(move |preferred| {
                if let Some(capture) = weak_self.upgrade() {
                    let updating = capture.clone();
                    capture
                        .worker
                        .post(move || updating.update_pixel_format(preferred));
                }
            }),
        });
        let delegate = SampleBufferDelegate::new(bridge);
        let delegate_proto = ProtocolObject::from_ref(&*delegate);
        // SAFETY: `delegate` is retained inside `SessionHardware` until detached before teardown; `sample_queue` is a valid serial queue.
        unsafe { output.setSampleBufferDelegate_queue(Some(delegate_proto), Some(&sample_queue)) };

        // SAFETY: `session` is live and `beginConfiguration` is paired with `commitConfiguration` below.
        unsafe { session.beginConfiguration() };
        let configure_result = (|| -> Result<StabilizationMode, CameraError> {
            // SAFETY: `session` and `input` are live retained AVFoundation objects.
            if !unsafe { session.canAddInput(&input) } {
                return Err(CameraError::new(
                    CameraErrorKind::Io,
                    "AVCaptureSession rejected the camera device input",
                ));
            }
            // SAFETY: `canAddInput` returned true above while inside `beginConfiguration`.
            unsafe { session.addInput(&input) };

            // SAFETY: `session` and `output` are live retained AVFoundation objects.
            if !unsafe { session.canAddOutput(&output) } {
                return Err(CameraError::new(
                    CameraErrorKind::Io,
                    "AVCaptureSession rejected the video data output",
                ));
            }
            // SAFETY: `canAddOutput` returned true above while inside `beginConfiguration`.
            unsafe { session.addOutput(&output) };

            #[cfg(target_os = "ios")]
            {
                let output_rotation = configure_video_data_connection(&output);
                self.output_rotation_bits
                    .store(output_rotation.to_bits(), Ordering::Release);
            }

            apply_device_format_and_fps(&device, request.format, request.fps)?;
            Ok(apply_stabilization(&device, &output, request.stabilization))
        })();
        // SAFETY: paired with `beginConfiguration` above.
        unsafe { session.commitConfiguration() };

        let effective_stabilization = match configure_result {
            Ok(effective) => effective,
            Err(error) => {
                delegate.detach();
                // SAFETY: `output` is live; passing `None` unregisters the delegate.
                unsafe { output.setSampleBufferDelegate_queue(None, None) };
                return Err(error);
            }
        };

        #[cfg(target_os = "ios")]
        let facing = device_facing(policy, &device);
        #[cfg(target_os = "ios")]
        let output_rotation_degrees =
            f64::from_bits(self.output_rotation_bits.load(Ordering::Acquire));
        #[cfg(target_os = "ios")]
        {
            let initial_interface = crate::ios::orientation::current();
            let initial_rotation = frame_rotation_for_preview_angle(
                f64::from(ios_video_rotation_angle(initial_interface, facing)),
                output_rotation_degrees,
            );
            self.rotation
                .store(rotation_to_u8(initial_rotation), Ordering::Release);
        }
        #[cfg(target_os = "ios")]
        let orientation_subscription = {
            let weak_capture = Arc::downgrade(self);
            crate::ios::orientation::watch(move |next_interface| {
                if let Some(capture) = weak_capture.upgrade() {
                    capture.update_preview_angle(f64::from(ios_video_rotation_angle(
                        next_interface,
                        facing,
                    )));
                }
            })
        };

        let observers = self.install_session_observers(&session);

        // SAFETY: `session` is fully configured and started off the main thread.
        unsafe { session.startRunning() };
        // SAFETY: `session` is a live retained `AVCaptureSession`.
        if !unsafe { session.isRunning() } {
            abort_startup(&session, &output, &delegate, &observers);
            return Err(CameraError::new(
                CameraErrorKind::Io,
                "AVCaptureSession did not enter the running state",
            ));
        }

        let send_session = SendSession::new(session.clone());
        #[cfg(target_os = "ios")]
        let preview_device = SendDevice::new(device.clone());
        {
            let mut state = self.lock();
            if state.stopped {
                drop(state);
                abort_startup(&session, &output, &delegate, &observers);
                return Err(CameraError::new(
                    CameraErrorKind::Io,
                    "camera capture stopped before startup completed",
                ));
            }
            state.effective_stabilization = effective_stabilization;
            state.hardware = Some(SessionHardware {
                session,
                device,
                input,
                output,
                delegate,
                _sample_queue: sample_queue,
                observers,
                #[cfg(target_os = "ios")]
                facing,
                #[cfg(target_os = "ios")]
                _orientation_subscription: orientation_subscription,
            });
        }
        self.sync_previews_with(
            Some(send_session),
            #[cfg(target_os = "ios")]
            Some((preview_device, facing)),
        );
        Ok(())
    }

    fn install_session_observers(
        self: &Arc<Self>,
        session: &AVCaptureSession,
    ) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
        let center = NSNotificationCenter::defaultCenter();
        let session_obj: &AnyObject = session;

        let weak_err = Arc::downgrade(self);
        let error_block = RcBlock::new(move |notification: NonNull<NSNotification>| {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let Some(capture) = weak_err.upgrade() else {
                    return;
                };
                // SAFETY: `notification` is a valid non-null `NSNotification` delivered by `NSNotificationCenter`.
                let notification = unsafe { notification.as_ref() };
                let error = extract_runtime_error(notification);
                (capture.observer)(BackendSessionEvent::Error(error));
            }));
        });

        let weak_int = Arc::downgrade(self);
        let interrupted_block = RcBlock::new(move |notification: NonNull<NSNotification>| {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let Some(capture) = weak_int.upgrade() else {
                    return;
                };
                // SAFETY: `notification` is a valid non-null `NSNotification` delivered by `NSNotificationCenter`.
                let notification = unsafe { notification.as_ref() };
                let reason = extract_interruption_reason(notification);
                let active = {
                    let mut state = capture.lock();
                    state.last_interruption_reason = reason;
                    if state.hardware.is_some() {
                        true
                    } else {
                        state.pending_interruption = Some(reason);
                        false
                    }
                };
                if active {
                    (capture.observer)(BackendSessionEvent::Interrupted { reason });
                }
            }));
        });

        let weak_end = Arc::downgrade(self);
        let ended_block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let Some(capture) = weak_end.upgrade() else {
                    return;
                };
                let (active, reason) = {
                    let mut state = capture.lock();
                    state.pending_interruption = None;
                    (
                        !state.stopped && state.hardware.is_some(),
                        state.last_interruption_reason,
                    )
                };
                if active {
                    let resuming = capture.clone();
                    capture.worker.post(move || {
                        let still_active = {
                            let state = resuming.lock();
                            if state.stopped {
                                false
                            } else if let Some(hardware) = &state.hardware {
                                // SAFETY: `session` is live and `startRunning` executes on the capture worker thread.
                                if !unsafe { hardware.session.isRunning() } {
                                    // SAFETY: `session` is live and `startRunning` executes on the capture worker thread.
                                    unsafe { hardware.session.startRunning() };
                                }
                                true
                            } else {
                                false
                            }
                        };
                        if still_active {
                            (resuming.observer)(BackendSessionEvent::InterruptionEnded { reason });
                        }
                    });
                }
            }));
        });

        // SAFETY: `AVCaptureSessionRuntimeErrorNotification` is a static framework constant and the token is removed on teardown.
        let err_token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(AVCaptureSessionRuntimeErrorNotification),
                Some(session_obj),
                None,
                &error_block,
            )
        };
        // SAFETY: `AVCaptureSessionWasInterruptedNotification` is a static framework constant and the token is removed on teardown.
        let int_token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(AVCaptureSessionWasInterruptedNotification),
                Some(session_obj),
                None,
                &interrupted_block,
            )
        };
        // SAFETY: `AVCaptureSessionInterruptionEndedNotification` is a static framework constant and the token is removed on teardown.
        let end_token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(AVCaptureSessionInterruptionEndedNotification),
                Some(session_obj),
                None,
                &ended_block,
            )
        };
        vec![err_token, int_token, end_token]
    }

    fn sync_previews_with(
        self: &Arc<Self>,
        session: Option<SendSession>,
        #[cfg(target_os = "ios")] device_info: Option<(SendDevice, CameraFacing)>,
    ) {
        let view_ids: Vec<PreviewViewId> = self
            .previews
            .snapshot()
            .into_iter()
            .map(|entry| entry.view_id)
            .collect();
        #[cfg(target_os = "ios")]
        let binding = match (session, device_info) {
            (Some(session), Some((device, facing))) => {
                let weak_capture = Arc::downgrade(self);
                Some(PreviewBinding {
                    session,
                    paused: self.paused.load(Ordering::Acquire),
                    device,
                    facing,
                    on_preview_angle: Arc::new(move |angle| {
                        if let Some(capture) = weak_capture.upgrade() {
                            capture.update_preview_angle(angle);
                        }
                    }),
                })
            }
            _ => None,
        };
        #[cfg(not(target_os = "ios"))]
        let binding = session.map(|session| PreviewBinding {
            session,
            paused: self.paused.load(Ordering::Acquire),
        });
        preview_registry::sync_capture_views(self.id, &view_ids, binding);
    }

    fn sync_previews(self: &Arc<Self>) {
        let (session, device_info) = {
            let state = self.lock();
            if state.stopped {
                (None, None)
            } else {
                let session = state
                    .hardware
                    .as_ref()
                    .map(|hardware| SendSession::new(hardware.session.clone()));
                #[cfg(target_os = "ios")]
                let device_info = state
                    .hardware
                    .as_ref()
                    .map(|hardware| (SendDevice::new(hardware.device.clone()), hardware.facing));
                #[cfg(not(target_os = "ios"))]
                let device_info: Option<()> = None;
                (session, device_info)
            }
        };
        #[cfg(not(target_os = "ios"))]
        let _ = device_info;
        self.sync_previews_with(
            session,
            #[cfg(target_os = "ios")]
            device_info,
        );
    }

    fn update_pixel_format(&self, preferred: Option<PixelFormatKind>) {
        let state = self.lock();
        let Ok(hardware) = state.active_hardware() else {
            return;
        };
        let desired = choose_output_fourcc(preferred, &available_output_fourccs(&hardware.output));
        if self.configured_fourcc.load(Ordering::Acquire) == desired {
            return;
        }
        // SAFETY: `hardware.session` is live and `beginConfiguration` is paired with `commitConfiguration` below.
        unsafe { hardware.session.beginConfiguration() };
        let applied = configure_output_pixel_format(&hardware.output, preferred);
        // SAFETY: paired with `beginConfiguration` above.
        unsafe { hardware.session.commitConfiguration() };
        self.configured_fourcc.store(applied, Ordering::Release);
    }

    fn reconfigure_now(
        &self,
        format: CameraFormat,
        fps: f64,
        stabilization: StabilizationMode,
    ) -> Result<StabilizationMode, CameraError> {
        let mut state = self.lock();
        let hardware = state.active_hardware()?;
        // SAFETY: `hardware.session` is live and `beginConfiguration` is paired with `commitConfiguration` below.
        unsafe { hardware.session.beginConfiguration() };
        let result = apply_device_format_and_fps(&hardware.device, format, fps)
            .map(|()| apply_stabilization(&hardware.device, &hardware.output, stabilization));
        // SAFETY: paired with `beginConfiguration` above.
        unsafe { hardware.session.commitConfiguration() };
        if let Ok(effective) = result {
            state.effective_stabilization = effective;
        }
        result
    }

    fn teardown_hardware(&self) {
        let hardware = {
            let mut state = self.lock();
            state.stopped = true;
            state.hardware.take()
        };
        preview_registry::sync_capture_views(self.id, &[], None);
        if let Some(hardware) = hardware {
            remove_notification_observers(&hardware.observers);
            hardware.delegate.detach();
            // SAFETY: all handles in `hardware` are live and exclusively owned during teardown.
            unsafe {
                hardware.output.setSampleBufferDelegate_queue(None, None);
                hardware.session.stopRunning();
                hardware.session.beginConfiguration();
                hardware.session.removeOutput(&hardware.output);
                hardware.session.removeInput(&hardware.input);
                hardware.session.commitConfiguration();
            }
        }
    }

    fn with_device_locked<T>(
        &self,
        action: impl FnOnce(&AVCaptureDevice) -> Result<T, CameraError>,
    ) -> Result<T, CameraError> {
        let state = self.lock();
        let hardware = state.active_hardware()?;
        with_configuration_lock(
            &hardware.device,
            "lock camera device for configuration",
            action,
        )
    }

    fn set_zoom_now(&self, zoom: f64) -> Result<f64, CameraError> {
        let state = self.lock();
        let hardware = state.active_hardware()?;
        let (min_zoom, max_zoom) = device_zoom_bounds(&hardware.device);
        let clamped = zoom.clamp(min_zoom, max_zoom);
        if max_zoom <= min_zoom
            || !hardware
                .device
                .respondsToSelector(sel!(setVideoZoomFactor:))
        {
            return Ok(clamped);
        }
        with_configuration_lock(&hardware.device, "lock camera device for zoom", |device| {
            // SAFETY: `device` is locked for configuration and `clamped` lies within `[min_zoom, max_zoom]`.
            unsafe { device.setVideoZoomFactor(clamped) };
            // SAFETY: `device` is live and responds to `videoZoomFactor`.
            Ok(unsafe { device.videoZoomFactor() })
        })
    }
}

fn with_configuration_lock<T>(
    device: &AVCaptureDevice,
    action_label: &str,
    action: impl FnOnce(&AVCaptureDevice) -> Result<T, CameraError>,
) -> Result<T, CameraError> {
    // SAFETY: `device` is a live retained `AVCaptureDevice` and any acquired lock is released below.
    unsafe { device.lockForConfiguration() }.map_err(|error| map_ns_error(&error, action_label))?;
    let result = action(device);
    // SAFETY: paired with the successful `lockForConfiguration` call above.
    unsafe { device.unlockForConfiguration() };
    result
}

fn abort_startup(
    session: &AVCaptureSession,
    output: &AVCaptureVideoDataOutput,
    delegate: &SampleBufferDelegate,
    observers: &[Retained<ProtocolObject<dyn NSObjectProtocol>>],
) {
    remove_notification_observers(observers);
    delegate.detach();
    // SAFETY: `session` and `output` are live retained objects owned by the failed startup scope.
    unsafe {
        output.setSampleBufferDelegate_queue(None, None);
        session.stopRunning();
    }
}

impl CaptureHandle for AppleCapture {
    fn set_paused(&self, paused: bool) -> BackendFuture<Result<(), CameraError>> {
        self.shared.paused.store(paused, Ordering::Release);
        self.shared.sync_previews();
        Box::pin(std::future::ready(Ok(())))
    }

    fn reconfigure(
        &self,
        format: CameraFormat,
        fps: f64,
        stabilization: StabilizationMode,
    ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
        let shared = self.shared.clone();
        self.shared
            .worker
            .run(move || shared.reconfigure_now(format, fps, stabilization))
    }

    fn effective_stabilization(&self) -> StabilizationMode {
        self.shared.lock().effective_stabilization
    }

    fn preview_rotation(&self) -> Rotation {
        rotation_from_u8(self.shared.rotation.load(Ordering::Acquire))
    }

    fn on_previews_changed(&self) {
        let pending = {
            let mut state = self.shared.lock();
            let reason = state.pending_interruption.take();
            reason.filter(|_| {
                if state.stopped {
                    return false;
                }
                let Some(hardware) = state.hardware.as_ref() else {
                    return false;
                };
                // SAFETY: `session` is live while held inside `SessionHardware`.
                unsafe { hardware.session.isInterrupted() }
            })
        };
        if let Some(reason) = pending {
            (self.shared.observer)(BackendSessionEvent::Interrupted { reason });
        }
        self.shared.sync_previews();
    }

    fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || shared.set_zoom_now(zoom))
    }

    fn set_torch(&self, mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || {
            shared.with_device_locked(|device| {
                let av_mode = match mode {
                    TorchMode::Off => AVCaptureTorchMode::Off,
                    TorchMode::On => AVCaptureTorchMode::On,
                };
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                if !unsafe { device.hasTorch() && device.isTorchModeSupported(av_mode) } {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        "active camera device does not support the requested torch mode",
                    ));
                }
                // SAFETY: `device` is locked for configuration and `isTorchModeSupported` returned true above.
                unsafe { device.setTorchMode(av_mode) };
                Ok(())
            })
        })
    }

    fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || {
            shared.with_device_locked(|device| {
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                let supported = unsafe {
                    device.hasTorch() && device.isTorchModeSupported(AVCaptureTorchMode::On)
                } && device
                    .respondsToSelector(sel!(setTorchModeOnWithLevel:error:));
                if !supported {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        "active camera device does not support variable torch level",
                    ));
                }
                match resolve_torch_level(level) {
                    TorchLevelCommand::Off => {
                        // SAFETY: `device` is locked for configuration and `hasTorch` was verified above.
                        unsafe { device.setTorchMode(AVCaptureTorchMode::Off) };
                        Ok(0.0)
                    }
                    TorchLevelCommand::On {
                        hardware_level,
                        applied_level,
                    } => {
                        // SAFETY: `device` is locked, responds to the selector, and `hardware_level` is within `(0.0, 1.0]`.
                        unsafe { device.setTorchModeOnWithLevel_error(hardware_level) }
                            .map_err(|error| map_ns_error(&error, "set torch level"))?;
                        Ok(applied_level)
                    }
                }
            })
        })
    }

    fn set_focus_mode(&self, mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || {
            shared.with_device_locked(|device| {
                let av_mode = match mode {
                    FocusMode::ContinuousAuto => AVCaptureFocusMode::ContinuousAutoFocus,
                    FocusMode::Locked => AVCaptureFocusMode::Locked,
                };
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                if !unsafe { device.isFocusModeSupported(av_mode) } {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        "active camera device does not support the requested focus mode",
                    ));
                }
                // SAFETY: `device` is locked and `isFocusModeSupported` returned true above.
                unsafe { device.setFocusMode(av_mode) };
                Ok(())
            })
        })
    }

    fn set_exposure_mode(&self, mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || {
            shared.with_device_locked(|device| {
                let av_mode = match mode {
                    ExposureMode::ContinuousAuto => AVCaptureExposureMode::ContinuousAutoExposure,
                    ExposureMode::Locked => AVCaptureExposureMode::Locked,
                };
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                if !unsafe { device.isExposureModeSupported(av_mode) } {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        "active camera device does not support the requested exposure mode",
                    ));
                }
                // SAFETY: `device` is locked and `isExposureModeSupported` returned true above.
                unsafe { device.setExposureMode(av_mode) };
                Ok(())
            })
        })
    }

    fn focus_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || {
            shared.with_device_locked(|device| {
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                if !unsafe { device.isFocusPointOfInterestSupported() } {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        "active camera device does not support point-of-interest focus",
                    ));
                }
                let cg_point = clamped_cg_point(point);
                // SAFETY: `device` is locked and `isFocusPointOfInterestSupported` returned true above.
                unsafe { device.setFocusPointOfInterest(cg_point) };
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                if unsafe { device.isFocusModeSupported(AVCaptureFocusMode::AutoFocus) } {
                    // SAFETY: `device` is locked and `AutoFocus` is supported.
                    unsafe { device.setFocusMode(AVCaptureFocusMode::AutoFocus) };
                } else if unsafe {
                    device.isFocusModeSupported(AVCaptureFocusMode::ContinuousAutoFocus)
                } {
                    // SAFETY: `device` is locked and `ContinuousAutoFocus` is supported.
                    unsafe { device.setFocusMode(AVCaptureFocusMode::ContinuousAutoFocus) };
                }
                Ok(())
            })
        })
    }

    fn expose_at(&self, point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || {
            shared.with_device_locked(|device| {
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                if !unsafe { device.isExposurePointOfInterestSupported() } {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        "active camera device does not support point-of-interest exposure",
                    ));
                }
                let cg_point = clamped_cg_point(point);
                // SAFETY: `device` is locked and `isExposurePointOfInterestSupported` returned true above.
                unsafe { device.setExposurePointOfInterest(cg_point) };
                // SAFETY: `device` is a live retained `AVCaptureDevice`.
                if unsafe { device.isExposureModeSupported(AVCaptureExposureMode::AutoExpose) } {
                    // SAFETY: `device` is locked and `AutoExpose` is supported.
                    unsafe { device.setExposureMode(AVCaptureExposureMode::AutoExpose) };
                } else if unsafe {
                    device.isExposureModeSupported(AVCaptureExposureMode::ContinuousAutoExposure)
                } {
                    // SAFETY: `device` is locked and `ContinuousAutoExposure` is supported.
                    unsafe {
                        device.setExposureMode(AVCaptureExposureMode::ContinuousAutoExposure)
                    };
                }
                Ok(())
            })
        })
    }

    fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
        let shared = self.shared.clone();
        self.shared.worker.run(move || {
            shared.with_device_locked(|device| {
                let Some(range) = device_exposure_bias_range(device) else {
                    return Err(CameraError::new(
                        CameraErrorKind::Unsupported,
                        "active camera device does not support exposure bias",
                    ));
                };
                let clamped = ev.clamp(range.min, range.max);
                // SAFETY: `device` is locked and `setExposureTargetBias:completionHandler:` was verified via `respondsToSelector:`.
                unsafe { device.setExposureTargetBias_completionHandler(clamped as c_float, None) };
                Ok(clamped)
            })
        })
    }

    fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
        let shared = self.shared.clone();
        let future = self.shared.worker.run(move || {
            shared.teardown_hardware();
            Ok(())
        });
        let worker_shared = self.shared.clone();
        Box::pin(async move {
            let _ = future.await;
            worker_shared.teardown_hardware();
            worker_shared.worker.close();
            Ok(())
        })
    }

    fn stop_sync(&self) {
        let shared = self.shared.clone();
        let stopped = self
            .shared
            .worker
            .run_blocking(STOP_TIMEOUT, move || shared.teardown_hardware());
        if stopped.is_none() {
            self.shared.teardown_hardware();
        }
        self.shared.worker.close();
    }
}

impl Drop for AppleCapture {
    fn drop(&mut self) {
        self.stop_sync();
    }
}

fn clamped_cg_point(point: NormalizedPoint) -> CGPoint {
    CGPoint::new(point.x.clamp(0.0, 1.0), point.y.clamp(0.0, 1.0))
}

fn available_output_fourccs(output: &AVCaptureVideoDataOutput) -> Vec<u32> {
    // SAFETY: `output` is a live retained `AVCaptureVideoDataOutput`.
    let available = unsafe { output.availableVideoCVPixelFormatTypes() };
    let mut values = Vec::with_capacity(available.count());
    for index in 0..available.count() {
        values.push(available.objectAtIndex(index).unsignedIntValue());
    }
    values
}

fn configure_output_pixel_format(
    output: &AVCaptureVideoDataOutput,
    preferred: Option<PixelFormatKind>,
) -> u32 {
    let available = available_output_fourccs(output);
    let fourcc = choose_output_fourcc(preferred, &available);
    // SAFETY: `kCVPixelBufferPixelFormatTypeKey` is a static `CFString` toll-free bridged to `NSString`.
    let key: &NSString = unsafe {
        let cf_key: &CFString = kCVPixelBufferPixelFormatTypeKey;
        &*(cf_key as *const CFString).cast::<NSString>()
    };
    let value = NSNumber::new_u32(fourcc);
    let value_obj: &AnyObject = &value;
    let settings = NSDictionary::from_slices(&[key], &[value_obj]);
    // SAFETY: `settings` maps `kCVPixelBufferPixelFormatTypeKey` to a valid `NSNumber` FourCC.
    unsafe { output.setVideoSettings(Some(&settings)) };
    fourcc
}

fn clamped_frame_duration(
    format: &AVCaptureDeviceFormat,
    range_index: usize,
    clamped_fps: f64,
) -> Option<CMTime> {
    // SAFETY: `format` is a live retained `AVCaptureDeviceFormat`.
    let ranges = unsafe { format.videoSupportedFrameRateRanges() };
    if range_index >= ranges.count() {
        return None;
    }
    let range = ranges.objectAtIndex(range_index);
    // SAFETY: `range` is a live retained `AVFrameRateRange`.
    let (min_duration, max_duration) =
        unsafe { (range.minFrameDuration(), range.maxFrameDuration()) };
    // SAFETY: comparing two valid `CMTime` values returned by `AVFrameRateRange`.
    if unsafe { min_duration.compare(max_duration) } == 0 {
        return Some(min_duration);
    }
    let (value, timescale) = fps_to_frame_duration(clamped_fps);
    // SAFETY: `value` and `timescale` are valid finite `CMTime` components.
    let candidate = unsafe { CMTime::new(value, timescale) };
    // SAFETY: comparing valid `CMTime` values to clamp within `[min_duration, max_duration]`.
    if unsafe { candidate.compare(min_duration) } < 0 {
        Some(min_duration)
    } else if unsafe { candidate.compare(max_duration) } > 0 {
        Some(max_duration)
    } else {
        Some(candidate)
    }
}

fn apply_device_format_and_fps(
    device: &AVCaptureDevice,
    target_format: CameraFormat,
    requested_fps: f64,
) -> Result<(), CameraError> {
    let raw_formats = read_raw_formats(device);
    let Some(selected) = select_raw_format(&raw_formats, target_format, requested_fps) else {
        return Err(CameraError::new(
            CameraErrorKind::Unsupported,
            format!(
                "camera format {}x{} is not supported by active Apple capture device",
                target_format.width, target_format.height
            ),
        ));
    };
    // SAFETY: `device` is a live retained `AVCaptureDevice`.
    let av_formats = unsafe { device.formats() };
    if selected.index >= av_formats.count() {
        return Err(CameraError::new(
            CameraErrorKind::Io,
            "selected AVFoundation device format is no longer available",
        ));
    }
    let chosen_format = av_formats.objectAtIndex(selected.index);
    let duration =
        clamped_frame_duration(&chosen_format, selected.range_index, selected.clamped_fps);
    with_configuration_lock(
        device,
        "lock camera device for format selection",
        |device| {
            // SAFETY: `device` is locked and `chosen_format` belongs to `device.formats()`.
            unsafe { device.setActiveFormat(&chosen_format) };
            if let Some(duration) = duration {
                let can_disable_auto_fps = device
                    .respondsToSelector(sel!(isAutoVideoFrameRateEnabled))
                    && device.respondsToSelector(sel!(setAutoVideoFrameRateEnabled:));
                // SAFETY: selectors verified above and `device` is locked for configuration.
                if can_disable_auto_fps && unsafe { device.isAutoVideoFrameRateEnabled() } {
                    // SAFETY: selector verified above and `device` is locked for configuration.
                    unsafe { device.setAutoVideoFrameRateEnabled(false) };
                }
                // SAFETY: `device` is locked and `duration` is clamped within the active format's exact `AVFrameRateRange` bounds.
                unsafe {
                    device.setActiveVideoMinFrameDuration(duration);
                    device.setActiveVideoMaxFrameDuration(duration);
                }
            }
            Ok(())
        },
    )
}

fn apply_stabilization(
    device: &AVCaptureDevice,
    output: &AVCaptureVideoDataOutput,
    requested: StabilizationMode,
) -> StabilizationMode {
    // SAFETY: `device` is a live retained `AVCaptureDevice`.
    let active_format = unsafe { device.activeFormat() };
    let supported = supported_stabilization_modes(&active_format);
    let resolved = resolve_stabilization(requested, &supported);
    // SAFETY: `AVMediaTypeVideo` is a static framework constant.
    let Some(media_type) = (unsafe { AVMediaTypeVideo }) else {
        return StabilizationMode::Off;
    };
    // SAFETY: `output` is live and `media_type` is a valid `AVMediaType`.
    let Some(connection) = (unsafe { output.connectionWithMediaType(media_type) }) else {
        return StabilizationMode::Off;
    };
    let has_selectors = connection.respondsToSelector(sel!(isVideoStabilizationSupported))
        && connection.respondsToSelector(sel!(setPreferredVideoStabilizationMode:));
    // SAFETY: selectors were verified above before querying stabilization support.
    if !has_selectors || !unsafe { connection.isVideoStabilizationSupported() } {
        return StabilizationMode::Off;
    }
    let av_mode = match resolved {
        StabilizationMode::Off => AVCaptureVideoStabilizationMode::Off,
        StabilizationMode::Auto => AVCaptureVideoStabilizationMode::Auto,
        StabilizationMode::Standard => AVCaptureVideoStabilizationMode::Standard,
        StabilizationMode::Cinematic => AVCaptureVideoStabilizationMode::Cinematic,
    };
    // SAFETY: selector availability and support were verified above.
    unsafe { connection.setPreferredVideoStabilizationMode(av_mode) };
    resolved
}

fn remove_notification_observers(tokens: &[Retained<ProtocolObject<dyn NSObjectProtocol>>]) {
    let center = NSNotificationCenter::defaultCenter();
    for token in tokens {
        let observer: &AnyObject = token.as_ref();
        // SAFETY: `token` was returned by `addObserverForName:object:queue:usingBlock:`.
        unsafe { center.removeObserver(observer) };
    }
}

fn map_ns_error(error: &NSError, action: &str) -> CameraError {
    let kind = map_av_error_kind(error.code());
    let description = error.localizedDescription().to_string();
    CameraError::new(kind, format!("failed to {action}: {description}"))
}

fn extract_runtime_error(notification: &NSNotification) -> CameraError {
    if let Some(user_info) = notification.userInfo() {
        // SAFETY: `AVCaptureSessionErrorKey` is a static framework key.
        let key: &NSString = unsafe { AVCaptureSessionErrorKey };
        if let Some(raw_error) = user_info.objectForKey(key)
            && let Ok(error) = raw_error.downcast::<NSError>()
        {
            return map_ns_error(&error, "run capture session");
        }
    }
    CameraError::new(CameraErrorKind::Io, "AVCaptureSession runtime error")
}

#[cfg(target_os = "ios")]
fn configure_video_data_connection(output: &AVCaptureVideoDataOutput) -> f64 {
    // SAFETY: `AVMediaTypeVideo` is an immutable framework constant.
    let Some(media_type) = (unsafe { AVMediaTypeVideo }) else {
        return 0.0;
    };
    // SAFETY: `output` is live and `media_type` is a valid `AVMediaType`.
    let Some(connection) = (unsafe { output.connectionWithMediaType(media_type) }) else {
        return 0.0;
    };
    // SAFETY: `connection` is a live retained `AVCaptureConnection`.
    if unsafe { connection.isVideoMirroringSupported() } {
        // SAFETY: `connection` is live and supports mirroring configuration.
        unsafe {
            connection.setAutomaticallyAdjustsVideoMirroring(false);
            connection.setVideoMirrored(false);
        }
    }
    if connection.respondsToSelector(sel!(isVideoRotationAngleSupported:))
        && connection.respondsToSelector(sel!(setVideoRotationAngle:))
        && connection.respondsToSelector(sel!(videoRotationAngle))
    {
        // SAFETY: selector availability was verified above.
        if unsafe { connection.isVideoRotationAngleSupported(0.0) } {
            // SAFETY: `0.0` was verified supported above.
            unsafe { connection.setVideoRotationAngle(0.0) };
        }
        // SAFETY: selector availability was verified above.
        let angle = unsafe { connection.videoRotationAngle() };
        return if angle.is_finite() { angle } else { 0.0 };
    }
    0.0
}

fn extract_interruption_reason(notification: &NSNotification) -> InterruptionReason {
    let Some(user_info) = notification.userInfo() else {
        return InterruptionReason::Unknown;
    };
    #[cfg(target_os = "ios")]
    // SAFETY: `AVCaptureSessionInterruptionReasonKey` is a static framework key on iOS.
    let key: &NSString = unsafe { AVCaptureSessionInterruptionReasonKey };
    #[cfg(target_os = "ios")]
    let raw = user_info.objectForKey(key);
    #[cfg(not(target_os = "ios"))]
    let raw = {
        let key = NSString::from_str("AVCaptureSessionInterruptionReasonKey");
        user_info.objectForKey(&key)
    };
    let Some(raw) = raw else {
        return InterruptionReason::Unknown;
    };
    raw.downcast::<NSNumber>()
        .ok()
        .map_or(InterruptionReason::Unknown, |number| {
            map_interruption_reason(number.integerValue())
        })
}
