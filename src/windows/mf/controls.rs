use std::mem::size_of;

use windows::Win32::Media::DirectShow::{
    CameraControl_Exposure, CameraControl_Flags_Auto, CameraControl_Flags_Manual,
    CameraControl_Focus, CameraControl_Zoom, IAMCameraControl,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSCAMERA_EXTENDEDPROP_EVCOMPENSATION, KSCAMERA_EXTENDEDPROP_FILTERSCOPE,
    KSCAMERA_EXTENDEDPROP_HEADER, KSCAMERA_EXTENDEDPROP_VALUE,
    KSCAMERA_EXTENDEDPROP_VIDEOTORCH_OFF, KSCAMERA_EXTENDEDPROP_VIDEOTORCH_ON,
    KSCAMERA_EXTENDEDPROP_VIDEOTORCH_ON_ADJUSTABLEPOWER, KSIDENTIFIER, KSIDENTIFIER_0,
    KSIDENTIFIER_0_0, KSPROPERTY_CAMERACONTROL_EXTENDED_EVCOMPENSATION,
    KSPROPERTY_CAMERACONTROL_EXTENDED_TORCHMODE, KSPROPERTY_TYPE_GET, KSPROPERTY_TYPE_SET,
    KSPROPERTYSETID_ExtendedCameraControl,
};
use windows::Win32::Media::MediaFoundation::IMFMediaSource;
use windows_core::Interface;

