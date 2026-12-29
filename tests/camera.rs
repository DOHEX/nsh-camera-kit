use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use nsh_camera_kit::{
    Authorization, Camera, CameraError, CameraErrorKind, EACCES, EBUSY, EINVAL, EIO, ENOENT,
    ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_PERMISSION_UNDECLARED, ERR_UNSUPPORTED,
};
use nsh_core::element::declarations;
use nsh_core::element::description::SetDescription;
use nsh_core::platform::{Idiom, Os};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Environment, Points, Root, Size};
use nsh_testing::Headless;

#[component]
fn AvailabilityProbe() -> impl IntoElement {
    let status = signal(SharedString::from("pending"));
    spawn(async move {
        let available = Camera::available().await;
        status.set(SharedString::from(format!("available:{available}")));
    });
    nsh_core::element::desktop::window()
        .id("main")
        .content(move || view().flex_1().child(text(status)))
}

#[cfg(not(target_os = "linux"))]
fn block_on_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match pin!(future).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected future to resolve immediately"),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
#[test]
fn available_returns_false_outside_engine() {
    assert!(!block_on_ready(Camera::available()));
    assert!(block_on_ready(Camera::devices()).is_empty());
    assert_eq!(
        block_on_ready(Camera::authorization()),
        Authorization::Unavailable
    );
    assert_eq!(
        block_on_ready(Camera::request_authorization()),
        Authorization::Unavailable
    );
}

