# Decouple CameraSession from an optional CameraView preview surface

`CameraSession` (exposed as a Rust handle and an NSH `#[class]` implementing `JsValue`, following `nsh-base`'s `RichEditorSession` pattern) owns the camera device, format configuration, runtime controls, lifecycle, and Rust `Frame Consumer` registrations. `<CameraView session={session} />` is an optional preview sink that displays the session's live feed inside an NSH layout and computes `Viewfinder Geometry`.

## Considered Options

- **View-owns-Camera (the `nsh-scanner` model)**: Mounting `<CameraView>` opens the hardware internally, which forced awkward context/string indirection to attach Rust frame consumers, prevented headless frame capture or custom rendering, and forced hardware restarts whenever a view remounted across routes or layouts.
- **Session-only with no `<CameraView>`**: In NSH 0.10.x, `<Video>` does not yet support live `HostStream` (`longbridge/nsh#1465`), `<Image>` requires full-frame CPU RGBA copies, and `<Canvas>` is 2D vector replay—so omitting `<CameraView>` would force every app to re-implement five platform `NativeComponent`s.

## Consequences

- Rust crates such as `nsh-scanner` attach directly via `session.on_frame(...)` with no string registries or context plumbing, and sessions can run headless or survive `<CameraView>` unmounts (e.g., PiP or fullscreen transitions).
- If upstream NSH lands `HostStream` / `<Video srcObject>` (`#1465`), `<CameraView>` can adopt it internally where advantageous (such as GPUI, desktop, or web) without breaking callers.
