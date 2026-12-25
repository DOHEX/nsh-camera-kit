use std::ffi::c_void;

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_NO_MORE_TYPES,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_RATE_RANGE_MAX, MF_MT_FRAME_RATE_RANGE_MIN,
    MF_MT_FRAME_SIZE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MFCreateAttributes, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFNominalRange_0_255,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::{GUID, PWSTR};

use super::com::{ComGuard, ShutdownSourceGuard, ensure_mf_started};
use super::controls::{MfControlCaps, probe_controls};
use crate::frame::ColorRange;
use crate::types::{CameraDevice, CameraFacing};
use crate::windows::mapping::{
    MfPixelLayout, RawMfMode, classify_mf_device, discover_mf_formats, ratio_to_fps,
    select_default_device_index, stable_mf_device_id, unpack_u64_pair,
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DiscoveredMfDevice {
    pub(crate) symbolic_link: String,
    pub(crate) device: CameraDevice,
    pub(crate) raw_modes: Vec<RawMfMode>,
    pub(crate) controls: MfControlCaps,
}

struct EnumeratedSources {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl EnumeratedSources {
    fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            return &[];
        }
        // SAFETY: `MFEnumDeviceSources` allocated `self.count` initialized `Option<IMFActivate>` slots at `self.ptr`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.count) }
    }
}

impl Drop for EnumeratedSources {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Drops each COM pointer in the array before freeing the array buffer with `CoTaskMemFree`.
            unsafe {
                let slice = std::slice::from_raw_parts_mut(self.ptr, self.count);
                for slot in slice {
                    let _ = slot.take();
                }
                CoTaskMemFree(Some(self.ptr.cast::<c_void>()));
            }
        }
    }
}

pub(crate) fn discover_mf_devices(cached: &[DiscoveredMfDevice]) -> Vec<DiscoveredMfDevice> {
    if ensure_mf_started().is_err() {
        return Vec::new();
    }
    let Ok(_com) = ComGuard::enter() else {
        return Vec::new();
    };

    let Some(sources) = enumerate_video_activates() else {
        return Vec::new();
    };

    let mut discovered = Vec::new();
    for activate in sources.as_slice().iter().flatten() {
        let Some(symbolic_link) = read_allocated_string(
            activate,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        ) else {
            continue;
        };
        let friendly_name = read_allocated_string(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| symbolic_link.clone());
        let id = stable_mf_device_id(&symbolic_link);

        let entry = match probe_activate(activate, &symbolic_link, &friendly_name, &id) {
            Some(probed) => probed,
            None => {
                let Some(previous) = cached.iter().find(|item| item.device.id == id).cloned()
                else {
                    continue;
                };
                let mut preserved = previous;
                preserved.device.is_default = false;
                preserved
            }
        };
        discovered.push(entry);
    }

    let facings: Vec<CameraFacing> = discovered.iter().map(|entry| entry.device.facing).collect();
    if let Some(default_idx) = select_default_device_index(&facings)
        && let Some(entry) = discovered.get_mut(default_idx)
    {
        entry.device.is_default = true;
    }

    discovered
}

fn enumerate_video_activates() -> Option<EnumeratedSources> {
    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: Allocates an `IMFAttributes` store for device enumeration.
    unsafe { MFCreateAttributes(&mut attrs, 1) }.ok()?;
    let attrs = attrs?;
    // SAFETY: Configures the enumeration filter for video capture devices.
    unsafe {
        attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .ok()?;
    }

    let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: Enumerates Media Foundation video capture device activators into `ptr` and `count`.
    unsafe { MFEnumDeviceSources(&attrs, &mut ptr, &mut count) }.ok()?;
    Some(EnumeratedSources {
        ptr,
        count: count as usize,
    })
}

