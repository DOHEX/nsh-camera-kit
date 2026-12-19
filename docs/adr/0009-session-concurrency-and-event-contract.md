# Expose CameraSession state via snapshot getters and events, never stealing hardware

`CameraSession` exposes state through synchronous snapshot getters (`state`, `device`, `format`, `zoom`, `torch`) paired with `session.on(event, listener)` subscriptions rather than returning NSH `Signal` accessors directly, because synchronous NSH `#[class]` getters execute in the JS turn outside the core reactive graph and panic if reading signals. Competing `CameraSession` instances targeting the same hardware fail deterministically with `EBUSY` instead of silently stealing capture, and discrete hardware controls unsupported by the active device (such as enabling `torch` without a flash) fail with `ERR_UNSUPPORTED` rather than succeeding as silent no-ops, while continuous parameters (`zoom`, `exposureBias`) clamp to hardware bounds and return the applied value.

## Considered Options

- **Silent no-op on unsupported discrete controls (as `nsh-scanner` did for `torch`)**: Simpler for a single-purpose scanner view, but hides real failures from general-purpose camera apps that need to reflect hardware state accurately.
- **Silently displace an earlier `CameraSession` when another opens the same device**: Masks lifecycle leaks in apps and produces hard-to-diagnose flicker.

## Consequences

- Matches NSH's own `SpeechSession` and `RichEditorSession` event/snapshot idioms.
- Multiple `<CameraView>` mounts bound to the *same* `CameraSession` (such as during navigation transitions) hand off preview rendering cleanly without restarting hardware, while independent sessions stay strictly isolated.
