# 0011. TSX `ViewfinderGeometry` Interface Class and Downstream Native Component Forwarding

## Status

Accepted

## Context

Dogfooding `nsh-camera-kit` in `examples/camera-demo` and migrating `nsh-scanner` onto `nsh-camera-kit` uncovered two API boundary gaps between Rust and TSX / downstream `nshm` crates:

1. **TSX projection parity for `ViewfinderGeometry`**: In Rust, `ViewfinderGeometry` exposed coordinate projection methods (`view_to_normalized`, `view_to_normalized_clamped`, `normalized_to_view`, `view_to_frame`, `frame_to_view`, `contains_view_point`, `frame_rect_to_view`, `view_rect_to_frame`, `upright_frame_size`). In TSX, `onGeometryChange` initially emitted a plain data object without those methods, forcing TSX callers building tap-to-focus reticles or overlays to re-implement cover/contain, rotation, and mirroring math by hand.
2. **Transitive native component registration for downstream `nshm` crates**: `nsh-cli` merges `[package.metadata.nsh.*]` across all transitive Cargo dependencies via `cargo metadata`, so downstream crates like `nsh-scanner` automatically inherit `nsh-camera-kit`'s Android permissions, manifest-only AAR, and Apple `Info.plist`/entitlements. However, `nsh-cli` invokes `#[native_components(<platform>)]` entry points only on crates listed directly in an app's `nsh.json`, not on transitive Cargo dependencies. When `nsh-scanner` embeds `nsh_camera_kit::camera_view()` without the app listing `nsh-camera-kit` directly in `nsh.json`, the platform registry never receives `CameraView`'s native component unless `nsh-scanner` can forward registration to `nsh-camera-kit`.

## Decision

1. **Expose `ViewfinderGeometry` in TSX as a `#[class(interface)]` host object**:
   - Keep every field (`viewWidth`, `viewHeight`, `frameWidth`, `frameHeight`, `rotation`, `fit`, `mirrored`, `contentRect`) as readonly property getters so TypeScript generates `export interface ViewfinderGeometry` cleanly and preserves backwards compatibility with callers reading fields directly.
   - Expose all Rust projection methods (`uprightFrameSize`, `viewToNormalized`, `viewToNormalizedClamped`, `normalizedToView`, `normalizedToFrame`, `frameToNormalized`, `viewToFrame`, `frameToView`, `containsViewPoint`, `frameRectToView`, `viewRectToFrame`) directly on the `onGeometryChange` payload, and add `ViewfinderGeometry::view_rect_to_frame` in Rust for projecting view-space regions (such as `<ScanArea>`) into clamped raw `FrameRect` pixel crops.
2. **Export per-platform `register_*_components` functions from the crate root**:
   - Provide `register_android_components`, `register_ios_components`, `register_linux_components`, and `register_macos_components` (gated by `target_os`) so downstream `nshm` crates composing `camera_view()` can call them inside their own `#[native_components(<platform>)]` hooks without duplicating any platform view implementation.

## Consequences

- TSX apps (including `examples/camera-demo`) and Rust crates share a single projection implementation with zero duplicated aspect-fit, rotation, or mirroring math.
- Downstream `nshm` crates (starting with `nsh-scanner`) can depend on `nsh-camera-kit` as a normal Cargo dependency, drop all duplicated camera/preview native code, and forward native component registration in a few lines per platform.
- `nsh-camera-kit`'s native module declaration surface now includes the `ViewfinderGeometry` interface methods alongside `ViewPoint`, `FramePoint`, and `FrameRect`, verified by `tests/camera.rs` and `examples/camera-demo/CameraView.test.tsx`.