fn probe_activate(
    activate: &IMFActivate,
    symbolic_link: &str,
    friendly_name: &str,
    id: &str,
) -> Option<DiscoveredMfDevice> {
    // SAFETY: Activates the temporary `IMFMediaSource` to inspect native media types and controls.
    let source: IMFMediaSource = unsafe { activate.ActivateObject() }.ok()?;
    let _shutdown = ShutdownSourceGuard::new(&source);

    // SAFETY: Creates a temporary `IMFSourceReader` over the activated `IMFMediaSource`.
    let reader = unsafe { MFCreateSourceReaderFromMediaSource(&source, None) }.ok()?;
    let raw_modes = enumerate_native_modes(&reader);
    let formats = discover_mf_formats(&raw_modes);
    if formats.is_empty() {
        return None;
    }

    let controls = probe_controls(&source);
    let (facing, lens) = classify_mf_device(symbolic_link, friendly_name);
    let max_zoom = controls.zoom.as_ref().map_or(1.0, |zoom| zoom.max_zoom());
    let exposure_bias_range = controls.exposure_bias.as_ref().map(|ev| ev.range());

    let device = CameraDevice::new(id, friendly_name, facing, lens)
        .with_torch(controls.has_torch)
        .with_torch_level(controls.supports_torch_level)
        .with_zoom_range(1.0, max_zoom)
        .with_exposure_bias_range(exposure_bias_range)
        .with_formats(formats);

    Some(DiscoveredMfDevice {
        symbolic_link: symbolic_link.to_owned(),
        device,
        raw_modes,
        controls,
    })
}

pub(crate) fn enumerate_native_modes(reader: &IMFSourceReader) -> Vec<RawMfMode> {
    let mut modes = Vec::new();
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut index = 0u32;
    loop {
        // SAFETY: Queries native media type `index` on the live `IMFSourceReader`.
        let media_type = match unsafe { reader.GetNativeMediaType(stream_index, index) } {
            Ok(mt) => mt,
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(_) => break,
        };
        if let Some(mode) = parse_media_type(&media_type, index) {
            modes.push(mode);
        }
        index = index.saturating_add(1);
    }
    modes
}

pub(crate) fn parse_media_type(media_type: &IMFMediaType, native_index: u32) -> Option<RawMfMode> {
    // SAFETY: Reads standard Media Foundation video attributes from the live `IMFMediaType`.
    let subtype_guid = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
    let subtype = subtype_guid.to_u128();
    MfPixelLayout::from_subtype(subtype)?;

    // SAFETY: Reads packed 64-bit frame width/height attribute.
    let packed_size = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let (width, height) = unpack_u64_pair(packed_size);
    if width == 0 || height == 0 {
        return None;
    }

    let nominal_fps = read_fps_attr(media_type, &MF_MT_FRAME_RATE);
    let range_min = read_fps_attr(media_type, &MF_MT_FRAME_RATE_RANGE_MIN);
    let range_max = read_fps_attr(media_type, &MF_MT_FRAME_RATE_RANGE_MAX);
    let min_fps = range_min.or(nominal_fps).unwrap_or(15.0);
    let max_fps = range_max.or(nominal_fps).unwrap_or(min_fps).max(min_fps);

    // SAFETY: Reads optional default stride attribute (stored as `u32`, interpreted as signed `i32`).
    let default_stride = unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|raw| raw as i32)
        .unwrap_or(0);
    let color_range = read_color_range(media_type);

    Some(RawMfMode {
        native_index,
        subtype,
        width,
        height,
        min_fps,
        max_fps,
        default_stride,
        color_range,
    })
}

pub(crate) fn read_color_range(media_type: &IMFMediaType) -> ColorRange {
    // SAFETY: Reads optional nominal color range attribute.
    let nominal = unsafe { media_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) }.unwrap_or(0);
    if nominal == MFNominalRange_0_255.0 as u32 {
        ColorRange::Full
    } else {
        ColorRange::Limited
    }
}

fn read_fps_attr(media_type: &IMFMediaType, key: &GUID) -> Option<f64> {
    // SAFETY: Reads packed 64-bit numerator/denominator frame-rate attribute.
    let packed = unsafe { media_type.GetUINT64(key) }.ok()?;
    let (num, den) = unpack_u64_pair(packed);
    ratio_to_fps(num, den)
}

fn read_allocated_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut raw = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: Allocates a UTF-16 string via `IMFAttributes::GetAllocatedString`; freed below with `CoTaskMemFree`.
    unsafe { activate.GetAllocatedString(key, &mut raw, &mut len) }.ok()?;
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a valid UTF-16 buffer of length `len` allocated by Media Foundation.
    let text = unsafe {
        let slice = std::slice::from_raw_parts(raw.0, len as usize);
        let decoded = String::from_utf16_lossy(slice);
        CoTaskMemFree(Some(raw.0.cast::<c_void>()));
        decoded
    };
    Some(text)
}
