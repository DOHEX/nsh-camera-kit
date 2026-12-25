# nsh-camera-kit

[![CI](https://github.com/DOHEX/nsh-camera-kit/actions/workflows/ci.yml/badge.svg)](https://github.com/DOHEX/nsh-camera-kit/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/DOHEX/nsh-camera-kit/blob/main/LICENSE)

An in-app live camera module (`nshm`) for [Native Shell (NSH)](https://nsh.dev) apps:
decoupled capture sessions, optional layout-integrated preview, hardware discovery and
controls, coordinate projection, and live frame lending to Rust consumers.

## Installation

Add `nsh-camera-kit` to your NSH app's `nsh.json`:

```json
{
  "dependencies": {
    "nsh-camera-kit": "^0.1.0"
  }
}
```

Or add the crate directly in `Cargo.toml` for Rust Frame Consumers and custom NSH hosts:

```toml
[dependencies]
nsh-camera-kit = "0.1"
```

## Quickstart

Check availability, request `Authorization` on an explicit user action, and attach a
`<CameraView>` to a `CameraSession`:

```tsx
import { cleanup, View } from "nsh";
import { Camera, CameraSession, CameraView } from "nsh-camera-kit";

const session = new CameraSession({ facing: "back", pauseInBackground: true });
cleanup(() => void session.close());

if (await Camera.available() && (await Camera.requestAuthorization()) === "granted") {
  await session.start();
}

<View class="flex-1">
  <CameraView session={session} fit="cover" mirrored="auto" class="flex-1" />
</View>
```

For full TSX and Rust Frame Consumer walkthroughs, see the
[Developer Guide](https://github.com/DOHEX/nsh-camera-kit/blob/main/docs/guide.md).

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
    with zero Java sources ([ADR 0004](https://github.com/DOHEX/nsh-camera-kit/blob/main/docs/adr/0004-android-camera2ndk-without-java.md))
    and a code-free manifest-only AAR.
  - **iOS & macOS**: shared pure-Rust `objc2-*` AVFoundation core with `UIView` / `NSView` +
    `AVCaptureVideoPreviewLayer`, iOS orientation tracking and logical `multiCam` defaults,
    macOS hotplug notifications, and default `NSCameraUsageDescription` / camera entitlement
    packaging metadata.
  - **Linux**: GTK4 preview widget and pure-Rust V4L2 capture behind a pluggable capture seam.
  - **Windows**: pure-Rust Media Foundation (`windows` crate) capture with USB webcam hotplug,
    Windows camera privacy authorization checks, hardware controls, and Direct2D
    `NativeComponent::draw` preview compositing underneath overlaid NSH controls
    ([ADR 0008](https://github.com/DOHEX/nsh-camera-kit/blob/main/docs/adr/0008-desktop-direct2d-and-v4l2-first.md)).
  - **Unsupported targets** (Web, GPUI, TUI, iOS Simulator): degrade deterministically without
    panicking, resolving `Camera.available()` to `false`.
- **`FakeCamera`**: dual-surface headless test double for both `nsh test` (`"nsh-camera-kit/camera"`)
  and Rust `cargo test` (`FakeCamera::push_frame`).

## Documentation, Examples & Verification

- [`docs/guide.md`](https://github.com/DOHEX/nsh-camera-kit/blob/main/docs/guide.md): minimal
  TSX and Rust quickstarts, platform support matrix, `CameraSession` lifecycle overview, error
  recovery guide, and headless verification commands.
- [`examples/camera-demo/Quickstart.tsx`](https://github.com/DOHEX/nsh-camera-kit/blob/main/examples/camera-demo/Quickstart.tsx)
  and [`examples/frame_consumer.rs`](https://github.com/DOHEX/nsh-camera-kit/blob/main/examples/frame_consumer.rs):
  minimal validated TSX preview and Rust Frame Consumer examples runnable without camera hardware.
- [`examples/camera-demo`](https://github.com/DOHEX/nsh-camera-kit/tree/main/examples/camera-demo):
  complete cross-platform Phase 1 demo app covering explicit authorization UX, device selection
  and hotplug, format picking, zoom/torch/EV/AF-AE lock, tap-to-focus reticle via
  `ViewfinderGeometry`, `Paused` freeze, `fit`/`mirrored`, error and interruption recovery, and
  a full headless `nsh test` suite.
- [`docs/performance/baselines.md`](https://github.com/DOHEX/nsh-camera-kit/blob/main/docs/performance/baselines.md):
  reproducible 720p/1080p synthetic frame-pipeline benchmark (`benches/frame_pipeline.rs`),
  opt-in physical-device measurement procedure, and initial recorded baselines.
- [`docs/testing/device-verification-checklist.md`](https://github.com/DOHEX/nsh-camera-kit/blob/main/docs/testing/device-verification-checklist.md):
  physical-device verification checklist for iOS, Android, macOS, Linux, Windows, and
  `nsh-scanner` dogfooding.
- [`CONTRIBUTING.md`](https://github.com/DOHEX/nsh-camera-kit/blob/main/CONTRIBUTING.md): local
  toolchain setup, verification commands, domain glossary, and contribution conventions.

## License

Licensed under the [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0).
