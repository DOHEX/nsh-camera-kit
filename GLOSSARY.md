# nsh-camera-kit

An in-app live camera module for Native Shell (NSH) apps: decoupled capture sessions, optional layout-integrated preview, hardware discovery and controls, coordinate projection, and live frame lending to Rust consumers.

## Language

### Core Objects

**Camera**:
The subsystem entry point for discovering **CameraDevice**s, observing hotplug changes, and explicitly querying or requesting **Authorization**.
_Avoid_: CameraKit, CameraManager

**CameraSession**:
The stateful owner of a configured or running capture pipeline, holding the selected **CameraDevice**, **CameraFormat**, runtime hardware controls, lifecycle state, and registered **Frame Consumer**s, independent of whether any **CameraView** is mounted.
_Avoid_: CameraController, CapturePipeline, CameraHandle

**CameraView**:
An optional, unstyled preview surface that displays a **CameraSession** inside an NSH layout, computes its **Viewfinder Geometry**, and hosts overlaid app children.
_Avoid_: Viewfinder, PreviewView, CameraPreview

### Hardware & Configuration

**CameraDevice**:
A physical or logical camera endpoint exposed by **Camera** discovery, carrying its stable identity, facing, **Lens**, hardware capabilities, and supported **CameraFormat**s.
_Avoid_: InputDevice, HardwareCamera, Sensor

**Lens**:
The optical role of a **CameraDevice** (`ultraWide`, `wide`, `telephoto`, `multiCam`, `external`, `unknown`), distinguishing multi-camera logical composites from single physical sensors.
_Avoid_: CameraType, SensorType

**CameraFormat**:
A real hardware capture configuration supported by a **CameraDevice**, defined by its resolution and frame-rate range.
_Avoid_: Preset, Profile, Quality, Resolution

**Authorization**:
The operating system's permission state for camera access (`Granted`, `NotDetermined`, `Denied`, `Restricted`, `Undeclared`, `Unavailable`), queried or requested explicitly by the app and never prompted implicitly by starting a **CameraSession**.
_Avoid_: CameraAccess, Permission

### Frames, Geometry & Lifecycle

**Frame**:
A single captured image transiently lent to a **Frame Consumer** during a live **CameraSession** and reclaimed when the callback returns.
_Avoid_: Buffer, Sample, Snapshot, Image

**Frame Consumer**:
Rust code registered directly on a **CameraSession** to inspect each **Frame** synchronously off the UI thread, deciding for itself whether to drop it or copy only the region it needs.
_Avoid_: Analyzer, Processor, FrameListener

**Viewfinder Geometry**:
The bidirectional mapping between logical points on a **CameraView** and pixel coordinates on a **Frame**, accounting for `cover`/`contain` fit, orientation, and mirroring.
_Avoid_: Fill, Transform, Matrix, Projection

**Paused**:
A **CameraSession** state in which the capture hardware stays warm and attached **CameraView**s hold their current picture while **Frame** lending stops, distinct from stopping or an **Interrupted** session.
_Avoid_: Frozen, Held, Stopped, Inactive

**Interrupted**:
A **CameraSession** state in which the operating system, app backgrounding, or another client temporarily suspends hardware capture without closing the session.
_Avoid_: Suspended, Disconnected, Paused

### Testing

**Fake Camera**:
A test-controlled stand-in that drives **Camera** discovery, **Authorization**, **CameraSession** lifecycle, capabilities, and **Frame** delivery in headless tests without hardware.
_Avoid_: MockCamera, StubCamera, TestCamera
