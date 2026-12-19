# Use NDK Camera2 in pure Rust on Android with a manifest-only AAR

The Android backend drives capture through `libcamera2ndk` (`ACameraManager`, `ACameraDevice`, `ACameraCaptureSession`) and `libmediandk` (`AImageReader`), renders into a stock Android `TextureView` created over JNI with `ANativeWindow_fromSurface`, implements UI callbacks via `nsh::proxy::implement`, and ships no custom `.java` classes. A static, code-free manifest-only AAR is still included solely to declare camera `<uses-feature android:required="false" />` until NSH supports feature entries in `[package.metadata.nsh.android]`.

## Considered Options

- **Java Camera2 in a committed AAR (as `nsh-scanner` ADR 0007 did)**: Supports `LEGACY` Camera1-HAL devices and already has emulator-tested Java code, but requires pinning a JDK, Android SDK, `javac`, `d8`, `javap` JNI signature checks, committed bytecode binaries, and hot-reload classloader workarounds.
- **No AAR at all**: Causes Android app stores to infer `android.hardware.camera` and `android.hardware.camera.autofocus` as required from the `CAMERA` permission, hiding apps from tablets and Chromebooks without a back camera.

## Consequences

- Android builds require only Cargo and the NDK—no JDK, `javac`, `d8`, or compiled bytecode in git.
- Frames arrive via `AImage` pointers directly in Rust without per-frame JNI `DirectByteBuffer` bridging.
- `LEGACY`-level Camera1-HAL devices are unsupported (API 26+ devices with `LIMITED` or higher HAL work); we will validate the NDK camera path early on an API 34 emulator before building out the full Android feature set.