use super::com::hresult_to_camera_error;
use crate::error::{CameraError, CameraErrorKind};
use crate::types::{ExposureMode, FocusMode, TorchMode};
use crate::windows::mapping::{EvCompensationSpec, ZoomRangeSpec};

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct MfControlCaps {
    pub(crate) zoom: Option<ZoomRangeSpec>,
    pub(crate) exposure_bias: Option<EvCompensationSpec>,
    pub(crate) has_torch: bool,
    pub(crate) supports_torch_level: bool,
    pub(crate) has_focus_control: bool,
    pub(crate) has_exposure_control: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ExtendedTorchPayload {
    header: KSCAMERA_EXTENDEDPROP_HEADER,
    value: KSCAMERA_EXTENDEDPROP_VALUE,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ExtendedEvPayload {
    header: KSCAMERA_EXTENDEDPROP_HEADER,
    ev: KSCAMERA_EXTENDEDPROP_EVCOMPENSATION,
}

pub(crate) struct MfControls<'a> {
    source: &'a IMFMediaSource,
    caps: &'a MfControlCaps,
}

impl<'a> MfControls<'a> {
    pub(crate) const fn new(source: &'a IMFMediaSource, caps: &'a MfControlCaps) -> Self {
        Self { source, caps }
    }

    pub(crate) fn set_zoom(&self, zoom: f64) -> Result<f64, CameraError> {
        let Some(spec) = &self.caps.zoom else {
            return Ok(1.0);
        };
        let control: IAMCameraControl = self
            .source
            .cast()
            .map_err(|err| hresult_to_camera_error(&err, "query IAMCameraControl for zoom"))?;
        let raw = spec.zoom_to_raw(zoom);
        // SAFETY: Sets `CameraControl_Zoom` on the live `IAMCameraControl` interface.
        unsafe {
            control
                .Set(CameraControl_Zoom.0, raw, CameraControl_Flags_Manual.0)
                .map_err(|err| hresult_to_camera_error(&err, "set camera zoom"))?;
        }
        let mut readback = raw;
        let mut flags = 0i32;
        // SAFETY: Reads back applied zoom value into valid local variables.
        if unsafe { control.Get(CameraControl_Zoom.0, &mut readback, &mut flags) }.is_ok() {
            Ok(spec.raw_to_zoom(readback))
        } else {
            Ok(spec.raw_to_zoom(raw))
        }
    }

    pub(crate) fn set_torch(&self, mode: TorchMode) -> Result<(), CameraError> {
        if !self.caps.has_torch {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "active Windows camera device does not have a controllable torch",
            ));
        }
        let ks: IKsControl = self
            .source
            .cast()
            .map_err(|err| hresult_to_camera_error(&err, "query IKsControl for torch"))?;
        let mut payload = query_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_TORCHMODE.0 as u32,
            default_torch_payload(),
        )
        .unwrap_or_else(default_torch_payload);
        payload.header.Version = 1;
        payload.header.PinId = KSCAMERA_EXTENDEDPROP_FILTERSCOPE;
        payload.header.Size = size_of::<ExtendedTorchPayload>() as u32;
        payload.header.Flags = match mode {
            TorchMode::Off => KSCAMERA_EXTENDEDPROP_VIDEOTORCH_OFF,
            TorchMode::On => KSCAMERA_EXTENDEDPROP_VIDEOTORCH_ON,
        };
        set_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_TORCHMODE.0 as u32,
            &mut payload,
            "set camera torch",
        )
    }

    pub(crate) fn set_torch_level(&self, level: f64) -> Result<f64, CameraError> {
        if !self.caps.supports_torch_level {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "active Windows camera device does not support variable torch level",
            ));
        }
        let clamped = level.clamp(0.0, 1.0);
        let ks: IKsControl = self
            .source
            .cast()
            .map_err(|err| hresult_to_camera_error(&err, "query IKsControl for torch level"))?;
        let mut payload = query_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_TORCHMODE.0 as u32,
            default_torch_payload(),
        )
        .unwrap_or_else(default_torch_payload);
        payload.header.Version = 1;
        payload.header.PinId = KSCAMERA_EXTENDEDPROP_FILTERSCOPE;
        payload.header.Size = size_of::<ExtendedTorchPayload>() as u32;
        if clamped <= 0.0 {
            payload.header.Flags = KSCAMERA_EXTENDEDPROP_VIDEOTORCH_OFF;
            payload.value.Value.ull = 0;
        } else {
            payload.header.Flags = KSCAMERA_EXTENDEDPROP_VIDEOTORCH_ON_ADJUSTABLEPOWER;
            payload.value.Value.ull = (clamped * 100.0).round().clamp(1.0, 100.0) as u64;
        }
        set_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_TORCHMODE.0 as u32,
            &mut payload,
            "set camera torch level",
        )?;
        Ok(clamped)
    }

    pub(crate) fn set_focus_mode(&self, mode: FocusMode) -> Result<(), CameraError> {
        self.set_auto_manual_mode(
            self.caps.has_focus_control,
            CameraControl_Focus.0,
            mode == FocusMode::ContinuousAuto,
            "focus mode",
        )
    }

    pub(crate) fn set_exposure_mode(&self, mode: ExposureMode) -> Result<(), CameraError> {
        self.set_auto_manual_mode(
            self.caps.has_exposure_control,
            CameraControl_Exposure.0,
            mode == ExposureMode::ContinuousAuto,
            "exposure mode",
        )
    }

    pub(crate) fn set_exposure_bias(&self, ev: f64) -> Result<f64, CameraError> {
        let Some(spec) = &self.caps.exposure_bias else {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                "active Windows camera device does not support exposure bias",
            ));
        };
        let ks: IKsControl = self
            .source
            .cast()
            .map_err(|err| hresult_to_camera_error(&err, "query IKsControl for exposure bias"))?;
        let raw_steps = spec.ev_to_raw(ev);
        let mut payload = query_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_EVCOMPENSATION.0 as u32,
            default_ev_payload(),
        )
        .unwrap_or_else(default_ev_payload);
        payload.header.Version = 1;
        payload.header.PinId = KSCAMERA_EXTENDEDPROP_FILTERSCOPE;
        payload.header.Size = size_of::<ExtendedEvPayload>() as u32;
        payload.header.Flags = spec.step_flag();
        payload.ev.Value = raw_steps;
        set_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_EVCOMPENSATION.0 as u32,
            &mut payload,
            "set camera exposure bias",
        )?;
        if let Some(readback) = query_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_EVCOMPENSATION.0 as u32,
            default_ev_payload(),
        ) {
            Ok(spec.raw_to_ev(readback.ev.Value))
        } else {
            Ok(spec.raw_to_ev(raw_steps))
        }
    }

    fn set_auto_manual_mode(
        &self,
        supported: bool,
        property: i32,
        auto: bool,
        label: &str,
    ) -> Result<(), CameraError> {
        if !supported {
            return Err(CameraError::new(
                CameraErrorKind::Unsupported,
                format!("active Windows camera device does not support {label} control"),
            ));
        }
        let control: IAMCameraControl = self.source.cast().map_err(|err| {
            hresult_to_camera_error(&err, &format!("query IAMCameraControl for {label}"))
        })?;
        let mut current = 0i32;
        let mut flags = 0i32;
        // SAFETY: Reads the current property value before locking or restoring automatic control.
        unsafe {
            let _ = control.Get(property, &mut current, &mut flags);
        }
        let next_flags = if auto {
            CameraControl_Flags_Auto.0
        } else {
            CameraControl_Flags_Manual.0
        };
        // SAFETY: Sets the `IAMCameraControl` property with validated auto/manual flags.
        unsafe {
            control
                .Set(property, current, next_flags)
                .map_err(|err| hresult_to_camera_error(&err, &format!("set camera {label}")))
        }
    }
}

