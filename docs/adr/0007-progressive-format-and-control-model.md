# Use a two-tier progressive format and control model with multi-cam default on iOS

`CameraDevice` exposes real hardware capabilities and supported `CameraFormat` lists (`width`, `height`, `minFps`, `maxFps`), paired with both a built-in constraint matcher for zero-boilerplate setup and exact format/FPS/lens selection for advanced callers. Runtime controls on `CameraSession` cover zoom, torch (with level where supported), focus/exposure modes, normalized point-of-interest (`focusAt` / `exposeAt`), exposure bias (EV), and stabilization; `<CameraView>` owns presentation (`fit` and `mirrored`). On iOS, default rear selection prefers logical multi-camera composites (`builtInTripleCamera` / `builtInDualWideCamera`) for automatic close-range macro switching, falling back to `builtInWideAngleCamera`, while callers can still select any single physical lens explicitly.

## Considered Options

- **Three fixed presets (`low` / `medium` / `high`) without `CameraFormat` discovery**: Too restrictive for a general-purpose camera kit serving diverse workloads (60 fps tracking, high-res OCR, desktop video).
- **Full manual camera controls (manual ISO, shutter speed, white balance, manual lens focus distance) in v1**: Highly fragmented across Windows Media Foundation and Linux PipeWire; better added later as a capability-gated extension.
- **Hardcode iOS to `builtInWideAngleCamera` (the `nsh-scanner` ADR 0011 choice)**: Preserves uniform 1.0x zoom baseline across iPhones, but leaves Pro models unable to focus at close range (~15 cm) without manual zoom.

## Consequences

- Callers must read `minZoom` / `maxZoom` (and optical switch factors) from the active device rather than assuming `1.0` is the minimum zoom on multi-cam iPhones.
- Apps build their own tap-to-focus gesture and reticle animation on top of `ViewfinderGeometry` + `session.focusAt(...)` instead of being locked into a hardcoded focus timeout.
