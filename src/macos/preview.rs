use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use dispatch2::DispatchQueue;
use nsh_core::JsonValue;
use nsh_platform_macos::{ComponentContext, Components, NativeComponent};
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSResponder, NSView};
use objc2_av_foundation::{
    AVCaptureVideoPreviewLayer, AVLayerVideoGravityResizeAspect,
    AVLayerVideoGravityResizeAspectFill,
};
use objc2_core_foundation::{CGPoint, CGRect};
use objc2_foundation::{NSObject, NSObjectProtocol, NSPoint, NSSize};
use objc2_quartz_core::{CALayer, CATransaction, CATransform3D, CATransform3DIdentity};

use crate::apple::preview_registry::{self, PreviewBinding, SendSession};
use crate::backend::PreviewViewId;
use crate::geometry::CameraViewFit;
use crate::view::CAMERA_VIEW_NATIVE_COMPONENT;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static ACTIVE_VIEWS: RefCell<HashMap<u64, Retained<MacosCameraView>>> =
        RefCell::new(HashMap::new());
}

pub(crate) fn register(components: &Components) {
    components.register(
        CAMERA_VIEW_NATIVE_COMPONENT,
        Rc::new(|_context: ComponentContext| -> Box<dyn NativeComponent> {
            let mtm = MainThreadMarker::new()
                .expect("nsh-camera-kit: macOS CameraView must be created on the main thread");
            Box::new(MacosCameraViewComponent::new(mtm))
        }),
    );
}

struct MacosCameraViewIvars {
    preview_layer: Retained<AVCaptureVideoPreviewLayer>,
    fit: Cell<CameraViewFit>,
    mirrored: Cell<bool>,
    paused: Cell<bool>,
    attached_session: RefCell<Option<SendSession>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = MacosCameraViewIvars]
    #[name = "NshCameraKitMacosCameraView"]
    struct MacosCameraView;

    unsafe impl NSObjectProtocol for MacosCameraView {}

    impl MacosCameraView {
        #[unsafe(method(layout))]
        fn layout(&self) {
            // SAFETY: `self` is a valid `NSView` subclass instance on the main thread.
            let (): () = unsafe { msg_send![super(self), layout] };
            self.sync_layer_geometry();
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, new_size: NSSize) {
            // SAFETY: `self` is a valid `NSView` subclass instance on the main thread.
            let (): () = unsafe { msg_send![super(self), setFrameSize: new_size] };
            self.sync_layer_geometry();
        }

        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

impl MacosCameraView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `AVCaptureVideoPreviewLayer::layer` allocates an initialized layer on the main thread.
        let preview_layer = unsafe { AVCaptureVideoPreviewLayer::layer() };
        let this = mtm.alloc::<Self>().set_ivars(MacosCameraViewIvars {
            preview_layer,
            fit: Cell::new(CameraViewFit::Cover),
            mirrored: Cell::new(false),
            paused: Cell::new(false),
            attached_session: RefCell::new(None),
        });
        // SAFETY: `this` is freshly allocated on the main thread and initialized via `initWithFrame:`.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] };
        let root_layer = CALayer::layer();
        root_layer.setMasksToBounds(true);
        root_layer.addSublayer(&view.ivars().preview_layer);
        view.setLayer(Some(&root_layer));
        view.setWantsLayer(true);
        view.apply_fit(CameraViewFit::Cover);
        view.sync_layer_geometry();
        view
    }

    fn sync_layer_geometry(&self) {
        let bounds = self.bounds();
        let layer_bounds = CGRect::new(CGPoint::ZERO, bounds.size);
        let center = CGPoint::new(
            bounds.origin.x + bounds.size.width * 0.5,
            bounds.origin.y + bounds.size.height * 0.5,
        );
        without_animation(|| {
            let layer = &self.ivars().preview_layer;
            layer.setBounds(layer_bounds);
            layer.setPosition(center);
        });
    }

    fn apply_fit(&self, fit: CameraViewFit) {
        self.ivars().fit.set(fit);
        let gravity = match fit {
            CameraViewFit::Contain => {
                // SAFETY: `AVLayerVideoGravityResizeAspect` is a static framework constant.
                unsafe { AVLayerVideoGravityResizeAspect }
            }
            _ => {
                // SAFETY: `AVLayerVideoGravityResizeAspectFill` is a static framework constant.
                unsafe { AVLayerVideoGravityResizeAspectFill }
            }
        };
        if let Some(gravity) = gravity {
            without_animation(|| {
                // SAFETY: `gravity` is a valid `AVLayerVideoGravity` constant and `preview_layer` is live.
                unsafe { self.ivars().preview_layer.setVideoGravity(gravity) };
            });
        }
    }

    fn apply_mirrored(&self, mirrored: bool) {
        self.ivars().mirrored.set(mirrored);
        self.sync_connection_state();
    }

    fn apply_binding(&self, binding: Option<PreviewBinding>) {
        let (next_session, next_paused) = match binding {
            Some(binding) => (Some(binding.session), binding.paused),
            None => (None, false),
        };
        let session_changed = {
            let current = self.ivars().attached_session.borrow();
            match (current.as_ref(), next_session.as_ref()) {
                (None, None) => false,
                (Some(a), Some(b)) => !a.ptr_eq(b),
                _ => true,
            }
        };
        self.ivars().paused.set(next_paused);
        if session_changed {
            without_animation(|| {
                let target = next_session.as_ref().map(SendSession::as_session);
                // SAFETY: `preview_layer` is live on the main thread and `target` is a valid retained session or `None`.
                unsafe { self.ivars().preview_layer.setSession(target) };
            });
            *self.ivars().attached_session.borrow_mut() = next_session;
        }
        self.sync_connection_state();
        self.sync_layer_geometry();
    }

    fn sync_connection_state(&self) {
        let mirrored = self.ivars().mirrored.get();
        let paused = self.ivars().paused.get();
        let layer = &self.ivars().preview_layer;
        // SAFETY: `layer` is a live `AVCaptureVideoPreviewLayer` owned by `self`.
        let connection = unsafe { layer.connection() };
        without_animation(|| {
            if let Some(connection) = connection {
                // SAFETY: `connection` is a live retained `AVCaptureConnection`.
                let supports_mirror = unsafe { connection.isVideoMirroringSupported() };
                if supports_mirror {
                    // SAFETY: `connection` is live and `isVideoMirroringSupported()` returned true above.
                    unsafe {
                        connection.setAutomaticallyAdjustsVideoMirroring(false);
                        connection.setVideoMirrored(mirrored);
                    }
                    // SAFETY: `CATransform3DIdentity` is a static immutable QuartzCore constant.
                    layer.setTransform(unsafe { CATransform3DIdentity });
                } else {
                    let transform = if mirrored {
                        CATransform3D::new_scale(-1.0, 1.0, 1.0)
                    } else {
                        // SAFETY: `CATransform3DIdentity` is a static immutable QuartzCore constant.
                        unsafe { CATransform3DIdentity }
                    };
                    layer.setTransform(transform);
                }
                // SAFETY: `connection` is a live retained `AVCaptureConnection`.
                unsafe { connection.setEnabled(!paused) };
            } else {
                // SAFETY: `CATransform3DIdentity` is a static immutable QuartzCore constant.
                layer.setTransform(unsafe { CATransform3DIdentity });
            }
        });
    }
}

