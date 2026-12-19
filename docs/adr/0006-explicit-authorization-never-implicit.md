# Keep camera authorization explicit and never prompt on session start

Starting a `CameraSession` never triggers an operating system permission dialog implicitly; if the app does not yet hold camera permission, `start()` fails deterministically with a distinct error distinguishing `NotDetermined`, `Denied`, and `Undeclared`. `nsh-camera-kit` still provides optional, explicit `Camera.authorization()` and `Camera.requestAuthorization()` functions so apps without a separate permissions crate can drive the prompt at the moment they choose.

## Considered Options

- **Auto-prompt when a view becomes active (the `nsh-scanner` model)**: Strips control of permission UX timing from the app, collides with navigation transitions, and forced synchronous-to-asynchronous thread workarounds inside `NativeComponent::set_prop`.
- **No permission API at all**: Forces pure TSX apps that only install `nsh-camera-kit` to add a second permissions crate or custom Rust code just to request camera access.

## Consequences

- Apps that use a dedicated permissions library (such as `nsh-permissions`) can ignore `Camera.requestAuthorization()` completely and simply start the session once granted.
- Every permission error path is explicit, synchronous to reason about, and free of hidden modal side effects during view mounting.
