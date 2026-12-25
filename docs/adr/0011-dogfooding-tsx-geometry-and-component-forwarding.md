# Expose TSX ViewfinderGeometry methods and per-platform native component registration

`ViewfinderGeometry` is exposed to TSX as a `#[class(interface)]` host object carrying all Rust coordinate projection methods (`uprightFrameSize`, `viewToNormalized`, `viewToNormalizedClamped`, `normalizedToView`, `normalizedToFrame`, `frameToNormalized`, `viewToFrame`, `frameToView`, `containsViewPoint`, `frameRectToView`, `viewRectToFrame`) alongside readonly property getters (`viewWidth`, `viewHeight`, `frameWidth`, `frameHeight`, `rotation`, `fit`, `mirrored`, `contentRect`), and Rust adds `ViewfinderGeometry::view_rect_to_frame` for projecting view-space regions into clamped `FrameRect` crops. In addition, the crate root exports per-platform `register_android_components`, `register_ios_components`, `register_linux_components`, `register_macos_components`, and `register_windows_components` helpers matching `nsh_platform_*::set_components` and `AppOptions.components`.

## Considered Options

- **Keep `onGeometryChange` as a plain data object in TSX**: Avoids exposing a host interface class, but forces every TSX caller building tap-to-focus reticles or scan overlays (such as `examples/camera-demo` and `nsh-scanner`) to duplicate `cover`/`contain`, rotation, and mirroring projection math by hand.
- **Rely solely on `nsh-cli` transitive `nsh.json` linking for native component registration**: Works for downstream `nshm` crates built by `nsh-cli` (`"exports": {}` + `"dependencies"`), but leaves standalone `cargo run` Rust hosts, native apps embedding `AppView` / `NshAppView` / `NshView`, and explicit Rust forwarders with no public entry point to register `CameraView`'s preview factory.

## Consequences

- TSX apps and Rust crates share a single `ViewfinderGeometry` projection implementation with zero duplicated aspect-fit, rotation, or mirroring math, while preserving backwards compatibility with callers reading fields directly.
- Downstream `nshm` crates using `nsh-cli` link `nsh-camera-kit` transitively via `nsh.json`, and standalone Rust hosts or embedding native apps can register `CameraView`'s preview factory in one call per platform.
- `nsh-camera-kit`'s native module declaration surface includes the `ViewfinderGeometry` interface methods alongside `ViewPoint`, `FramePoint`, and `FrameRect`, verified by `tests/camera.rs` and `examples/camera-demo/CameraView.test.tsx`.
