# Scope v1 to preview, controls, viewfinder geometry, and Rust frame lending

`nsh-camera-kit` v1 provides only the in-layout live camera preview, hardware controls, bidirectional viewfinder coordinate projection, Rust frame lending, and a headless fake camera. UI overlays (such as scan areas or shutter chrome) and vision algorithms (barcode decoding, OCR, ML) stay in downstream consumers like `nsh-scanner`; in-app still photo capture is deferred to a later milestone, and video/audio recording is out of scope.

## Considered Options

- **Include still photo capture in v1**: Would make the crate immediately useful to pure TSX apps for custom photo screens, but adds full-resolution still capture pipelines (`AVCapturePhotoOutput`, Camera2 JPEG surfaces, EXIF/orientation) before the core preview and frame substrate is proven with `nsh-scanner`.
- **Full VisionCamera-style photo + video/audio recording**: Pulls in microphone permissions, audio session interruptions, codecs, and muxers across five platforms—too large a surface for a lean community `nshm`.
- **Omit viewfinder coordinate geometry**: Forces every vision consumer (barcode, OCR, face boxes) to re-implement aspect-fill cropping, rotation, and front-camera mirroring from raw dimensions and easily drift from the native preview.

## Consequences

- Pure TSX apps without a companion Rust consumer can render a live controlled preview in v1, but cannot save still photos until the next milestone.
- `nsh-scanner` keeps `<ScanArea>`, its mask, decoding, and barcode deduplication, delegating only the camera layer and geometry math to `nsh-camera-kit`.
