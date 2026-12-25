# nsh-camera-kit Developer Guide

This guide helps you decide whether a target platform is supported, show a live `CameraView` from TSX, consume borrowed `Frame`s from Rust without blocking capture, and handle the full `CameraSession` lifecycle and error recovery paths.

## Platform Support Matrix

| Target | Status | Backend & Preview Surface | Key Platform Constraints & Metadata |
| --- | --- | --- | --- |
| **Android** | Implemented | Pure-Rust NDK Camera2 (`libcamera2ndk` + `AImageReader`) and stock `TextureView` with a code-free manifest-only AAR (`android/nsh-camera-kit.aar`) | Supports `LIMITED`, `FULL`, and `LEVEL_3` Camera2 hardware levels. `LEGACY` (Camera1-HAL) devices are unsupported. `CAMERA` permission and AAR packaging are declared via `[package.metadata.nsh.android]`. |
| **iOS** | Implemented | Shared `objc2-*` AVFoundation capture core with `UIView` + `AVCaptureVideoPreviewLayer`, interface orientation tracking, and logical `multiCam` defaults | Requires `NSCameraUsageDescription` in `Info.plist` (provided by `[package.metadata.nsh.ios.infoPlist]`; missing metadata surfaces `Authorization::Undeclared` / `ERR_PERMISSION_UNDECLARED`). Physical devices only; iOS Simulator resolves unavailable. |
| **macOS** | Implemented | Shared `objc2-*` AVFoundation capture core with `NSView` + `AVCaptureVideoPreviewLayer` and hotplug notifications | Requires `NSCameraUsageDescription` and the `com.apple.security.device.camera` sandbox entitlement (provided by `[package.metadata.nsh.macos.*]`). |
| **Linux** | Implemented | Pure-Rust V4L2 capture behind an internal pluggable capture trait with a GTK4 preview widget | Single-reader V4L2 kernel exclusion (`EBUSY` if another process or session holds `/dev/video*`), requires user access to `/dev/video*` (typically the `video` group), and targets native/non-Flatpak environments until a PipeWire + XDG Camera Portal provider is added behind the Linux capture seam. |
| **Windows** | Implemented | Pure-Rust Media Foundation (`IMFSourceReader`, `windows` crate) capture + Direct2D `NativeComponent::draw(&ID2D1DeviceContext)` compositing (ADR 0008) | Honors Windows camera privacy settings (`EACCES`), maps exclusive preemption/sharing conflicts to `EBUSY` and unplugged devices to `ENOENT`, delivers USB hotplug notifications via `CM_Register_Notification`, and renders previews without a child `HWND` so NSH overlays composite cleanly above video. |
| **Web, GPUI, TUI, iOS Simulator, headless (no `FakeCamera`)** | Unavailable | Deterministic no-op fallback | Never panics: `Camera.available()` resolves `false`, `Camera.devices()` resolves `[]`, `Camera.authorization()` resolves `unavailable`, `CameraSession.start()` rejects with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, and `<CameraView>` renders an empty container while keeping overlaid children interactive. |

For custom standalone `cargo run` Rust hosts or native apps embedding NSH, call the platform registration helper exported from the crate root (`register_android_components`, `register_ios_components`, `register_linux_components`, `register_macos_components`, or `register_windows_components`).

---

## Minimal TSX Quickstart

A complete, headlessly verified version of this walkthrough lives in [`examples/camera-demo/Quickstart.tsx`](../examples/camera-demo/Quickstart.tsx).

### 1. Add the module to `nsh.json`

```json
{
  "dependencies": {
    "nsh-camera-kit": "^0.1.0"
  }
}
```

### 2. Check availability, request `Authorization` on a user action, attach `CameraView`, and close on cleanup

Starting a `CameraSession` never triggers an OS permission prompt implicitly (ADR 0006). Check `Camera.available()` and `Camera.authorization()` first, and call `Camera.requestAuthorization()` only in response to an explicit user action:

