use std::fmt;

use nsh_core::prelude::{JsError, PropEnum, module};

/// Error code reported when camera authorization is not determined or has been denied.
pub const EACCES: &str = "EACCES";

/// Error code reported when the requested camera device is held by another session or application.
pub const EBUSY: &str = "EBUSY";

/// Error code reported when a caller passes an invalid or out-of-range argument.
pub const EINVAL: &str = "EINVAL";

/// Error code reported when a camera hardware or capture pipeline failure occurs.
pub const EIO: &str = "EIO";

/// Error code reported when an explicit camera device ID is missing or unplugged.
pub const ENOENT: &str = "ENOENT";

/// Error code reported when live camera capture is unavailable on the current platform or device.
pub const ERR_FEATURE_UNAVAILABLE_ON_PLATFORM: &str = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";

/// Error code reported when required camera permission metadata or entitlements are undeclared.
pub const ERR_PERMISSION_UNDECLARED: &str = "ERR_PERMISSION_UNDECLARED";

/// Error code reported when a requested discrete hardware control is unsupported by the active device.
pub const ERR_UNSUPPORTED: &str = "ERR_UNSUPPORTED";

/// Categorized reason a camera operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PropEnum)]
#[non_exhaustive]
pub enum CameraErrorKind {
    /// Camera authorization has not yet been requested (`EACCES`).
    NotDetermined,
    /// Camera authorization was denied or restricted (`EACCES`).
    Denied,
    /// Camera usage description, permission, or entitlement is missing from app metadata (`ERR_PERMISSION_UNDECLARED`).
    Undeclared,
    /// The requested camera device is currently held by another session or application (`EBUSY`).
    Busy,
    /// The requested camera device could not be found or was unplugged (`ENOENT`).
    DeviceNotFound,
    /// Live camera capture is unavailable on this platform or device (`ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`).
    Unavailable,
    /// The requested discrete hardware control is unsupported by the active camera device (`ERR_UNSUPPORTED`).
    Unsupported,
    /// A caller passed an invalid or out-of-range argument (`EINVAL`).
    InvalidArgument,
    /// A hardware or capture session I/O failure occurred (`EIO`).
    Io,
}

impl CameraErrorKind {
    /// Returns the stable error code string corresponding to this failure category.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotDetermined | Self::Denied => EACCES,
            Self::Undeclared => ERR_PERMISSION_UNDECLARED,
            Self::Busy => EBUSY,
            Self::DeviceNotFound => ENOENT,
            Self::Unavailable => ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,
            Self::Unsupported => ERR_UNSUPPORTED,
            Self::InvalidArgument => EINVAL,
            Self::Io => EIO,
        }
    }

    /// Returns the stable camelCase discriminator for this failure category.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotDetermined => "notDetermined",
            Self::Denied => "denied",
            Self::Undeclared => "undeclared",
            Self::Busy => "busy",
            Self::DeviceNotFound => "deviceNotFound",
            Self::Unavailable => "unavailable",
            Self::Unsupported => "unsupported",
            Self::InvalidArgument => "invalidArgument",
            Self::Io => "io",
        }
    }
}

/// An error returned by `nsh-camera-kit` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CameraError {
    kind: CameraErrorKind,
    message: String,
}

impl CameraError {
    /// Creates a new [`CameraError`] with the given category and human-readable message.
    pub fn new(kind: CameraErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Creates an [`ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`] error for unsupported targets or devices.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(CameraErrorKind::Unavailable, message)
    }

    /// Returns the categorized cause of this error.
    pub const fn kind(&self) -> CameraErrorKind {
        self.kind
    }

    /// Returns the stable error code string for callers to branch on.
    pub const fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// Returns the human-readable error message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for CameraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CameraError {}

impl From<CameraError> for JsError {
    fn from(error: CameraError) -> Self {
        let code = error.code();
        let kind = error.kind().as_str();
        JsError::Error(error.message)
            .with_code(code)
            .with("kind", kind)
    }
}

/// Stable error code string constants exported to both Rust and TSX.
#[module]
pub struct CameraErrorCodes;

#[module]
impl CameraErrorCodes {
    /// Error code reported when camera authorization is not determined or has been denied.
    pub const EACCES: &'static str = EACCES;

    /// Error code reported when the requested camera device is held by another session or application.
    pub const EBUSY: &'static str = EBUSY;

    /// Error code reported when a caller passes an invalid or out-of-range argument.
    pub const EINVAL: &'static str = EINVAL;

    /// Error code reported when a camera hardware or capture pipeline failure occurs.
    pub const EIO: &'static str = EIO;

    /// Error code reported when an explicit camera device ID is missing or unplugged.
    pub const ENOENT: &'static str = ENOENT;

    /// Error code reported when live camera capture is unavailable on the current platform or device.
    pub const ERR_FEATURE_UNAVAILABLE_ON_PLATFORM: &'static str =
        ERR_FEATURE_UNAVAILABLE_ON_PLATFORM;

    /// Error code reported when required camera permission metadata or entitlements are undeclared.
    pub const ERR_PERMISSION_UNDECLARED: &'static str = ERR_PERMISSION_UNDECLARED;

    /// Error code reported when a requested discrete hardware control is unsupported by the active device.
    pub const ERR_UNSUPPORTED: &'static str = ERR_UNSUPPORTED;
}
