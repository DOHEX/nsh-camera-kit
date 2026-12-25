# 0011. TSX `ViewfinderGeometry` Interface Class and Host Native Component Registration

## Status

Accepted

## Context

Dogfooding `nsh-camera-kit` in `examples/camera-demo` and migrating `nsh-scanner` onto `nsh-camera-kit` uncovered two API boundary needs between Rust, TSX, and custom/downstream hosts:

1. **TSX projection parity for `ViewfinderGeometry`**: In Rust, `ViewfinderGeometry` exposed coordinate projection methods (`view_to_normalized`, `view_to_normalized_clamped`, `normalized_to_view`, `view_to_frame`, `frame_to_view`, `contains_view_point`, `frame_rect_to_view`, `view_rect_to_frame`, `upright_frame_size`). In TSX, `onGeometryChange` initially emitted a plain data object without those methods, forcing TSX callers building tap-to-focus reticles or overlays to re-implement cover/contain, rotation, and mirroring math by hand.
2. **Native component registration outside direct `nsh.json` app dependencies**:
   - When an app is built by `nsh-cli`, `nsh` intentionally relies on `nsh.json` (not `Cargo.toml`) to decide which `nshm` crates are linked and have their `#[native_components(<platform>)]` hooks invoked. A downstream `nshm` (such as `nsh-scanner`) can declare `{ "exports": {}, "dependencies": { "nsh-camera-kit": ... } }` in its own `nsh.json` beside `Cargo.toml` so `nsh-cli` links `nsh-camera-kit` and invokes its `#[native_components(<platform>)]` hooks automatically.
   - However, hosts that do not go through `nsh-cli` code generation — standalone Rust desktop binaries launched via `cargo run` (`src/main.rs` calling `run_app`), existing native apps embedding `AppView` / `NshAppView` / `NshView`, or downstream crates opting for explicit Rust forwarding without an `nsh.json` — receive no automatic component registration (`COMPONENTS` stays `None`). Because `#[native_components(<platform>)]` functions are private by default, such callers had no public entry point to register `CameraView`'s native preview factory.

## Decision

1. **Expose `ViewfinderGeometry` in TSX as a `#[class(interface)]` host object**:
   - Keep every field (`viewWidth`, `viewHeight`, `frameWidth`, `frameHeight`, `rotation`, `fit`, `mirrored`, `contentRect`) as readonly property getters so TypeScript generates `export interface ViewfinderGeometry` cleanly and preserves backwards compatibility with callers reading fields directly.
   - Expose all Rust projection methods (`uprightFrameSize`, `viewToNormalized`, `viewToNormalizedClamped`, `normalizedToView`, `normalizedToFrame`, `frameToNormalized`, `viewToFrame`, `frameToView`, `containsViewPoint`, `frameRectToView`, `viewRectToFrame`) directly on the `onGeometryChange` payload, and add `ViewfinderGeometry::view_rect_to_frame` in Rust for projecting view-space regions (such as `<ScanArea>`) into clamped raw `FrameRect` pixel crops.
2. **Export per-platform `register_*_components` functions from the crate root**:
   - Provide `register_android_components`, `register_ios_components`, `register_linux_components`, and `register_macos_components` (gated by `target_os`), matching `nsh_platform_*::set_components(fn(&Components))` and `AppOptions.components`.

## Consequences

- TSX apps (including `examples/camera-demo`) and Rust crates share a single projection implementation with zero duplicated aspect-fit, rotation, or mirroring math.
- Downstream `nshm` crates using `nsh-cli` can link `nsh-camera-kit` transitively via their own `nsh.json` (`"exports": {}` + `"dependencies"`) with zero platform-crate dependencies or manual forwarding.
- Standalone `cargo run` Rust apps and native apps embedding NSH can register `CameraView`'s preview factory directly in one call per platform without duplicating platform view code.
- `nsh-camera-kit`'s native module declaration surface now includes the `ViewfinderGeometry` interface methods alongside `ViewPoint`, `FramePoint`, and `FrameRect`, verified by `tests/camera.rs` and `examples/camera-demo/CameraView.test.tsx`.
