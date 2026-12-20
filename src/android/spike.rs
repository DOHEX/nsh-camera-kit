use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

use nsh::jni::JNIEnv;
use nsh::jni::objects::GlobalRef;
use nsh::permissions::{self, Permission};
use nsh::{ComponentContext, Components, NativeComponent};
use nsh_core::JsonValue;
use serde_json::json;

use super::capture::{CameraChoice, Capture, CaptureEvent, FrameSummary, NdkCameras};
use super::handles;
use super::preview::{PreviewSurface, PreviewView, TextureEvent};
use crate::error::{CameraError, CameraErrorKind};

pub(crate) const SPIKE_COMPONENT: &str = "nsh-camera-kit/android-spike";
const CAMERA_PERMISSION: &str = "android.permission.CAMERA";
const REPORT_EVENT: &str = "report";
const REPORT_EVERY_FRAMES: u64 = 15;

pub(crate) fn register(components: &Components) {
    components.register(
        SPIKE_COMPONENT,
        Rc::new(|context: ComponentContext| -> Box<dyn NativeComponent> {
            match context.with_env(|env| Spike::new(env, &context)) {
                Ok(spike) => Box::new(spike),
                Err(error) => {
                    panic!("nsh-camera-kit: the Android spike view was not created: {error}")
                }
            }
        }),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Idle,
    WaitingForSurface,
    Running,
    Released,
    Failed,
}

impl Status {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::WaitingForSurface => "waitingForSurface",
            Self::Running => "running",
            Self::Released => "released",
            Self::Failed => "failed",
        }
    }
}

struct Stats {
    status: Status,
    preview_frames: u64,
    yuv_frames: u64,
    invalid_frames: u64,
    luma_varied: bool,
    last_frame: Option<FrameSummary>,
    last_invalid: Option<String>,
    camera: Option<CameraChoice>,
    error: Option<CameraError>,
}

struct Reporter {
    context: ComponentContext,
    stats: Mutex<Stats>,
}

impl Reporter {
    fn stats(&self) -> MutexGuard<'_, Stats> {
        self.stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_status(&self, status: Status) {
        self.stats().status = status;
        self.emit();
    }

    fn started(&self, camera: CameraChoice) {
        let mut stats = self.stats();
        stats.status = Status::Running;
        stats.camera = Some(camera);
        stats.error = None;
        drop(stats);
        self.emit();
    }

    fn failed(&self, error: CameraError) {
        log::error!("nsh-camera-kit: the Android spike failed: {error}");
        let mut stats = self.stats();
        stats.status = Status::Failed;
        stats.error = Some(error);
        drop(stats);
        self.emit();
    }

    fn preview_updated(&self) {
        let mut stats = self.stats();
        stats.preview_frames += 1;
        let due = stats.preview_frames % REPORT_EVERY_FRAMES == 1;
        drop(stats);
        if due {
            self.emit();
        }
    }

    fn captured(&self, event: CaptureEvent) {
        let mut stats = self.stats();
        let due = match event {
            CaptureEvent::Frame(frame) => {
                stats.yuv_frames += 1;
                stats.luma_varied |= frame.luma_max > frame.luma_min;
                stats.last_frame = Some(frame);
                stats.yuv_frames % REPORT_EVERY_FRAMES == 1
            }
            CaptureEvent::InvalidFrame(reason) => {
                stats.invalid_frames += 1;
                stats.last_invalid = Some(reason);
                stats.invalid_frames == 1
            }
            CaptureEvent::Failed(error) => {
                drop(stats);
                self.failed(error);
                return;
            }
        };
        drop(stats);
        if due {
            self.emit();
        }
    }

    fn emit(&self) {
        let report = self.report();
        self.context.emit(REPORT_EVENT, report);
    }

    fn report(&self) -> JsonValue {
        let stats = self.stats();
        let live: Vec<JsonValue> = handles::live()
            .into_iter()
            .map(|(name, count)| json!({ "handle": name, "count": count }))
            .collect();
        json!({
            "status": stats.status.as_str(),
            "previewFrames": stats.preview_frames,
            "yuvFrames": stats.yuv_frames,
            "invalidFrames": stats.invalid_frames,
            "lumaVaried": stats.luma_varied,
            "lastInvalid": stats.last_invalid,
            "frame": stats.last_frame.as_ref().map(frame_json),
            "camera": stats.camera.as_ref().map(|camera| json!({
                "id": camera.id.to_string_lossy(),
                "width": camera.size.width,
                "height": camera.size.height,
                "backFacing": camera.back_facing,
                "hardwareLevel": camera.hardware_level,
                "sensorOrientation": camera.sensor_orientation,
            })),
            "error": stats.error.as_ref().map(|error| json!({
                "code": error.code(),
                "message": error.message(),
            })),
            "liveHandles": live,
        })
    }
}

fn frame_json(frame: &FrameSummary) -> JsonValue {
    let planes: Vec<JsonValue> = frame
        .planes
        .iter()
        .map(|plane| {
            json!({
                "rowStride": plane.row_stride,
                "pixelStride": plane.pixel_stride,
                "length": plane.length,
            })
        })
        .collect();
    json!({
        "width": frame.size.width,
        "height": frame.size.height,
        "timestampNs": frame.timestamp_ns,
        "lumaMin": frame.luma_min,
        "lumaMax": frame.luma_max,
        "planes": planes,
    })
}