```tsx
import { cleanup, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  Camera,
  CameraSession,
  CameraView,
  type Authorization,
  type CameraSessionState,
} from "nsh-camera-kit";
import { Window } from "nsh/desktop";

export function Quickstart() {
  const session = new CameraSession({ facing: "back", pauseInBackground: true });
  const available = signal<boolean | null>(null);
  const authorization = signal<Authorization>("notDetermined");
  const sessionState = signal<CameraSessionState>(session.state);
  const errorMessage = signal<string | null>(null);

  const stopState = session.on("state", (event) => {
    sessionState.set(event.state);
  });
  const stopError = session.on("error", (event) => {
    errorMessage.set(`${event.code}: ${event.message}`);
  });

  cleanup(() => {
    stopState();
    stopError();
    void session.close();
  });

  const startLiveCapture = async () => {
    errorMessage.set(null);
    try {
      await session.start();
    } catch (error: unknown) {
      const code =
        typeof error === "object" && error !== null && "code" in error
          ? String((error as { code?: unknown }).code)
          : "EIO";
      errorMessage.set(code);
    }
  };

  void (async () => {
    const isAvailable = await Camera.available();
    available.set(isAvailable);
    if (!isAvailable) {
      return;
    }
    const auth = await Camera.authorization();
    authorization.set(auth);
    if (auth === "granted") {
      await startLiveCapture();
    }
  })();

  const requestAccess = () => {
    void (async () => {
      const next = await Camera.requestAuthorization();
      authorization.set(next);
      if (next === "granted") {
        await startLiveCapture();
      }
    })();
  };

  return (
    <View class="flex-1 gap-3 bg-background p-4">
      <Text>{`available=${String(available())}|auth=${authorization()}|state=${sessionState()}`}</Text>
      {() => {
        if (available() === false) {
          return <Text>Camera is unavailable on this platform.</Text>;
        }
        if (authorization() !== "granted") {
          return (
            <Button onPress={requestAccess}>
              <Text>Allow Camera</Text>
            </Button>
          );
        }
        return (
          <View class="flex-1 gap-2">
            <CameraView
              session={session}
              fit="cover"
              mirrored="auto"
              class="flex-1 rounded-lg bg-black"
            />
            <Button onPress={() => void session.stop()}>
              <Text>Stop</Text>
            </Button>
          </View>
        );
      }}
      {() => (errorMessage() ? <Text>{errorMessage()}</Text> : null)}
    </View>
  );
}

mount(() => <Window id="main">{Quickstart}</Window>);
```

`CameraSession` also implements `dispose()` and `Symbol.dispose` in TSX/JS, and unmounting all `<CameraView>` elements does not stop capture—call `session.stop()` or `session.close()` when capture is no longer needed.

---

## Rust Frame Consumer Quickstart

A standalone, compilable Rust example lives in [`examples/frame_consumer.rs`](../examples/frame_consumer.rs).

### Registering a Frame Consumer and keeping the subscription alive

`CameraSession::on_frame` (and `on_frame_with` for decimation or preferred pixel format hints) returns a `#[must_use]` `FrameSubscription`. Dropping `FrameSubscription` immediately unregisters the consumer, so bind it to a variable or store it in your state for as long as you want frames:

```rust
let roi_slot = Arc::new(Mutex::new(RoiWorkerSlot::new(160, 120)));
let roi_for_callback = roi_slot.clone();

let frame_sub = session.on_frame(move |frame| {
    let Ok(mut slot) = roi_for_callback.try_lock() else {
        return;
    };
    let crop_w = slot.width.min(frame.width());
    let crop_h = slot.height.min(frame.height());
    let rect = FrameRect::new(
        (frame.width() - crop_w) / 2,
        (frame.height() - crop_h) / 2,
        crop_w,
        crop_h,
    );
    let needed = (crop_w * crop_h) as usize;
    let _has_native_luma = frame.luma_plane().is_some();
    let _ = frame.crop_luma_into(rect, &mut slot.luma[..needed]);
});

session.start().await?;
// ...
frame_sub.unsubscribe();
session.close().await;
```

