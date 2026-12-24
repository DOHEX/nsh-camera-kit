# Changelog

All notable changes to `nsh-camera-kit` are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate follows
[Semantic Versioning](https://semver.org/) as Cargo applies it before 1.0: a
change of the minor version (`0.1` → `0.2`) may break, a patch release does not.

## [Unreleased]

## [0.1.0] - 2026-12-24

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
