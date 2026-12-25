# nsh-camera-kit

An in-app live camera module (`nshm`) for [Native Shell (NSH)](https://nsh.dev) apps:
decoupled capture sessions, optional layout-integrated preview, hardware discovery and
controls, coordinate projection, and live frame lending to Rust consumers.

## Features

- **`Camera`**: cross-platform `CameraDevice` discovery, hotplug observation
  (`onDevicesChange`), availability checks, and explicit opt-in `Authorization` queries and
  requests (starting a `CameraSession` never triggers an implicit OS permission prompt).
- **`CameraSession`**: decoupled capture lifecycle (`Idle`, `Starting`, `Running`, `Paused`,
  `Interrupted`, `Closed`), progressive `CameraFormat` selection, runtime hardware controls
  (zoom, torch & torch level, focus/exposure modes and points-of-interest, exposure bias,
  stabilization), deterministic `EBUSY` arbitration, and zero-copy synchronous `Frame` lending
  to Rust Frame Consumers (`session.on_frame(...)`).
- **`CameraView` & `ViewfinderGeometry`**: optional, unstyled native preview surface supporting
  `cover`/`contain` fit, `auto`/`on`/`off` mirroring, seamless multi-view handoff without
  restarting hardware, and bidirectional coordinate projection (`viewToNormalized`,
  `normalizedToView`, `viewToFrame`, `frameToView`, `frameRectToView`, `viewRectToFrame`) in
  both Rust and TSX.
- **Custom host & downstream `nshm` composition**: supports transitive `nsh.json` linking for
  downstream `nshm` crates (such as `nsh-scanner`) and exposes per-platform native component
  registration helpers (`register_android_components`, `register_ios_components`,
  `register_linux_components`, `register_macos_components`, `register_windows_components`) for
  standalone `cargo run` Rust hosts and native apps embedding NSH.
- **Platform backends**:
  - **Android**: pure Rust NDK Camera2 (`libcamera2ndk`, `AImageReader`) + stock `TextureView`
    with zero Java sources (ADR 0004) and a code-free manifest-only AAR.
  - **iOS & macOS**: shared pure-Rust `objc2-*` AVFoundation core with `UIView` / `NSView` +
    `AVCaptureVideoPreviewLayer`, iOS orientation tracking and logical `multiCam` defaults,
    macOS hotplug notifications, and default `NSCameraUsageDescription` / camera entitlement
    packaging metadata.
  - **Linux**: GTK4 preview widget and pure-Rust V4L2 capture behind a pluggable capture seam.
  - **Windows**: pure-Rust Media Foundation (`windows` crate) capture with USB webcam hotplug,
    Windows camera privacy authorization checks, hardware controls, and Direct2D
    `NativeComponent::draw` preview compositing underneath overlaid NSH controls (ADR 0008).
  - **Unsupported targets** (Web, GPUI, TUI, iOS Simulator): degrade deterministically without
    panicking, resolving `Camera.available()` to `false`.
- **`FakeCamera`**: dual-surface headless test double for both `nsh test` (`"nsh-camera-kit/camera"`)
  and Rust `cargo test` (`FakeCamera::push_frame`).

## Documentation, Examples & Verification

- [`docs/guide.md`](docs/guide.md): minimal TSX and Rust quickstarts, platform support matrix,
  `CameraSession` lifecycle overview, error recovery guide, and headless verification commands.
- [`examples/camera-demo/Quickstart.tsx`](examples/camera-demo/Quickstart.tsx) and
  [`examples/frame_consumer.rs`](examples/frame_consumer.rs): minimal validated TSX preview and
  Rust Frame Consumer examples runnable without camera hardware.
- [`examples/camera-demo`](examples/camera-demo): complete cross-platform Phase 1 demo app covering
  explicit authorization UX, device selection and hotplug, format picking, zoom/torch/EV/AF-AE lock,
  tap-to-focus reticle via `ViewfinderGeometry`, `Paused` freeze, `fit`/`mirrored`, error and
  interruption recovery, and a full headless `nsh test` suite.
- [`docs/performance/baselines.md`](docs/performance/baselines.md): reproducible 720p/1080p
  synthetic frame-pipeline benchmark (`benches/frame_pipeline.rs`), opt-in physical-device
  measurement procedure, and initial recorded baselines.
- [`docs/testing/device-verification-checklist.md`](docs/testing/device-verification-checklist.md):
  physical-device verification checklist for iOS, Android, macOS, and `nsh-scanner` dogfooding.

## License

Licensed under the [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0).