### Callback lifetime and avoiding capture stalls

1. **Borrowed lifetime (`&Frame<'_>`)**: Each `Frame` is lent synchronously on the platform capture thread and reclaimed immediately when your callback returns (ADR 0003). `nsh-camera-kit` performs zero hidden full-frame copies and owns no consumer queue.
2. **Never block the capture thread**: Do not run decoding, OCR, ML inference, disk I/O, or unbounded locks inside `on_frame`. Use `try_lock()` (or a lock-free latest-slot / bounded channel), reuse a pre-allocated scratch buffer, copy only the region you need via `frame.crop_luma_into(...)` (or read `frame.luma_plane()` in place when present), and drop the frame immediately if your worker is still busy.
3. **Cross-thread events in standalone Rust and downstream `nshm` workers**: Inside an NSH engine, `Camera::on_devices_change` and `CameraSession::on_event` (plus `on_state`, `on_error`, `on_interrupted`, `on_controls`) marshal events onto the engine thread so callbacks can capture `!Send` NSH signals. Outside an NSH engine, use `Camera::device_events()` and `CameraSession::events()`, which return a thread-safe `EventReceiver<T>` delivering cross-thread backend events in FIFO order via `next().await`, `recv()`, `recv_timeout()`, or `try_recv()` with no callback re-entrancy hazards. Dropping the receiver or calling `unsubscribe()` / `close()` immediately stops subsequent notifications.

---

## CameraSession Lifecycle Overview

```text
           start()                 capture ready
   Idle ────────────► Starting ───────────────────► Running
    ▲                    │                             │ ▲
    │ stop() / error     │ stop() / error      pause() │ │ resume() / start()
    │                    ▼                             ▼ │
    ├────────────────── Idle                        Paused
    │                    ▲                             │
    │                    │ OS / background             │ OS / background
    │                    │ interruption                │ interruption
    │                    ▼                             ▼
    └────────────── Interrupted ◄──────────────────────┘
                         │
                         │ interruption ends / foreground return
                         ▼
                 Running or Paused (restores pre-interruption state
                 and applies any pending switchDevice() / configure())

   Any state ── close() / dispose() / Drop ──► Closed (terminal; cannot restart)
```

| State | Hardware & Lease | Frame Lending | Preview & Notes |
| --- | --- | --- | --- |
| **`Idle`** | Released; no device lease held | None | Initial state and state after `stop()` or recoverable capture error. Calling `start()` opens hardware again. |
| **`Starting`** | Acquiring device lease and opening capture pipeline | None | Transient async startup state. Calling `stop()`, `close()`, or `switchDevice()` supersedes the in-flight start safely via generation counters. |
| **`Running`** | Active capture and exclusive device lease | Active | Live preview renders when a `<CameraView>` is attached; `on_frame` lends frames continuously. |
| **`Paused`** | Warm capture retained; device lease still held | Stopped immediately | Attached `<CameraView>` holds its current picture without copying frame history; `resume()` or `start()` restarts frame lending without reopening hardware. |
| **`Interrupted`** | Released when suspended for app backgrounding; held by OS during system interruption | Stopped | Entered when `pauseInBackground` is `true` and the app moves to background, or when the OS interrupts capture (e.g., phone call, split-view camera conflict). Recovers automatically to the pre-interruption `Running` or `Paused` state when foregrounded or when the system interruption ends—including applying any `switchDevice()` accepted while interrupted. |
| **`Closed`** | Permanently released | None | Terminal state entered via `close()`, JS `dispose()` / `Symbol.dispose`, or dropping the last Rust `CameraSession` handle. Subsequent `start()` / control calls fail with `EIO`; create a new `CameraSession` to capture again. |

### Decoupled preview detachment and hardware release

