# Target the five native platforms without a web.host shim

The architecture targets the five native NSH platforms that support crate-registered `#[native_components(...)]`—iOS, Android, macOS, Windows, and Linux—plus a headless fake camera for `nsh test`, delivered in two phases (iOS, Android, macOS, and headless first; Windows and Linux next). Web is deferred rather than requiring apps to wire manual `web.host` JavaScript glue, and GPUI and TUI report the camera unavailable.

## Considered Options

- **Mobile-only (iOS + Android)**: Simpler short-term, but risks baking mobile-only assumptions (`facing` only, no device enumeration or hotplug) into the public API and breaking compatibility when desktop support lands.
- **Support Web in v1 via `web.host`**: NSH 0.10.x does not support `#[native_components(web)]`, so a web preview would require every app to manually wire `player.registerComponent` in a custom `web.host` script and diverge from the pure-Rust `nsh add` install model.
- **Block on upstream NSH `HostStream` (`#1465`) or Web native components**: Delays shipping a working native camera until upstream accepts and releases new core extension points.

## Consequences

- Public APIs must model desktop realities (named devices, hotplug, busy cameras) alongside mobile ergonomics (`facing`) from day one.
- Generic upstream NSH gaps encountered along the way can still be contributed back as small independent PRs without blocking releases of this crate.
