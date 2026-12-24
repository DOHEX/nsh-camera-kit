use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use nsh_core::JsonValue;
use nsh_platform_linux::gtk4::{
    self as gtk, gdk, glib, graphene, prelude::*, subclass::prelude::*,
};
use nsh_platform_linux::{ComponentContext, Components, NativeComponent};

use super::preview_registry::{self, PreviewFrame, PreviewPixelFormat, PreviewUpdate};
use crate::backend::PreviewViewId;
use crate::geometry::CameraViewFit;
use crate::view::CAMERA_VIEW_NATIVE_COMPONENT;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static ACTIVE_VIEWS: RefCell<HashMap<u64, MirroredTexturePaintable>> =
        RefCell::new(HashMap::new());
}

pub(crate) fn register(components: &Components) {
    components.register(
        CAMERA_VIEW_NATIVE_COMPONENT,
        Rc::new(|_context: ComponentContext| -> Box<dyn NativeComponent> {
            Box::new(LinuxCameraViewComponent::new())
        }),
    );
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub(super) struct MirroredTexturePaintable {
        pub(super) texture: RefCell<Option<gdk::Texture>>,
        pub(super) mirrored: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MirroredTexturePaintable {
        const NAME: &'static str = "NshCameraKitMirroredTexturePaintable";
        type Type = super::MirroredTexturePaintable;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for MirroredTexturePaintable {}

    impl PaintableImpl for MirroredTexturePaintable {
        fn intrinsic_width(&self) -> i32 {
            self.texture
                .borrow()
                .as_ref()
                .map_or(0, gdk::Texture::width)
        }

        fn intrinsic_height(&self) -> i32 {
            self.texture
                .borrow()
                .as_ref()
                .map_or(0, gdk::Texture::height)
        }

        fn intrinsic_aspect_ratio(&self) -> f64 {
            let guard = self.texture.borrow();
            let Some(texture) = guard.as_ref() else {
                return 0.0;
            };
            let height = texture.height();
            if height <= 0 {
                0.0
            } else {
                f64::from(texture.width()) / f64::from(height)
            }
        }

        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            if width <= 0.0 || height <= 0.0 {
                return;
            }
            let guard = self.texture.borrow();
            let Some(texture) = guard.as_ref() else {
                return;
            };
            let Some(gtk_snapshot) = snapshot.downcast_ref::<gtk::Snapshot>() else {
                return;
            };
            let mirrored = self.mirrored.get();
            if mirrored {
                gtk_snapshot.save();
                gtk_snapshot.translate(&graphene::Point::new(width as f32, 0.0));
                gtk_snapshot.scale(-1.0, 1.0);
            }
            gtk_snapshot.append_texture(
                texture,
                &graphene::Rect::new(0.0, 0.0, width as f32, height as f32),
            );
            if mirrored {
                gtk_snapshot.restore();
            }
        }
    }
}

glib::wrapper! {
    struct MirroredTexturePaintable(ObjectSubclass<imp::MirroredTexturePaintable>)
        @implements gdk::Paintable;
}

impl MirroredTexturePaintable {
    fn new() -> Self {
        glib::Object::new()
    }

    fn set_texture(&self, next: Option<gdk::Texture>) {
        let imp = self.imp();
        let prev_size = imp
            .texture
            .borrow()
            .as_ref()
            .map(|tex| (tex.width(), tex.height()));
        let next_size = next.as_ref().map(|tex| (tex.width(), tex.height()));
        *imp.texture.borrow_mut() = next;
        if prev_size != next_size {
            self.invalidate_size();
        }
        self.invalidate_contents();
    }

    fn set_mirrored(&self, mirrored: bool) {
        let imp = self.imp();
        if imp.mirrored.replace(mirrored) != mirrored {
            self.invalidate_contents();
        }
    }
}

fn frame_to_texture(frame: &PreviewFrame) -> Option<gdk::Texture> {
    let width = i32::try_from(frame.width).ok()?;
    let height = i32::try_from(frame.height).ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let format = match frame.format {
        PreviewPixelFormat::Rgba => gdk::MemoryFormat::R8g8b8x8,
        PreviewPixelFormat::Bgra => gdk::MemoryFormat::B8g8r8x8,
    };
    let bytes = glib::Bytes::from_owned(frame.bytes.to_vec());
    let texture = gdk::MemoryTexture::new(width, height, format, &bytes, frame.stride);
    Some(texture.upcast())
}

fn content_fit(fit: CameraViewFit) -> gtk::ContentFit {
    match fit {
        CameraViewFit::Contain => gtk::ContentFit::Contain,
        _ => gtk::ContentFit::Cover,
    }
}

struct LinuxCameraViewComponent {
    instance_id: u64,
    picture: gtk::Picture,
    paintable: MirroredTexturePaintable,
    view_id: Option<PreviewViewId>,
}

impl LinuxCameraViewComponent {
    fn new() -> Self {
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let paintable = MirroredTexturePaintable::new();
        let picture = gtk::Picture::new();
        picture.set_can_shrink(true);
        picture.set_can_target(false);
        picture.set_overflow(gtk::Overflow::Hidden);
        picture.set_content_fit(gtk::ContentFit::Cover);
        picture.set_paintable(Some(&paintable));

        ACTIVE_VIEWS.with(|views| {
            views.borrow_mut().insert(instance_id, paintable.clone());
        });

        Self {
            instance_id,
            picture,
            paintable,
            view_id: None,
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
            self.paintable.set_texture(None);
            return;
        };
        let instance_id = self.instance_id;
        preview_registry::register_view(view_id, move || {
            glib::MainContext::default().invoke(move || {
                let target = ACTIVE_VIEWS.with(|views| views.borrow().get(&instance_id).cloned());
                let Some(paintable) = target else {
                    return;
                };
                match preview_registry::take_update(view_id) {
                    Some(PreviewUpdate::Frame(frame)) => {
                        if let Some(texture) = frame_to_texture(&frame) {
                            paintable.set_texture(Some(texture));
                        }
                    }
                    Some(PreviewUpdate::Clear) => {
                        paintable.set_texture(None);
                    }
                    None => {}
                }
            });
        });
    }
}

impl Drop for LinuxCameraViewComponent {
    fn drop(&mut self) {
        if let Some(view_id) = self.view_id.take() {
            preview_registry::unregister_view(view_id);
        }
        ACTIVE_VIEWS.with(|views| {
            views.borrow_mut().remove(&self.instance_id);
        });
        self.paintable.set_texture(None);
        self.picture.set_paintable(Option::<&gdk::Paintable>::None);
    }
}

impl NativeComponent for LinuxCameraViewComponent {
    fn widget(&self) -> gtk::Widget {
        self.picture.clone().upcast()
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
                let fit = match value.and_then(JsonValue::as_str) {
                    Some("contain") => CameraViewFit::Contain,
                    _ => CameraViewFit::Cover,
                };
                self.picture.set_content_fit(content_fit(fit));
            }
            "mirrored" => {
                let mirrored = value.and_then(JsonValue::as_bool).unwrap_or(false);
                self.paintable.set_mirrored(mirrored);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_camera_view_component_and_maps_fit_modes() {
        let components = Components::default();
        register(&components);
        assert!(format!("{components:?}").contains(CAMERA_VIEW_NATIVE_COMPONENT));
        assert_eq!(content_fit(CameraViewFit::Cover), gtk::ContentFit::Cover);
        assert_eq!(
            content_fit(CameraViewFit::Contain),
            gtk::ContentFit::Contain
        );
    }

    #[test]
    fn mirrored_paintable_reports_dimensions_and_tracks_mirror_state() {
        let paintable = MirroredTexturePaintable::new();
        assert_eq!(paintable.intrinsic_width(), 0);
        assert_eq!(paintable.intrinsic_height(), 0);
        assert_eq!(paintable.intrinsic_aspect_ratio(), 0.0);

        paintable.set_mirrored(true);
        assert!(paintable.imp().mirrored.get());
        paintable.set_mirrored(false);
        assert!(!paintable.imp().mirrored.get());
    }
}