- **Preview detachment**: `CameraSession` owns hardware independently of `<CameraView>` (ADR 0005). Unmounting a `<CameraView>` detaches only the preview surface while capture and Rust Frame Consumers continue running. Mounting a second `<CameraView>` for the same `CameraSession` (for example during navigation transitions) hands off preview rendering without restarting capture.
- **Hardware release**: Always call `session.stop()` when leaving a camera screen if you plan to reuse the session, or `session.close()` (in `cleanup(...)` in TSX, or `session.close().await` / `drop(session)` in Rust) to release the camera immediately. Dropping the last Rust `CameraSession` handle or disposing a JS `CameraSession` releases capture synchronously.

---

## Error Recovery Advice

| Error Code | `CameraErrorKind` | Typical Cause | Recommended Recovery |
| --- | --- | --- | --- |
| `EACCES` | `notDetermined` | `session.start()` was called before requesting camera permission | Show an explicit UI explanation/button and call `Camera.requestAuthorization()`, then retry `session.start()` once `granted`. |
| `EACCES` | `denied` / `restricted` | User denied permission or parental/device policy restricts camera use | Do not loop `requestAuthorization()`. For `denied`, direct the user to system app settings (e.g. `AppSettings.open()` on mobile); for `restricted`, explain that system policy blocks camera access. |
| `ERR_PERMISSION_UNDECLARED` | `undeclared` | Missing `NSCameraUsageDescription` / macOS camera entitlement / Android manifest permission | Fix app packaging metadata (or ensure `nsh-camera-kit`'s crate metadata is linked into the app bundle) and rebuild. |
| `ENOENT` | `deviceNotFound` | Explicit `deviceId` does not exist, active external camera was unplugged mid-session, or target disappeared before interruption recovery | Session returns to `Idle` and releases hardware. Refresh `Camera.devices()` (or observe `onDevicesChange`), pick a remaining available device (or clear `deviceId` to use facing/default selection), and call `session.start()`. |
| `EBUSY` | `busy` | Another `CameraSession` in this app (or another process on Linux V4L2) already holds the device | Close or stop the competing `CameraSession` (or switch to a different device), then retry `session.start()`. `nsh-camera-kit` never silently steals hardware (ADR 0009). |
| `ERR_UNSUPPORTED` | `unsupported` | Requested discrete control (`setTorch`, `setTorchLevel`, `focusAt`, `exposeAt`, `setExposureBias`) or explicit `CameraFormat` / `fps` is unsupported by the active `CameraDevice` | Gate control UI using `CameraDevice` capability fields (`hasTorch`, `supportsTorchLevel`, `supportsFocusPoint`, `supportsExposurePoint`, `exposureBiasRange`, `supportsStabilization`) and select formats from `device.formats`. |
| `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` | `unavailable` | Running on Web, GPUI, TUI, iOS Simulator, or a host with no camera backend | Check `Camera.available()` on load and render a graceful fallback (such as file upload or manual entry). |
| `EINVAL` | `invalidArgument` | Non-finite number or out-of-range normalized point outside `[0.0, 1.0]`, or invalid `Frame` / `FrameRect` bounds | Validate coordinates and dimensions before invoking focus/exposure or frame pixel helpers. |
| `EIO` | `io` | Session is already `Closed`, a transition was superseded, or the OS capture pipeline failed at runtime | Check `session.state`. If `Closed`, create a new `CameraSession`. If `Idle` after a runtime pipeline error, allow the user to retry `session.start()`. |

---

## Validating the Examples Without Hardware

Both quickstart examples are validated against the repository's pinned toolchain (`rust-toolchain.toml`: Rust `1.100.1`, NSH `0.11`) without opening a physical camera:

```bash
# 1. Validate the Rust Frame Consumer example (builds & runs against FakeCamera)
cargo run --example frame_consumer

# 2. Enforce formatting, lints, comment ratchet, and full Rust test suite
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# 3. Validate the minimal TSX quickstart (typecheck + headless FakeCamera test)
cd examples/camera-demo
nsh check
nsh test Quickstart.test.tsx
```
