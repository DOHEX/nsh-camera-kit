# Changelog

All notable changes to `nsh-camera-kit` are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate follows
[Semantic Versioning](https://semver.org/) as Cargo applies it before 1.0: a
change of the minor version (`0.1` → `0.2`) may break, a patch release does not.

## [Unreleased]

## [0.1.0] - 2026-12-19

### Added

- Walking-skeleton `nsh-camera-kit` native module (`nshm`) exporting `Camera.available()`,
  stable error code constants (`EACCES`, `EBUSY`, `EIO`, `ENOENT`,
  `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, `ERR_PERMISSION_UNDECLARED`, `ERR_UNSUPPORTED`)
  in Rust and via `CameraErrorCodes` in TSX, and `#[non_exhaustive]` Rust error types
  (`CameraError`, `CameraErrorKind`).
