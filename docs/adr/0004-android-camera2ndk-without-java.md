# Use NDK Camera2 in pure Rust on Android with a manifest-only AAR

The Android backend drives capture through `libcamera2ndk` (`ACameraManager`, `ACameraDevice`, `ACameraCaptureSession`) and `libmediandk` (`AImageReader`), renders into a stock Android `TextureView` created over JNI with `ANativeWindow_fromSurface`, implements UI callbacks via `nsh::proxy::implement`, and ships no custom `.java` classes. A static, code-free manifest-only AAR is still included solely to declare camera `<uses-feature android:required="false" />` until NSH supports feature entries in `[package.metadata.nsh.android]`.

## Considered Options

- **Java Camera2 in a committed AAR (as `nsh-scanner` ADR 0007 did)**: Supports `LEGACY` Camera1-HAL devices and already has emulator-tested Java code, but requires pinning a JDK, Android SDK, `javac`, `d8`, `javap` JNI signature checks, committed bytecode binaries, and hot-reload classloader workarounds.
- **No AAR at all**: Causes Android app stores to infer `android.hardware.camera` and `android.hardware.camera.autofocus` as required from the `CAMERA` permission, hiding apps from tablets and Chromebooks without a back camera.

## Consequences

- Android builds require only Cargo and the NDK—no JDK, `javac`, `d8`, or compiled bytecode in git.
- Frames arrive via `AImage` pointers directly in Rust without per-frame JNI `DirectByteBuffer` bridging.
- `LEGACY`-level Camera1-HAL devices are unsupported (API 26+ devices with `LIMITED` or higher HAL work); we will validate the NDK camera path early on an API 34 emulator before building out the full Android feature set.

## Spike Findings (#3)

The spike (`src/android/`, `examples/android-spike`) proved the path end to end on an Android API 34 `google_apis` x86_64 emulator with `-camera-back emulated` and on a physical Xiaomi 14 (API 37): live preview in a JNI-created `TextureView`, `YUV_420_888` frames from `AImageReader`, and a teardown that returns every NDK and JNI handle. The constraints below bind the full backend (#9).

- **Linking**: `ndk-sys` 0.6 carries the Camera2 NDK bindings, but its features link only `libmediandk` and `libnativewindow`; `build.rs` adds `cargo::rustc-link-lib=dylib=camera2ndk` on Android. The linker drops a `NEEDED` entry whose symbols nothing references, so `android/check-link.sh` builds the crate as a `cdylib` with `-C link-dead-code` and asserts `libcamera2ndk.so` and `libmediandk.so` are linked.
- **`SurfaceTextureListener` through `nsh::proxy::implement`**: `onSurfaceTextureDestroyed` returns a primitive `boolean`, so the proxy answers a boxed `Boolean.TRUE`; `None` throws a `NullPointerException` in Java. The component detaches the listener in `destroy` before the proxy drops.
- **Teardown order**: stop the repeating request, close the `ACameraCaptureSession` and wait for `onClosed` (bounded at 3 s), then unregister the image listener before `AImageReader_delete`, then close the device. The callback contexts live in one boxed registration block that outlives every NDK object referencing it. Per-type live-handle counters report zero after stop on both devices.
- **Frame layout varies by device**: the emulator delivers planar chroma (pixel stride 1, row stride 320 at 640×480); the Xiaomi 14 delivers interleaved semi-planar chroma (pixel stride 2, row stride 640) whose U and V planes are 153 599 bytes, one byte short of `rowStride × height / 2`. `Frame` (#7) must derive the semi-planar versus planar view from the reported strides and bound every chroma read by the plane length, never by `rowStride × rows`.
- **Hardware levels**: both cameras report `INFO_SUPPORTED_HARDWARE_LEVEL_3`; the emulated back camera's id is `"1"` and the phone's is `"0"`, so device selection reads `LENS_FACING` and never assumes an id.
- **Packaging**: `android/nsh-camera-kit.aar` holds only `AndroidManifest.xml`, zipped at a fixed date by `android/build-aar.sh` without a JDK; `aapt2 dump xmltree` of an APK from `nsh package --target android` shows `android.permission.CAMERA` and the three camera features with `android:required="false"` (`android/check-apk-manifest.sh`).
- **Test harness**: `nsh test --target android` runs the app in the shared development host `com.longbridge.nsh.host`, which `nsh test` installs itself, so `android/run-emulator-test.sh` grants `CAMERA` with a `pm grant` loop while the test runs; the spike never prompts.
- **Local emulator on Intel Macs**: on a Raptor Lake host the API 34 x86_64 kernel panics under HVF in `delay_halt_tpause` (WAITPKG), and the bundled QEMU accepts neither `-cpu host` nor removing `waitpkg`. Only TCG (`ANDROID_I_WANT_MY_TCG=yes -accel off`) boots, taking over 25 minutes, with `system_server` watchdog restarts, failed `adb install`, and app start-up beyond 30 s. Local verification uses a physical device (`nsh test --target android --device <serial>`); the emulator run belongs to Linux CI with KVM.
