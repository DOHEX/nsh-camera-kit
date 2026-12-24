use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use dispatch2::DispatchQueue;
use nsh_core::JsonValue;
use nsh_platform_ios::{ComponentContext, Components, NativeComponent};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_av_foundation::{
    AVCaptureDevice, AVCaptureVideoPreviewLayer, AVLayerVideoGravityResizeAspect,
    AVLayerVideoGravityResizeAspectFill,
};
use objc2_core_foundation::{CGFloat, CGPoint, CGRect};
use objc2_foundation::{NSObject, NSObjectProtocol};
use objc2_quartz_core::{CALayer, CATransaction, CATransform3D, CATransform3DIdentity};
use objc2_ui_kit::{UIEvent, UIResponder, UIView};

use super::orientation;
use crate::apple::mapping::{IosInterfaceOrientation, ios_video_rotation_angle};
use crate::apple::preview_registry::{self, PreviewBinding, SendDevice, SendSession};
use crate::backend::{BackendSubscription, PreviewViewId};
use crate::geometry::CameraViewFit;
use crate::view::CAMERA_VIEW_NATIVE_COMPONENT;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static ACTIVE_VIEWS: RefCell<HashMap<u64, Retained<IosCameraView>>> =
        RefCell::new(HashMap::new());
}

pub(crate) fn register(components: &Components) {
    components.register(
        CAMERA_VIEW_NATIVE_COMPONENT,
        Rc::new(|_context: ComponentContext| -> Box<dyn NativeComponent> {
            let mtm = MainThreadMarker::new()
                .expect("nsh-camera-kit: iOS CameraView must be created on the main thread");
            Box::new(IosCameraViewComponent::new(mtm))
        }),
    );
}

struct IosCameraViewIvars {
    preview_layer: Retained<AVCaptureVideoPreviewLayer>,
    fit: Cell<CameraViewFit>,
    mirrored: Cell<bool>,
    binding: RefCell<Option<PreviewBinding>>,
    rotation_coordinator: RefCell<Option<Retained<AnyObject>>>,
}

define_class!(
    #[unsafe(super(UIView, UIResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = IosCameraViewIvars]
    #[name = "NshCameraKitIosCameraView"]
    struct IosCameraView;

    unsafe impl NSObjectProtocol for IosCameraView {}

    impl IosCameraView {
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            // SAFETY: `self` is a valid `UIView` subclass instance on the main thread.
            let (): () = unsafe { msg_send![super(self), layoutSubviews] };
            self.sync_layer_geometry();
            let mtm = MainThreadMarker::from(self);
            let current = orientation::refresh_from_window(mtm, self.window().as_deref());
            self.sync_connection_state(current);
        }

        #[unsafe(method(didMoveToWindow))]
        fn did_move_to_window(&self) {
            // SAFETY: `self` is a valid `UIView` subclass instance on the main thread.
            let (): () = unsafe { msg_send![super(self), didMoveToWindow] };
            self.sync_layer_geometry();
            let mtm = MainThreadMarker::from(self);
            let current = orientation::refresh_from_window(mtm, self.window().as_deref());
            self.sync_connection_state(current);
        }

        #[unsafe(method_id(hitTest:withEvent:))]
        fn hit_test(&self, _point: CGPoint, _event: Option<&UIEvent>) -> Option<Retained<UIView>> {
            None
        }
    }
);

