use std::cell::RefCell;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::Arc;

use nsh_core::JsonValue;
use nsh_platform_windows::{ComponentContext, Components, NativeComponent};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
    D2D1_INTERPOLATION_MODE_LINEAR, ID2D1Bitmap1, ID2D1DeviceContext,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_core::Interface;
use windows_numerics::Matrix3x2;

use super::mapping::{Affine2D, compute_preview_draw_rect};
use super::preview_registry::{self, PreviewFrame, PreviewUpdate};
use crate::backend::PreviewViewId;
use crate::geometry::CameraViewFit;
use crate::view::CAMERA_VIEW_NATIVE_COMPONENT;

pub(crate) fn register(components: &Components) {
    components.register(
        CAMERA_VIEW_NATIVE_COMPONENT,
        Rc::new(|context: ComponentContext| -> Box<dyn NativeComponent> {
            Box::new(WindowsCameraViewComponent::new(context))
        }),
    );
}

#[derive(Default)]
struct DrawCache {
    frame: Option<Arc<PreviewFrame>>,
    bitmap: Option<ID2D1Bitmap1>,
    bitmap_size: (u32, u32),
    device_raw: usize,
    frame_dirty: bool,
}

impl DrawCache {
    fn clear(&mut self) {
        self.frame = None;
        self.bitmap = None;
        self.bitmap_size = (0, 0);
        self.device_raw = 0;
        self.frame_dirty = false;
    }

    fn set_frame(&mut self, frame: Arc<PreviewFrame>) {
        self.frame = Some(frame);
        self.frame_dirty = true;
    }

    fn ensure_bitmap(&mut self, dc: &ID2D1DeviceContext) -> Option<&ID2D1Bitmap1> {
        let frame = self.frame.as_ref()?;
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        // SAFETY: Queries the parent `ID2D1Device` of the live `ID2D1DeviceContext` to detect device recreation.
        let device = unsafe { dc.GetDevice() }.ok()?;
        let device_raw = device.as_raw() as usize;
        let size = (frame.width, frame.height);

        let needs_create =
            self.bitmap.is_none() || self.device_raw != device_raw || self.bitmap_size != size;

        if needs_create {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: ManuallyDrop::new(None),
            };
            // SAFETY: Creates a Direct2D bitmap from the validated BGRA frame buffer (`frame.stride * frame.height` bytes).
            let created = unsafe {
                dc.CreateBitmap(
                    D2D_SIZE_U {
                        width: frame.width,
                        height: frame.height,
                    },
                    Some(frame.bgra.as_ptr().cast()),
                    frame.stride as u32,
                    &props,
                )
            }
            .ok()?;
            self.bitmap = Some(created);
            self.bitmap_size = size;
            self.device_raw = device_raw;
            self.frame_dirty = false;
        } else if self.frame_dirty
            && let Some(bitmap) = self.bitmap.as_ref()
        {
            // SAFETY: Copies updated BGRA frame pixels of matching dimensions into the existing GPU bitmap.
            if unsafe {
                bitmap.CopyFromMemory(None, frame.bgra.as_ptr().cast(), frame.stride as u32)
            }
            .is_ok()
            {
                self.frame_dirty = false;
            }
        }

        self.bitmap.as_ref()
    }
}

struct WindowsCameraViewComponent {
    context: ComponentContext,
    view_id: Option<PreviewViewId>,
    fit: CameraViewFit,
    mirrored: bool,
    cache: RefCell<DrawCache>,
}

impl WindowsCameraViewComponent {
    fn new(context: ComponentContext) -> Self {
        Self {
            context,
            view_id: None,
            fit: CameraViewFit::Cover,
            mirrored: false,
            cache: RefCell::new(DrawCache::default()),
        }
    }

    fn set_view_id(&mut self, next_view_id: Option<PreviewViewId>) {
        if self.view_id == next_view_id {
            return;
        }
        if let Some(previous) = self.view_id.take() {
            preview_registry::unregister_view(previous);
        }
        self.view_id = next_view_id;
        let Some(view_id) = next_view_id else {
            self.cache.borrow_mut().clear();
            self.context.redraw();
            return;
        };
        let redraw_ctx = self.context.clone();
        preview_registry::register_view(view_id, move || {
            redraw_ctx.redraw();
        });
    }
}

impl Drop for WindowsCameraViewComponent {
    fn drop(&mut self) {
        if let Some(view_id) = self.view_id.take() {
            preview_registry::unregister_view(view_id);
        }
        self.cache.borrow_mut().clear();
    }
}

impl NativeComponent for WindowsCameraViewComponent {
    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        if let Some(view_id) = self.view_id {
            match preview_registry::take_update(view_id) {
                Some(PreviewUpdate::Frame(frame)) => {
                    self.cache.borrow_mut().set_frame(frame);
                }
                Some(PreviewUpdate::Clear) => {
                    self.cache.borrow_mut().clear();
                }
                None => {}
            }
        }

        if !size.0.is_finite() || !size.1.is_finite() || size.0 <= 0.0 || size.1 <= 0.0 {
            return;
        }

        let mut cache = self.cache.borrow_mut();
        let Some(frame_size) = cache.frame.as_ref().map(|f| (f.width, f.height)) else {
            return;
        };
        let Some(dest) = compute_preview_draw_rect(size, frame_size, self.fit) else {
            return;
        };
        let Some(bitmap) = cache.ensure_bitmap(dc) else {
            return;
        };

        let clip_rect = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: size.0,
            bottom: size.1,
        };
        let dest_rect = D2D_RECT_F {
            left: dest.left,
            top: dest.top,
            right: dest.right,
            bottom: dest.bottom,
        };

        // SAFETY: Direct2D calls between `BeginDraw` and `EndDraw` on the context NSH supplies, balancing clip and transform state.
        unsafe {
            dc.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED);
            let saved_transform = if self.mirrored {
                let mut prev = Matrix3x2::default();
                dc.GetTransform(&mut prev);
                let mirrored = Affine2D {
                    m11: prev.M11,
                    m12: prev.M12,
                    m21: prev.M21,
                    m22: prev.M22,
                    m31: prev.M31,
                    m32: prev.M32,
                }
                .mirrored_horizontally(size.0);
                let matrix = Matrix3x2 {
                    M11: mirrored.m11,
                    M12: mirrored.m12,
                    M21: mirrored.m21,
                    M22: mirrored.m22,
                    M31: mirrored.m31,
                    M32: mirrored.m32,
                };
                dc.SetTransform(&matrix);
                Some(prev)
            } else {
                None
            };
            dc.DrawBitmap(
                bitmap,
                Some(&dest_rect),
                1.0,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
            if let Some(prev) = saved_transform {
                dc.SetTransform(&prev);
            }
            dc.PopAxisAlignedClip();
        }
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match name {
            "viewId" => {
                self.set_view_id(
                    value
                        .and_then(JsonValue::as_u64)
                        .map(PreviewViewId::from_raw),
                );
            }
            "fit" => {
                let next = match value.and_then(JsonValue::as_str) {
                    Some("contain") => CameraViewFit::Contain,
                    _ => CameraViewFit::Cover,
                };
                if self.fit != next {
                    self.fit = next;
                    self.context.redraw();
                }
            }
            "mirrored" => {
                let next = value.and_then(JsonValue::as_bool).unwrap_or(false);
                if self.mirrored != next {
                    self.mirrored = next;
                    self.context.redraw();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_windows_camera_view_native_component() {
        let components = Components::default();
        register(&components);
        assert!(format!("{components:?}").contains(CAMERA_VIEW_NATIVE_COMPONENT));
    }
}
