# Physical Device Verification Checklist (Phase 1 Release Gate)

Use this checklist to verify `examples/camera-demo` and the dogfooded `nsh-scanner` (`examples/scan-demo`) on physical hardware before tagging `v0.1.0`.

## Prerequisites

- Build `examples/camera-demo` with `nsh run --target <ios|android|macos|linux|windows>`.
- Build `nsh-scanner`'s `examples/scan-demo` against this revision of `nsh-camera-kit` with `nsh run --target <ios|android|macos>`.
- Confirm zero warnings on `nsh build` and clean packaging metadata (`NSCameraUsageDescription`, macOS camera entitlement, Android `CAMERA` permission and non-required camera `<uses-feature>` entries).

## 1. Explicit Authorization & Packaging

- [ ] **Fresh install (`NotDetermined`)**: Launching `camera-demo` displays the *Camera Access Needed* explainer and does **not** trigger an OS camera permission dialog automatically.
- [ ] **Allow flow**: Tapping *Allow Camera* presents the native OS permission prompt; granting transitions directly to live preview.
- [ ] **Denied flow**: Denying permission displays *Camera Access Denied*; on iOS/Android, *Open Settings* opens the app settings page, and returning after enabling transitions to live preview.
- [ ] **macOS sandbox & Info.plist**: Running packaged macOS bundle verifies `NSCameraUsageDescription` and `com.apple.security.device.camera` entitlement (does not report `ERR_PERMISSION_UNDECLARED`).

## 2. Live Preview, Devices, Formats & Hotplug

- [ ] **iOS**: Live `UIView` + `AVCaptureVideoPreviewLayer` preview renders smoothly; default rear camera selects logical `multiCam` (`builtInTripleCamera` / `builtInDualWideCamera`) on Pro devices and auto-switches to macro focus at close range.
- [ ] **Android**: Live pure-Rust NDK Camera2 + `TextureView` preview renders smoothly with no Java camera sources.
- [ ] **macOS**: Live `NSView` + `AVCaptureVideoPreviewLayer` preview renders smoothly; plugging and unplugging a USB webcam updates the *Camera* picker immediately, and unplugging the active webcam surfaces `Camera disconnected (ENOENT)` cleanly.
- [ ] **Linux**: Live GTK4 + V4L2 preview renders smoothly on a physical `/dev/video*` webcam; competing capture surfaces `EBUSY` cleanly.
- [ ] **Windows**: Live Media Foundation + Direct2D preview composites cleanly underneath overlaid NSH controls; denying Windows camera privacy surfaces `EACCES`, and USB webcam hotplug updates the *Camera* picker immediately.
- [ ] **Device switching**: Switching between back, front, ultra-wide/telephoto (where present), and external cameras updates active controls and mirrors front cameras automatically (`mirrored="auto"`).
- [ ] **Format selection**: Switching between supported `CameraFormat` entries (e.g., 1080p vs 720p) updates preview geometry cleanly without crashing or leaking capture sessions.

## 3. Orientation, Fit, Mirroring & Viewfinder Geometry

- [ ] **Orientation changes (iOS & Android)**: Rotating between portrait, landscape-left, landscape-right, and upside-down keeps the preview upright and updates `Viewfinder Geometry` readout accurately.
- [ ] **Fit & Mirroring**: Toggling `cover` ↔ `contain` (letterboxing) and `auto` / `on` / `off` mirroring updates preview framing immediately.
- [ ] **Tap-to-focus reticle**: Tapping anywhere inside the displayed camera picture places the yellow focus reticle accurately at the tapped location, projects normalized sensor coordinates via `ViewfinderGeometry.viewToNormalizedClamped`, and triggers hardware focus/exposure (`focusAt` / `exposeAt`).

## 4. Runtime Hardware Controls

- [ ] **Zoom**: Dragging the zoom slider and tapping optical zoom stops smoothly zooms within `[minZoom, maxZoom]`, including optical lens switches on iOS multi-cam.
- [ ] **Torch**: Toggling torch on/off lights the rear LED; adjusting the torch level slider varies intensity where hardware supports `supportsTorchLevel`; switching to front camera hides/rejects torch cleanly.
- [ ] **Exposure bias (EV) & AF/AE Lock**: Adjusting the EV slider visibly brightens/darkens the live preview; toggling *AF Locked* / *AE Locked* freezes focus and exposure until unlocked.
- [ ] **Stabilization**: Switching video stabilization (`Off` / `Auto` / `Std` / `Cine`) applies cleanly without restarting or stalling preview.

## 5. Lifecycle: Paused, Interrupted & Clean Shutdown

- [ ] **Paused freeze**: Tapping Pause freezes the live preview immediately while hardware stays warm, displays the *Preview Paused* banner, halts Rust frame lending, and resumes instantaneously when tapped again.
- [ ] **Background interruption & resume**: Sending the app to the background turns off the OS camera privacy indicator and emits `Interrupted (background)`; returning to the foreground resumes live preview automatically.
- [ ] **System interruption (iOS)**: Receiving a call or opening Split View / Picture-in-Picture transitions cleanly through `Interrupted` and recovers when ended.
- [ ] **Clean shutdown**: Closing the window or terminating the app releases camera hardware immediately and extinguishes the camera indicator light.

## 6. `nsh-scanner` Dogfooding Verification

- [ ] **iOS device scan**: `scan-demo` opens live preview via `nsh-camera-kit`, reads QR and linear barcodes inside `<ScanArea>` (ignoring codes outside `<ScanArea>`), aligns highlight boxes and multi-code markers accurately in portrait and landscape, supports torch/zoom/front camera/tap-to-focus, and freezes cleanly on scan.
- [ ] **Android device scan**: Same end-to-end checks pass on a physical Android device with zero Java camera classes in the packaged APK.
- [ ] **macOS desktop scan**: `scan-demo` opens webcam preview via `nsh-camera-kit` and decodes QR/linear codes cleanly.