impl IosCameraView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `AVCaptureVideoPreviewLayer::layer` allocates an initialized layer on the main thread.
        let preview_layer = unsafe { AVCaptureVideoPreviewLayer::layer() };
        let this = mtm.alloc::<Self>().set_ivars(IosCameraViewIvars {
            preview_layer,
            fit: Cell::new(CameraViewFit::Cover),
            mirrored: Cell::new(false),
            binding: RefCell::new(None),
            rotation_coordinator: RefCell::new(None),
        });
        // SAFETY: `this` is freshly allocated on the main thread and initialized via `initWithFrame:`.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] };
        view.setClipsToBounds(true);
        view.setUserInteractionEnabled(false);
        let root_layer = view.layer();
        root_layer.setMasksToBounds(true);
        root_layer.addSublayer(&view.ivars().preview_layer);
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
            CameraViewFit::Cover => {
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
        self.sync_connection_state(orientation::current_cached());
    }

    fn apply_binding(&self, next_binding: Option<PreviewBinding>) {
        let (session_changed, device_changed) = {
            let current = self.ivars().binding.borrow();
            let session_changed = match (current.as_ref(), next_binding.as_ref()) {
                (None, None) => false,
                (Some(a), Some(b)) => !a.session.ptr_eq(&b.session),
                _ => true,
            };
            let device_changed = match (current.as_ref(), next_binding.as_ref()) {
                (None, None) => false,
                (Some(a), Some(b)) => !a.device.ptr_eq(&b.device),
                _ => true,
            };
            (session_changed, device_changed)
        };
        if session_changed {
            without_animation(|| {
                let target = next_binding
                    .as_ref()
                    .map(|binding| SendSession::as_session(&binding.session));
                // SAFETY: `preview_layer` is live on the main thread and `target` is a valid retained session or `None`.
                unsafe { self.ivars().preview_layer.setSession(target) };
            });
        }
        if device_changed {
            let coordinator = next_binding.as_ref().and_then(|binding| {
                make_rotation_coordinator(
                    SendDevice::as_device(&binding.device),
                    &self.ivars().preview_layer,
                )
            });
            *self.ivars().rotation_coordinator.borrow_mut() = coordinator;
        }
        *self.ivars().binding.borrow_mut() = next_binding;
        let mtm = MainThreadMarker::from(self);
        let current_orientation = orientation::refresh_from_window(mtm, self.window().as_deref());
        self.sync_connection_state(current_orientation);
        self.sync_layer_geometry();
    }

    fn sync_connection_state(&self, interface_orientation: IosInterfaceOrientation) {
        let binding = self.ivars().binding.borrow().clone();
        let mirrored = self.ivars().mirrored.get();
        let paused = binding.as_ref().is_some_and(|entry| entry.paused);
        let layer = &self.ivars().preview_layer;
        let preview_angle = binding.as_ref().map(|entry| {
            let coordinator_angle = if self.window().is_some() {
                self.ivars()
                    .rotation_coordinator
                    .borrow()
                    .as_deref()
                    .and_then(coordinator_preview_angle)
            } else {
                None
            };
            coordinator_angle.unwrap_or_else(|| {
                f64::from(ios_video_rotation_angle(
                    interface_orientation,
                    entry.facing,
                ))
            })
        });
        // SAFETY: `layer` is a live `AVCaptureVideoPreviewLayer` owned by `self`.
        let connection = unsafe { layer.connection() };
        without_animation(|| {
            if let Some(connection) = connection {
                if let Some(angle) = preview_angle {
                    apply_connection_rotation(&connection, interface_orientation, angle);
                }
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
        if let (Some(entry), Some(angle)) = (binding, preview_angle) {
            (entry.on_preview_angle)(angle);
        }
    }
}

fn apply_connection_rotation(
    connection: &objc2_av_foundation::AVCaptureConnection,
    interface_orientation: IosInterfaceOrientation,
    angle: f64,
) {
    if connection.respondsToSelector(sel!(isVideoRotationAngleSupported:))
        && connection.respondsToSelector(sel!(setVideoRotationAngle:))
    {
        // SAFETY: selector availability was verified above.
        if unsafe { connection.isVideoRotationAngleSupported(angle) } {
            // SAFETY: `angle` was verified supported above.
            unsafe { connection.setVideoRotationAngle(angle) };
        }
        return;
    }
    #[allow(deprecated)]
    // SAFETY: fallback path for iOS versions without `videoRotationAngle`.
    if unsafe { connection.isVideoOrientationSupported() } {
        #[allow(deprecated)]
        let av_orientation = objc2_av_foundation::AVCaptureVideoOrientation(
            interface_orientation.av_video_orientation_raw(),
        );
        #[allow(deprecated)]
        // SAFETY: `isVideoOrientationSupported()` returned true above.
        unsafe {
            connection.setVideoOrientation(av_orientation);
        }
    }
}

fn make_rotation_coordinator(
    device: &AVCaptureDevice,
    preview_layer: &CALayer,
) -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"AVCaptureDeviceRotationCoordinator")?;
    // SAFETY: `AVCaptureDeviceRotationCoordinator` exists on iOS 17+ and accepts `(device, previewLayer)`.
    let coordinator: Option<Retained<AnyObject>> = unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class, alloc];
        msg_send![alloc, initWithDevice: device, previewLayer: preview_layer]
    };
    coordinator
}

fn coordinator_preview_angle(coordinator: &AnyObject) -> Option<f64> {
    // SAFETY: `coordinator` is a live `AVCaptureDeviceRotationCoordinator` instance; checking selector availability before invoking.
    let responds: bool = unsafe {
        msg_send![
            coordinator,
            respondsToSelector: sel!(videoRotationAngleForHorizonLevelPreview)
        ]
    };
    if !responds {
        return None;
    }
    // SAFETY: selector availability was verified above and returns `CGFloat`.
    let angle: CGFloat =
        unsafe { msg_send![coordinator, videoRotationAngleForHorizonLevelPreview] };
    angle.is_finite().then_some(angle)
}

fn without_animation(update: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    update();
    CATransaction::commit();
}

struct IosCameraViewComponent {
    instance_id: u64,
    view: Retained<IosCameraView>,
    view_id: Option<PreviewViewId>,
    _orientation_subscription: BackendSubscription,
}

impl IosCameraViewComponent {
    fn new(mtm: MainThreadMarker) -> Self {
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let view = IosCameraView::new(mtm);
        ACTIVE_VIEWS.with(|views| {
            views.borrow_mut().insert(instance_id, view.clone());
        });
        let orientation_subscription = orientation::watch(move |next_orientation| {
            DispatchQueue::main().exec_async(move || {
                let target = ACTIVE_VIEWS.with(|views| views.borrow().get(&instance_id).cloned());
                if let Some(view) = target {
                    view.sync_connection_state(next_orientation);
                }
            });
        });
        Self {
            instance_id,
            view,
            view_id: None,
            _orientation_subscription: orientation_subscription,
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

impl Drop for IosCameraViewComponent {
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

impl NativeComponent for IosCameraViewComponent {
    fn view(&self) -> &UIView {
        &self.view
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