struct Pipeline {
    _capture: Capture,
    _preview: PreviewSurface,
}

struct SpikeState {
    running: bool,
    texture: Option<GlobalRef>,
    pipeline: Option<Pipeline>,
}

struct Controller {
    reporter: Arc<Reporter>,
    state: Mutex<SpikeState>,
}

impl Controller {
    fn state(&self) -> MutexGuard<'_, SpikeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn texture_event(&self, env: &mut JNIEnv<'_>, event: TextureEvent) {
        match event {
            TextureEvent::Available(texture) => {
                self.state().texture = Some(texture);
                self.start(env);
            }
            TextureEvent::Updated => self.reporter.preview_updated(),
            TextureEvent::Destroyed => {
                self.release();
                self.state().texture = None;
            }
        }
    }

    fn set_running(&self, env: &mut JNIEnv<'_>, running: bool) {
        let changed = {
            let mut state = self.state();
            let changed = state.running != running;
            state.running = running;
            changed
        };
        if !changed {
            return;
        }
        if running {
            self.start(env);
        } else {
            self.release();
            self.reporter.set_status(Status::Released);
        }
    }

    fn start(&self, env: &mut JNIEnv<'_>) {
        let texture = {
            let state = self.state();
            if !state.running || state.pipeline.is_some() {
                return;
            }
            state.texture.clone()
        };
        let Some(texture) = texture else {
            self.reporter.set_status(Status::WaitingForSurface);
            return;
        };
        if let Err(error) = authorized() {
            self.reporter.failed(error);
            return;
        }
        match open(env, &texture, self.reporter.clone()) {
            Ok((pipeline, camera)) => {
                self.state().pipeline = Some(pipeline);
                self.reporter.started(camera);
            }
            Err(error) => self.reporter.failed(error),
        }
    }

    fn release(&self) {
        let pipeline = self.state().pipeline.take();
        drop(pipeline);
    }
}

fn authorized() -> Result<(), CameraError> {
    let state = permissions::state(CAMERA_PERMISSION).map_err(|error| {
        CameraError::new(
            CameraErrorKind::Io,
            format!("the camera permission was not read: {error}"),
        )
    })?;
    match state {
        Permission::Granted => Ok(()),
        Permission::Undeclared => Err(CameraError::new(
            CameraErrorKind::Undeclared,
            "the app manifest does not declare android.permission.CAMERA",
        )),
        Permission::Denied => Err(CameraError::new(
            CameraErrorKind::Denied,
            "the user denied the camera permission",
        )),
        Permission::Default => Err(CameraError::new(
            CameraErrorKind::NotDetermined,
            "the camera permission has not been requested",
        )),
        other => Err(CameraError::new(
            CameraErrorKind::Io,
            format!("the camera permission is in an unknown state: {other:?}"),
        )),
    }
}

fn open(
    env: &mut JNIEnv<'_>,
    texture: &GlobalRef,
    reporter: Arc<Reporter>,
) -> Result<(Pipeline, CameraChoice), CameraError> {
    let cameras = NdkCameras::new()?;
    let camera = cameras.choose_back_camera()?;
    let preview = PreviewSurface::new(env, texture, camera.size).map_err(|error| {
        CameraError::new(
            CameraErrorKind::Io,
            format!("the preview surface was not created: {error}"),
        )
    })?;
    let capture = Capture::start(
        cameras,
        &camera,
        preview.window(),
        Box::new(move |event| reporter.captured(event)),
    )?;
    Ok((
        Pipeline {
            _capture: capture,
            _preview: preview,
        },
        camera,
    ))
}

struct Spike {
    preview: PreviewView,
    controller: Arc<Controller>,
}

impl Spike {
    fn new(env: &mut JNIEnv<'_>, context: &ComponentContext) -> nsh::jni::errors::Result<Self> {
        let controller = Arc::new(Controller {
            reporter: Arc::new(Reporter {
                context: context.clone(),
                stats: Mutex::new(Stats {
                    status: Status::Idle,
                    preview_frames: 0,
                    yuv_frames: 0,
                    invalid_frames: 0,
                    luma_varied: false,
                    last_frame: None,
                    last_invalid: None,
                    camera: None,
                    error: None,
                }),
            }),
            state: Mutex::new(SpikeState {
                running: false,
                texture: None,
                pipeline: None,
            }),
        });
        let listening = Arc::downgrade(&controller);
        let preview = PreviewView::new(env, context.android_context(), move |env, event| {
            if let Some(controller) = listening.upgrade() {
                controller.texture_event(env, event);
            }
        })?;
        Ok(Self {
            preview,
            controller,
        })
    }
}

impl NativeComponent for Spike {
    fn view(&self) -> &GlobalRef {
        self.preview.view()
    }

    fn set_prop(&mut self, env: &mut JNIEnv<'_>, name: &str, value: Option<&JsonValue>) {
        if name == "running" {
            let running = value.and_then(JsonValue::as_bool).unwrap_or(false);
            self.controller.set_running(env, running);
        }
    }

    fn destroy(&mut self, env: &mut JNIEnv<'_>) {
        if let Err(error) = self.preview.detach_listener(env) {
            log::warn!("nsh-camera-kit: the SurfaceTextureListener was not detached: {error}");
        }
        self.controller.release();
        self.controller.state().texture = None;
    }
}