fn without_animation(update: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    update();
    CATransaction::commit();
}

struct MacosCameraViewComponent {
    instance_id: u64,
    view: Retained<MacosCameraView>,
    view_id: Option<PreviewViewId>,
}

impl MacosCameraViewComponent {
    fn new(mtm: MainThreadMarker) -> Self {
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let view = MacosCameraView::new(mtm);
        ACTIVE_VIEWS.with(|views| {
            views.borrow_mut().insert(instance_id, view.clone());
        });
        Self {
            instance_id,
            view,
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
            self.view.apply_binding(None);
            return;
        };
        let instance_id = self.instance_id;
        preview_registry::register_view(view_id, move || {
            DispatchQueue::main().exec_async(move || {
                let target = ACTIVE_VIEWS.with(|views| views.borrow().get(&instance_id).cloned());
                if let Some(view) = target {
                    view.apply_binding(preview_registry::binding_for(view_id));
                }
            });
        });
    }
}

impl Drop for MacosCameraViewComponent {
    fn drop(&mut self) {
        if let Some(view_id) = self.view_id.take() {
            preview_registry::unregister_view(view_id);
        }
        ACTIVE_VIEWS.with(|views| {
            views.borrow_mut().remove(&self.instance_id);
        });
        self.view.apply_binding(None);
    }
}

impl NativeComponent for MacosCameraViewComponent {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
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
                self.view.apply_fit(fit);
            }
            "mirrored" => {
                let mirrored = value.and_then(JsonValue::as_bool).unwrap_or(false);
                self.view.apply_mirrored(mirrored);
            }
            _ => {}
        }
    }
}
