# nsh-camera-kit

An in-app live camera module (`nshm`) for [Native Shell (NSH)](https://nsh.dev) apps:
decoupled capture sessions, optional layout-integrated preview, hardware discovery and
controls, coordinate projection, and live frame lending to Rust consumers.

## Status

Walking skeleton for NSH `0.11.x`:

- Registers the native module under specifier `nsh-camera-kit`.
- Exposes `Camera.available()` in both Rust (`Camera::available().await`) and TSX
  (`await Camera.available()`).
- Exports stable error code constants (`EACCES`, `EBUSY`, `EIO`, `ENOENT`,
  `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, `ERR_PERMISSION_UNDECLARED`, `ERR_UNSUPPORTED`)
  in Rust and via `CameraErrorCodes` in TSX, along with `#[non_exhaustive]` Rust error
  types (`CameraError`, `CameraErrorKind`).
- Captures on Android in pure Rust through NDK Camera2 (`libcamera2ndk`, `AImageReader`) and
  previews `CameraView` in a stock `TextureView`, with no Java sources (ADR 0004).
- Captures on macOS in pure Rust through a shared `objc2-*` AVFoundation core (`CVPixelBuffer`
  `NV12`/`BGRA` zero-copy frame lending, hotplug observation, explicit `NSCameraUsageDescription`
  checks) and previews `CameraView` via `NSView` + `AVCaptureVideoPreviewLayer`.
- Captures on iOS on top of the shared AVFoundation core with `UIView` +
  `AVCaptureVideoPreviewLayer` preview, automatic orientation tracking, logical multi-cam rear
  defaults, interruption handling, graceful Simulator/Mac Catalyst unavailability, and default
  `ios.infoPlist` `NSCameraUsageDescription` metadata.
- Degrades deterministically on unsupported targets (Web, GPUI, TUI, and unconfigured
  headless runs), resolving `Camera.available()` to `false` without panicking.

## License

Licensed under the [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0).
