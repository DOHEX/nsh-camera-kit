# Render Windows previews with Direct2D draw and start Linux capture on V4L2

On Windows, `<CameraView>` renders through `NativeComponent::draw(&ID2D1DeviceContext)` backed by Media Foundation rather than a child `HWND` (`window()`), because NSH child windows sit above all NSH-drawn elements and would obscure overlaid UI controls. On Linux, Phase 2 capture starts with pure-Rust V4L2 rendered via GTK4 (`NativeComponent::widget()`), keeping an internal capture trait so PipeWire + XDG Camera Portal can be added later without breaking the public API.

## Considered Options

- **Windows child `HWND` (EVR / DXGI swapchain)**: Simpler zero-copy presentation, but breaks overlaid NSH children (buttons, scan masks, focus reticles).
- **Linux PipeWire + XDG Camera Portal from day one**: Supports Flatpak sandboxes and multi-app camera sharing, but requires `libpipewire-0.3-dev` and `libclang` (`bindgen`) on top of NSH's own GTK4 build dependencies.

## Consequences

- Windows previews composite cleanly underneath arbitrary NSH overlays with zero C/C++ build dependencies.
- Linux builds stay pure Cargo beyond NSH's existing GTK4 requirement, while accepting V4L2's single-reader `EBUSY` limitation and non-Flatpak scope until the PipeWire backend lands.
