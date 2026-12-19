use nsh_core::prelude::*;

/// The camera subsystem entry point for availability, device discovery, and authorization.
#[module]
pub struct Camera;

#[module]
impl Camera {
    /// Resolves with whether live camera capture is available on the current platform.
    ///
    /// Resolves `false` without panicking on unsupported targets (Web, GPUI, TUI, and
    /// headless runs without an active fake camera).
    pub async fn available() -> bool {
        false
    }
}