#[cfg(target_os = "linux")]
fn block_on<F: Future>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::Wake;
    use std::thread::{self, Thread};
    use std::time::{Duration, Instant};

    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for async camera future"
        );
        thread::park_timeout(remaining);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_v4l2_backend_discovers_devices_and_handles_capture_and_ebusy() {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    let devices = block_on(Camera::devices());
    let available = block_on(Camera::available());
    let auth = block_on(Camera::authorization());
    assert!(matches!(
        auth,
        Authorization::Granted | Authorization::Denied
    ));
    assert_eq!(
        available,
        !devices.is_empty() || auth == Authorization::Denied
    );
    assert_eq!(block_on(Camera::request_authorization()), auth);

    for device in &devices {
        assert!(!device.id.is_empty());
        assert!(!device.label.is_empty());
        assert!(!device.formats.is_empty());
        for format in &device.formats {
            assert!(format.width > 0);
            assert!(format.height > 0);
            assert!(format.min_fps > 0.0 && format.max_fps >= format.min_fps);
        }
    }

    let subscription = Camera::on_devices_change(|_| {});
    subscription.unsubscribe();

    let missing = nsh_camera_kit::CameraSession::new(
        nsh_camera_kit::CameraSessionConfig::new().with_device_id("v4l2:nonexistent-device-id"),
    );
    let missing_err = block_on(missing.start()).unwrap_err();
    if available && auth == Authorization::Granted {
        assert_eq!(missing_err.kind(), CameraErrorKind::DeviceNotFound);
        assert_eq!(missing_err.code(), ENOENT);
    } else if !available {
        assert_eq!(missing_err.kind(), CameraErrorKind::Unavailable);
        assert_eq!(missing_err.code(), ERR_FEATURE_UNAVAILABLE_ON_PLATFORM);
    }

    if let Some(first) = devices.first()
        && auth == Authorization::Granted
    {
        let session = nsh_camera_kit::CameraSession::new(
            nsh_camera_kit::CameraSessionConfig::new().with_device_id(first.id.clone()),
        );
        let seen = Arc::new((Mutex::new(0usize), Condvar::new()));
        let seen_cb = seen.clone();
        let _frame_sub = session.on_frame(move |frame| {
            assert!(frame.width() > 0 && frame.height() > 0);
            let mut count = seen_cb.0.lock().unwrap();
            *count += 1;
            seen_cb.1.notify_all();
        });

        match block_on(session.start()) {
            Ok(()) => {
                let competing = nsh_camera_kit::CameraSession::new(
                    nsh_camera_kit::CameraSessionConfig::new().with_device_id(first.id.clone()),
                );
                let busy = block_on(competing.start()).unwrap_err();
                assert_eq!(busy.kind(), CameraErrorKind::Busy);
                assert_eq!(busy.code(), EBUSY);

                let deadline = Instant::now() + Duration::from_secs(3);
                let mut count = seen.0.lock().unwrap();
                while *count == 0 {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (next, _) = seen.1.wait_timeout(count, remaining).unwrap();
                    count = next;
                }
                assert!(*count > 0, "expected at least one real V4L2 frame");
                drop(count);

                block_on(session.pause()).unwrap();
                block_on(session.stop()).unwrap();
            }
            Err(error) => {
                assert_eq!(error.code(), EBUSY);
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_backend_reports_undeclared_without_usage_description_and_never_prompts_on_start() {
    let devices = block_on_ready(Camera::devices());
    let available = block_on_ready(Camera::available());
    assert_eq!(available, !devices.is_empty());
    assert_eq!(
        block_on_ready(Camera::authorization()),
        Authorization::Undeclared
    );
    assert_eq!(
        block_on_ready(Camera::request_authorization()),
        Authorization::Undeclared
    );

    let subscription = Camera::on_devices_change(|_| {});
    subscription.unsubscribe();

    let session = nsh_camera_kit::CameraSession::default();
    let error = block_on_ready(session.start()).unwrap_err();
    if available {
        assert_eq!(error.kind(), CameraErrorKind::Undeclared);
        assert_eq!(error.code(), ERR_PERMISSION_UNDECLARED);
    } else {
        assert_eq!(error.kind(), CameraErrorKind::Unavailable);
        assert_eq!(error.code(), ERR_FEATURE_UNAVAILABLE_ON_PLATFORM);
    }
}

#[cfg(target_os = "windows")]
#[test]
fn windows_mf_backend_discovers_devices_and_handles_capture_and_ebusy() {
    let devices = block_on_ready(Camera::devices());
    let available = block_on_ready(Camera::available());
    let auth = block_on_ready(Camera::authorization());
    assert!(matches!(
        auth,
        Authorization::Granted | Authorization::Denied | Authorization::Restricted
    ));
    assert_eq!(
        available,
        !devices.is_empty() || matches!(auth, Authorization::Denied | Authorization::Restricted)
    );
    assert_eq!(block_on_ready(Camera::request_authorization()), auth);

    for device in &devices {
        assert!(!device.id.is_empty());
        assert!(!device.label.is_empty());
        assert!(!device.formats.is_empty());
        for format in &device.formats {
            assert!(format.width > 0);
            assert!(format.height > 0);
            assert!(format.min_fps > 0.0 && format.max_fps >= format.min_fps);
        }
    }

    let subscription = Camera::on_devices_change(|_| {});
    subscription.unsubscribe();

    let missing = nsh_camera_kit::CameraSession::new(
        nsh_camera_kit::CameraSessionConfig::new().with_device_id("mf:nonexistent-device-id"),
    );
    let missing_err = block_on_ready(missing.start()).unwrap_err();
    if available && auth == Authorization::Granted {
        assert_eq!(missing_err.kind(), CameraErrorKind::DeviceNotFound);
        assert_eq!(missing_err.code(), ENOENT);
    } else if !available {
        assert_eq!(missing_err.kind(), CameraErrorKind::Unavailable);
        assert_eq!(missing_err.code(), ERR_FEATURE_UNAVAILABLE_ON_PLATFORM);
    } else {
        assert_eq!(missing_err.code(), EACCES);
    }
}

#[test]
fn available_resolves_false_on_unsupported_and_unconfigured_headless_targets() -> Result<(), String>
{
    let mut environments = vec![
        Environment {
            os: Os::Web,
            ..Environment::default()
        },
        Environment {
            os: Os::MacOs,
            platform: Some("gpui"),
            ..Environment::default()
        },
        Environment {
            os: Os::Linux,
            idiom: Idiom::Terminal,
            cell: Some(Size::new(Points(8.0), Points(16.0))),
            ..Environment::default()
        },
        Environment {
            os: Os::Ios,
            ..Environment::default()
        },
        Environment {
            os: Os::Android,
            ..Environment::default()
        },
    ];
    if !cfg!(target_os = "linux") {
        environments.push(Environment {
            os: Os::Linux,
            ..Environment::default()
        });
    }
    if !cfg!(target_os = "macos") {
        environments.push(Environment {
            os: Os::MacOs,
            ..Environment::default()
        });
    }
    if !cfg!(target_os = "windows") {
        environments.push(Environment {
            os: Os::Windows,
            ..Environment::default()
        });
    }

    for environment in environments {
        let mut app = Headless::start(EngineConfig {
            environment,
            ..EngineConfig::new(Root::of::<AvailabilityProbe>())
        })
        .map_err(|error| error.to_string())?;
        app.wait_for("text:available:false")?;
    }

    Ok(())
}

#[test]
fn crate_metadata_declares_macos_camera_usage_description_and_entitlement() {
    let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .expect("Cargo.toml is readable");
    assert!(
        manifest.contains("[package.metadata.nsh.macos.infoPlist]"),
        "Cargo.toml must declare [package.metadata.nsh.macos.infoPlist]"
    );
    assert!(
        manifest.contains("NSCameraUsageDescription = "),
        "Cargo.toml must declare default macOS NSCameraUsageDescription"
    );
    assert!(
        manifest.contains("[package.metadata.nsh.macos.entitlements]"),
        "Cargo.toml must declare [package.metadata.nsh.macos.entitlements]"
    );
    assert!(
        manifest.contains("\"com.apple.security.device.camera\" = true"),
        "Cargo.toml must declare com.apple.security.device.camera = true entitlement"
    );
}

#[test]
fn crate_metadata_declares_ios_camera_usage_description() {
    let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .expect("Cargo.toml is readable");
    let section_header = "[package.metadata.nsh.ios.infoPlist]";
    let (_, after_header) = manifest
        .split_once(section_header)
        .expect("Cargo.toml must declare [package.metadata.nsh.ios.infoPlist]");
    let section_body = after_header.split("\n[").next().unwrap_or(after_header);
    assert!(
        section_body.contains("NSCameraUsageDescription = "),
        "Cargo.toml [package.metadata.nsh.ios.infoPlist] must declare default NSCameraUsageDescription"
    );
}

#[test]
fn error_code_constants_and_camera_error_map_to_spec_codes() {
    assert_eq!(EACCES, "EACCES");
    assert_eq!(EBUSY, "EBUSY");
    assert_eq!(EINVAL, "EINVAL");
    assert_eq!(EIO, "EIO");
    assert_eq!(ENOENT, "ENOENT");
    assert_eq!(
        ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,
        "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM"
    );
    assert_eq!(ERR_PERMISSION_UNDECLARED, "ERR_PERMISSION_UNDECLARED");
    assert_eq!(ERR_UNSUPPORTED, "ERR_UNSUPPORTED");

    let cases = [
        (CameraErrorKind::NotDetermined, "EACCES", "notDetermined"),
        (CameraErrorKind::Denied, "EACCES", "denied"),
        (
            CameraErrorKind::Undeclared,
            "ERR_PERMISSION_UNDECLARED",
            "undeclared",
        ),
        (CameraErrorKind::Busy, "EBUSY", "busy"),
        (CameraErrorKind::DeviceNotFound, "ENOENT", "deviceNotFound"),
        (
            CameraErrorKind::Unavailable,
            "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
            "unavailable",
        ),
        (
            CameraErrorKind::Unsupported,
            "ERR_UNSUPPORTED",
            "unsupported",
        ),
        (
            CameraErrorKind::InvalidArgument,
            "EINVAL",
            "invalidArgument",
        ),
        (CameraErrorKind::Io, "EIO", "io"),
    ];

    for (kind, expected_code, expected_kind) in cases {
        assert_eq!(kind.code(), expected_code);
        assert_eq!(kind.as_str(), expected_kind);
        let error = CameraError::new(kind, format!("failed with {expected_code}"));
        assert_eq!(error.kind(), kind);
        assert_eq!(error.code(), expected_code);
        assert_eq!(error.message(), format!("failed with {expected_code}"));
        assert_eq!(error.to_string(), format!("failed with {expected_code}"));

        let js_error = JsError::from(error);
        assert_eq!(js_error.code(), Some(expected_code));
        assert_eq!(js_error.message(), format!("failed with {expected_code}"));
        let JsError::Fields(fields) = &js_error else {
            panic!("expected structured JsError fields");
        };
        assert_eq!(
            fields.field("kind").and_then(nsh_core::JsonValue::as_str),
            Some(expected_kind)
        );
    }

    let unavailable = CameraError::unavailable("camera capture is unavailable on this platform");
    assert_eq!(unavailable.kind(), CameraErrorKind::Unavailable);
    assert_eq!(unavailable.code(), "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM");
    let std_error: &dyn std::error::Error = &unavailable;
    assert_eq!(
        std_error.to_string(),
        "camera capture is unavailable on this platform"
    );
    let js_unavailable = JsError::from(unavailable);
    assert_eq!(
        js_unavailable.code(),
        Some("ERR_FEATURE_UNAVAILABLE_ON_PLATFORM")
    );
}

#[test]
fn tsx_declarations_match_registered_native_module_exports() {
    let registry = nsh_camera_kit::registry();
    assert_eq!(registry.specifier(), Some("nsh-camera-kit"));
    assert_eq!(
        registry.undocumented(),
        Vec::<String>::new(),
        "every TSX export must carry a doc comment"
    );

    let description = SetDescription::of(&registry).expect("registered native module has metadata");
    let export_names: Vec<&str> = description
        .exports
        .iter()
        .map(|export| export.name.as_str())
        .collect();
    assert_eq!(
        export_names,
        [
            "CameraView",
            "Camera",
            "CameraErrorCodes",
            "CameraSession",
            "ViewfinderGeometry",
        ]
    );

    let declared = declarations(&registry, &[]);
    for wanted in [
        "export interface CameraModule {",
        "  available(): Promise<boolean>;",
        "  devices(): Promise<(CameraDevice)[]>;",
        "  onDevicesChange(listener: (devices: (CameraDevice)[]) => void): () => void;",
        "  authorization(): Promise<Authorization>;",
        "  requestAuthorization(): Promise<Authorization>;",
        "export declare const Camera: CameraModule;",
        "export interface CameraDevice {",
        "  id: string;",
        "  label: string;",
        "  facing: CameraFacing;",
        "  lens: Lens;",
        "  isDefault: boolean;",
        "  hasTorch: boolean;",
        "  supportsTorchLevel: boolean;",
        "  minZoom: number;",
        "  maxZoom: number;",
        "  opticalZoomSwitchFactors: (number)[];",
        "  supportsFocusPoint: boolean;",
        "  supportsExposurePoint: boolean;",
        "  exposureBiasRange: ExposureBiasRange | null;",
        "  supportsStabilization: boolean;",
        "  formats: (CameraFormat)[];",
        "export interface CameraFormat {",
        "  width: number;",
        "  height: number;",
        "  minFps: number;",
        "  maxFps: number;",
        "export interface ExposureBiasRange {",
        "  min: number;",
        "  max: number;",
        "export type CameraFacing = \"back\" | \"front\" | \"external\" | \"unknown\";",
        "export type Lens = \"ultraWide\" | \"wide\" | \"telephoto\" | \"multiCam\" | \"external\" | \"unknown\";",
        "export type Authorization = \"granted\" | \"notDetermined\" | \"denied\" | \"restricted\" | \"undeclared\" | \"unavailable\";",
        "export interface CameraErrorCodesModule {",
        "  readonly EACCES: string;",
        "  readonly EBUSY: string;",
        "  readonly EINVAL: string;",
        "  readonly EIO: string;",
        "  readonly ENOENT: string;",
        "  readonly ERR_FEATURE_UNAVAILABLE_ON_PLATFORM: string;",
        "  readonly ERR_PERMISSION_UNDECLARED: string;",
        "  readonly ERR_UNSUPPORTED: string;",
        "export declare const CameraErrorCodes: CameraErrorCodesModule;",
        "export declare class CameraSession {",
        "  constructor(config?: CameraSessionConfig | null);",
        "  get state(): CameraSessionState;",
        "  get device(): CameraDevice | null;",
        "  get format(): CameraFormat | null;",
        "  get zoom(): number;",
        "  get torch(): TorchMode;",
        "  get torchLevel(): number;",
        "  get exposureBias(): number;",
        "  get focusMode(): FocusMode;",
        "  get exposureMode(): ExposureMode;",
        "  get focusPoint(): NormalizedPoint | null;",
        "  get exposurePoint(): NormalizedPoint | null;",
        "  get stabilization(): StabilizationMode;",
        "  setZoom(zoom: number): Promise<number>;",
        "  setTorch(mode: TorchMode): Promise<void>;",
        "  setTorchLevel(level: number): Promise<number>;",
        "  setFocusMode(mode: FocusMode): Promise<void>;",
        "  setExposureMode(mode: ExposureMode): Promise<void>;",
        "  focusAt(x: number, y: number): Promise<void>;",
        "  exposeAt(x: number, y: number): Promise<void>;",
        "  setExposureBias(ev: number): Promise<number>;",
        "  start(): Promise<void>;",
        "  stop(): Promise<void>;",
        "  pause(): Promise<void>;",
        "  resume(): Promise<void>;",
        "  configure(config: CameraSessionConfig): Promise<void>;",
        "  switchDevice(deviceId: string): Promise<void>;",
        "  close(): Promise<void>;",
        "  on(event: \"state\", listener: (event: CameraStateEvent) => void): () => void;",
        "  on(event: \"error\", listener: (event: CameraErrorEvent) => void): () => void;",
        "  on(event: \"interrupted\", listener: (event: CameraInterruptedEvent) => void): () => void;",
        "  on(event: \"controls\", listener: (event: CameraControlsEvent) => void): () => void;",
        "  dispose(): void;",
        "  [Symbol.dispose](): void;",
        "export interface CameraSessionConfig {",
        "  deviceId?: string | null;",
        "  facing?: CameraFacing | null;",
        "  lens?: Lens | null;",
        "  targetResolution?: Resolution | null;",
        "  targetFps?: number | null;",
        "  format?: CameraFormat | null;",
        "  fps?: number | null;",
        "  stabilization?: StabilizationMode | null;",
        "  pauseInBackground?: boolean;",
        "export interface Resolution {",
        "export type CameraSessionState = \"idle\" | \"starting\" | \"running\" | \"paused\" | \"interrupted\" | \"closed\";",
        "export type TorchMode = \"off\" | \"on\";",
        "export type FocusMode = \"continuousAuto\" | \"locked\";",
        "export type ExposureMode = \"continuousAuto\" | \"locked\";",
        "export type StabilizationMode = \"off\" | \"auto\" | \"standard\" | \"cinematic\";",
        "export interface NormalizedPoint {",
        "  x: number;",
        "  y: number;",
        "export type InterruptionReason = \"background\" | \"system\" | \"inUseByAnotherClient\" | \"unknown\";",
        "export interface CameraStateEvent {",
        "  state: CameraSessionState;",
        "  previous: CameraSessionState;",
        "export interface CameraErrorEvent {",
        "  code: string;",
        "  kind: CameraErrorKind;",
        "  message: string;",
        "export interface CameraInterruptedEvent {",
        "  interrupted: boolean;",
        "  reason: InterruptionReason;",
        "export interface CameraControlsEvent {",
        "  zoom: number;",
        "  torch: TorchMode;",
        "  torchLevel: number;",
        "  exposureBias: number;",
        "  focusMode: FocusMode;",
        "  exposureMode: ExposureMode;",
        "  focusPoint: NormalizedPoint | null;",
        "  exposurePoint: NormalizedPoint | null;",
        "  stabilization: StabilizationMode;",
        "export interface CameraViewProps extends Omit<ComponentHostProps, \"accessibilityLabel\"> {",
        "  session: CameraSession;",
        "  fit?: CameraViewFit;",
        "  mirrored?: CameraViewMirror;",
        "  accessibilityLabel?: string | null;",
        "  children?: JSX.Element;",
        "  onGeometryChange?: (event: ViewfinderGeometry) => void;",
        "export declare const CameraView: ((props: CameraViewProps) => JSX.Element);",
        "export type CameraViewFit = \"cover\" | \"contain\";",
        "export type CameraViewMirror = \"auto\" | \"on\" | \"off\";",
        "export type Rotation = \"upright\" | \"clockwise90\" | \"clockwise180\" | \"clockwise270\";",
        "export interface ViewRect {",
        "  x: number;",
        "  y: number;",
        "  width: number;",
        "  height: number;",
        "export interface ViewfinderGeometry {",
        "  readonly viewWidth: number;",
        "  readonly viewHeight: number;",
        "  readonly frameWidth: number;",
        "  readonly frameHeight: number;",
        "  readonly rotation: Rotation;",
        "  readonly fit: CameraViewFit;",
        "  readonly mirrored: boolean;",
        "  readonly contentRect: ViewRect;",
        "  uprightFrameSize(): Resolution;",
        "  containsViewPoint(point: ViewPoint): boolean;",
        "  viewToNormalized(point: ViewPoint): NormalizedPoint | null;",
        "  viewToNormalizedClamped(point: ViewPoint): NormalizedPoint | null;",
        "  normalizedToView(point: NormalizedPoint): ViewPoint | null;",
        "  normalizedToFrame(point: NormalizedPoint): FramePoint | null;",
        "  frameToNormalized(point: FramePoint): NormalizedPoint | null;",
        "  viewToFrame(point: ViewPoint): FramePoint | null;",
        "  frameToView(point: FramePoint): ViewPoint | null;",
        "  frameRectToView(rect: FrameRect): ViewRect | null;",
        "  viewRectToFrame(rect: ViewRect): FrameRect | null;",
        "export interface ViewPoint {",
        "export interface FramePoint {",
        "export interface FrameRect {",
    ] {
        assert!(
            declared.contains(wanted),
            "missing `{wanted}` in:\n{declared}"
        );
    }
}