pub(crate) fn probe_controls(source: &IMFMediaSource) -> MfControlCaps {
    let mut caps = MfControlCaps::default();

    if let Ok(control) = source.cast::<IAMCameraControl>() {
        caps.zoom = query_zoom_range(&control);
        caps.has_focus_control = supports_auto_and_manual(&control, CameraControl_Focus.0);
        caps.has_exposure_control = supports_auto_and_manual(&control, CameraControl_Exposure.0);
    }

    if let Ok(ks) = source.cast::<IKsControl>() {
        if let Some(torch) = query_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_TORCHMODE.0 as u32,
            default_torch_payload(),
        ) {
            caps.has_torch = (torch.header.Capability & KSCAMERA_EXTENDEDPROP_VIDEOTORCH_ON) != 0;
            caps.supports_torch_level = (torch.header.Capability
                & KSCAMERA_EXTENDEDPROP_VIDEOTORCH_ON_ADJUSTABLEPOWER)
                != 0;
        }
        if let Some(ev) = query_extended_property(
            &ks,
            KSPROPERTY_CAMERACONTROL_EXTENDED_EVCOMPENSATION.0 as u32,
            default_ev_payload(),
        ) {
            caps.exposure_bias =
                EvCompensationSpec::new(ev.header.Capability, ev.ev.Min, ev.ev.Max);
        }
    }

    caps
}

fn query_zoom_range(control: &IAMCameraControl) -> Option<ZoomRangeSpec> {
    let (mut min, mut max, mut step, mut default, mut caps_flags) = (0, 0, 0, 0, 0);
    // SAFETY: Queries `CameraControl_Zoom` range into valid local out-parameters.
    unsafe {
        control
            .GetRange(
                CameraControl_Zoom.0,
                &mut min,
                &mut max,
                &mut step,
                &mut default,
                &mut caps_flags,
            )
            .ok()?;
    }
    ZoomRangeSpec::from_raw(min, max, step)
}

fn supports_auto_and_manual(control: &IAMCameraControl, property: i32) -> bool {
    let (mut min, mut max, mut step, mut default, mut caps_flags) = (0, 0, 0, 0, 0);
    // SAFETY: Queries camera control capability flags into valid local out-parameters.
    let ok = unsafe {
        control
            .GetRange(
                property,
                &mut min,
                &mut max,
                &mut step,
                &mut default,
                &mut caps_flags,
            )
            .is_ok()
    };
    ok && (caps_flags & CameraControl_Flags_Auto.0) != 0
        && (caps_flags & CameraControl_Flags_Manual.0) != 0
}

fn ks_property(id: u32, flags: u32) -> KSIDENTIFIER {
    KSIDENTIFIER {
        Anonymous: KSIDENTIFIER_0 {
            Anonymous: KSIDENTIFIER_0_0 {
                Set: KSPROPERTYSETID_ExtendedCameraControl,
                Id: id,
                Flags: flags,
            },
        },
    }
}

fn default_torch_payload() -> ExtendedTorchPayload {
    ExtendedTorchPayload {
        header: KSCAMERA_EXTENDEDPROP_HEADER {
            Version: 1,
            PinId: KSCAMERA_EXTENDEDPROP_FILTERSCOPE,
            Size: size_of::<ExtendedTorchPayload>() as u32,
            Result: 0,
            Flags: 0,
            Capability: 0,
        },
        value: KSCAMERA_EXTENDEDPROP_VALUE::default(),
    }
}

fn default_ev_payload() -> ExtendedEvPayload {
    ExtendedEvPayload {
        header: KSCAMERA_EXTENDEDPROP_HEADER {
            Version: 1,
            PinId: KSCAMERA_EXTENDEDPROP_FILTERSCOPE,
            Size: size_of::<ExtendedEvPayload>() as u32,
            Result: 0,
            Flags: 0,
            Capability: 0,
        },
        ev: KSCAMERA_EXTENDEDPROP_EVCOMPENSATION::default(),
    }
}

fn query_extended_property<T>(ks: &IKsControl, property_id: u32, mut payload: T) -> Option<T> {
    let prop = ks_property(property_id, KSPROPERTY_TYPE_GET);
    let mut returned = 0u32;
    // SAFETY: Passes properly sized `KSIDENTIFIER` and `T` payload buffers to `IKsControl::KsProperty`.
    unsafe {
        ks.KsProperty(
            &prop,
            size_of::<KSIDENTIFIER>() as u32,
            (&mut payload as *mut T).cast(),
            size_of::<T>() as u32,
            &mut returned,
        )
        .ok()?;
    }
    Some(payload)
}

fn set_extended_property<T>(
    ks: &IKsControl,
    property_id: u32,
    payload: &mut T,
    action: &str,
) -> Result<(), CameraError> {
    let prop = ks_property(property_id, KSPROPERTY_TYPE_SET);
    let mut returned = 0u32;
    // SAFETY: Passes properly sized `KSIDENTIFIER` and mutable payload buffers to `IKsControl::KsProperty`.
    unsafe {
        ks.KsProperty(
            &prop,
            size_of::<KSIDENTIFIER>() as u32,
            (payload as *mut T).cast(),
            size_of::<T>() as u32,
            &mut returned,
        )
        .map_err(|err| hresult_to_camera_error(&err, action))
    }
}
