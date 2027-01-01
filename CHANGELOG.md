# Changelog

All notable changes to `nsh-camera-kit` are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate follows
[Semantic Versioning](https://semver.org/) as Cargo applies it before 1.0: a
change of the minor version (`0.1` → `0.2`) may break, a patch release does not.

## [Unreleased]

## [0.2.0] - 2026-12-31

### Changed

- Needs NSH 0.12: `nsh-core` and the `nsh-platform-*` crates 0.12. An app
  on NSH 0.11 stays on nsh-camera-kit 0.1.

### Fixed

- Opening capture hardware directly in the paused state when resuming a `Paused` `CameraSession`
  from the background or switching devices while paused, preventing a live preview frame from
  flashing before `set_paused(true)` runs while still reconciling concurrent `resume()` calls
  made during device open.

## [0.1.0] - 2026-12-25

### Added

- Walking-skeleton `nsh-camera-kit` native module (`nshm`) exporting `Camera.available()`,
  stable error code constants (`EACCES`, `EBUSY`, `EIO`, `ENOENT`,
  `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, `ERR_PERMISSION_UNDECLARED`, `ERR_UNSUPPORTED`)
  in Rust and via `CameraErrorCodes` in TSX, and `#[non_exhaustive]` Rust error types
  (`CameraError`, `CameraErrorKind`).
- Android backend in pure Rust: `LIMITED`+ NDK Camera2 discovery and hotplug, `CAMERA`
  authorization through `nsh::permissions`, `CameraSession` capture with `Paused`
  (`stopRepeating`), interruption on disconnection, zoom, torch, metering regions, exposure
  bias and stabilization, `YUV_420_888` Frame lending from `AImageReader`, and `CameraView`
  preview in a JNI-created `TextureView` with `cover`/`contain`, rotation, mirroring and
  multi-view handoff.
- Shared pure-Rust `objc2-*` Apple AVFoundation capture core and macOS backend: built-in and
  external camera discovery with `NSNotificationCenter` hotplug observation, explicit
  `NSCameraUsageDescription` (`Undeclared`) and AVFoundation authorization checks,
  `CameraSession` capture with `CVPixelBuffer` zero-copy `NV12`/`BGRA` Frame lending, runtime
  controls, lightweight native `Paused` preview freeze, `NSView` + `AVCaptureVideoPreviewLayer`
  rendering with `cover`/`contain`, mirroring, and multi-view attachment without restarting
  `AVCaptureSession`, and default macOS `infoPlist` and camera entitlement packaging metadata.
- iOS backend (`UIView` + `AVCaptureVideoPreviewLayer`, automatic orientation tracking,
  logical `multiCam` rear defaults, interruption handling, Simulator/Mac Catalyst degradation,
  and default `ios.infoPlist` metadata) and Linux backend (GTK4 preview + pure-Rust V4L2
  behind a pluggable capture seam).
- Windows backend in pure Rust: Media Foundation (`IMFSourceReader`, `windows` crate) capture
  with USB webcam hotplug (`CM_Register_Notification`), Windows camera privacy authorization
  checks, runtime hardware controls, `Paused` freeze, and Direct2D
  `NativeComponent::draw(&ID2D1DeviceContext)` preview compositing underneath overlaid NSH
  controls (ADR 0008).
- Cross-thread `EventReceiver<T>` APIs (`Camera::device_events()`, `CameraSession::events()`)
  for standalone Rust and downstream `nshm` workers, plus `benches/frame_pipeline.rs` and
  `docs/guide.md`.
- Aligned `ViewfinderGeometry` in TSX (`#[class(interface)]`) with Rust projection methods
  (`viewToNormalized`, `viewToNormalizedClamped`, `normalizedToView`, `viewToFrame`,
  `frameToView`, `containsViewPoint`, `frameRectToView`, `viewRectToFrame`, `uprightFrameSize`),
  added `ViewfinderGeometry::view_rect_to_frame` in Rust, and exposed public per-platform
  `register_*_components` helpers for standalone Rust hosts, embedding apps, and explicit
  forwarding.
- Complete Phase 1 demo app (`examples/camera-demo`) with design system foundations, responsive
  desktop/mobile controls, tap-to-focus reticle via `ViewfinderGeometry`, full headless `nsh test`
  coverage, and physical-device verification checklist (`docs/testing/device-verification-checklist.md`).
