use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use objc2::rc::Retained;
#[cfg(target_os = "ios")]
use objc2_av_foundation::AVCaptureDevice;
use objc2_av_foundation::{
    AVCaptureConnection, AVCaptureSession, AVCaptureVideoPreviewLayer,
    AVLayerVideoGravityResizeAspect, AVLayerVideoGravityResizeAspectFill,
};
use objc2_core_foundation::{CGPoint, CGRect};
use objc2_quartz_core::{CATransaction, CATransform3D, CATransform3DIdentity};

use crate::backend::PreviewViewId;
use crate::geometry::CameraViewFit;
#[cfg(target_os = "ios")]
use crate::types::CameraFacing;

type ViewBindingNotifier = Arc<dyn Fn() + Send + Sync>;
#[cfg(target_os = "ios")]
pub(crate) type PreviewAngleCallback = Arc<dyn Fn(f64) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct SendSession(Retained<AVCaptureSession>);

impl SendSession {
    pub(crate) fn new(session: Retained<AVCaptureSession>) -> Self {
        Self(session)
    }

    pub(crate) fn as_session(&self) -> &AVCaptureSession {
        &self.0
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Retained::as_ptr(&self.0) == Retained::as_ptr(&other.0)
    }
}

// SAFETY: `AVCaptureSession` is thread-safe for reference counting and attaching `AVCaptureVideoPreviewLayer`s.
unsafe impl Send for SendSession {}
// SAFETY: `AVCaptureSession` operations used through shared references are synchronized by AVFoundation.
unsafe impl Sync for SendSession {}

#[cfg(target_os = "ios")]
#[derive(Clone)]
pub(crate) struct SendDevice(Retained<AVCaptureDevice>);

#[cfg(target_os = "ios")]
impl SendDevice {
    pub(crate) fn new(device: Retained<AVCaptureDevice>) -> Self {
        Self(device)
    }

    pub(crate) fn as_device(&self) -> &AVCaptureDevice {
        &self.0
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Retained::as_ptr(&self.0) == Retained::as_ptr(&other.0)
    }
}

// SAFETY: `AVCaptureDevice` is thread-safe for reference counting and read-only observation via `AVCaptureDeviceRotationCoordinator`.
#[cfg(target_os = "ios")]
unsafe impl Send for SendDevice {}
// SAFETY: `AVCaptureDevice` operations used through shared references are synchronized by AVFoundation.
#[cfg(target_os = "ios")]
unsafe impl Sync for SendDevice {}

#[derive(Clone)]
pub(crate) struct PreviewBinding {
    pub(crate) session: SendSession,
    pub(crate) paused: bool,
    #[cfg(target_os = "ios")]
    pub(crate) device: SendDevice,
    #[cfg(target_os = "ios")]
    pub(crate) facing: CameraFacing,
    #[cfg(target_os = "ios")]
    pub(crate) on_preview_angle: PreviewAngleCallback,
}

impl PreviewBinding {
    pub(crate) fn same_binding(&self, other: &Self) -> bool {
        let base = self.paused == other.paused && self.session.ptr_eq(&other.session);
        #[cfg(target_os = "ios")]
        {
            base && self.device.ptr_eq(&other.device) && self.facing == other.facing
        }
        #[cfg(not(target_os = "ios"))]
        {
            base
        }
    }
}

#[derive(Clone)]
struct OwnedBinding {
    capture_id: u64,
    binding: PreviewBinding,
}

#[derive(Default)]
struct Registry {
    views: HashMap<PreviewViewId, ViewBindingNotifier>,
    bindings: HashMap<PreviewViewId, OwnedBinding>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

fn with_registry<R>(update: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard: MutexGuard<'_, Option<Registry>> = REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(guard.get_or_insert_with(Registry::default))
}

pub(crate) fn register_view(view_id: PreviewViewId, on_changed: impl Fn() + Send + Sync + 'static) {
    let notifier: ViewBindingNotifier = Arc::new(on_changed);
    with_registry(|registry| {
        registry.views.insert(view_id, notifier.clone());
    });
    notifier();
}

pub(crate) fn unregister_view(view_id: PreviewViewId) {
    with_registry(|registry| {
        registry.views.remove(&view_id);
    });
}

pub(crate) fn binding_for(view_id: PreviewViewId) -> Option<PreviewBinding> {
    with_registry(|registry| {
        registry
            .bindings
            .get(&view_id)
            .map(|entry| entry.binding.clone())
    })
}

pub(crate) fn sync_capture_views(
    capture_id: u64,
    view_ids: &[PreviewViewId],
    binding: Option<PreviewBinding>,
) {
    let notifications: Vec<ViewBindingNotifier> = with_registry(|registry| {
        let mut updates = Vec::new();
        let stale: Vec<PreviewViewId> = registry
            .bindings
            .iter()
            .filter(|(view_id, entry)| {
                entry.capture_id == capture_id && (binding.is_none() || !view_ids.contains(view_id))
            })
            .map(|(view_id, _)| *view_id)
            .collect();
        for view_id in stale {
            registry.bindings.remove(&view_id);
            if let Some(notifier) = registry.views.get(&view_id) {
                updates.push(notifier.clone());
            }
        }
        if let Some(binding) = binding {
            for &view_id in view_ids {
                let unchanged = registry.bindings.get(&view_id).is_some_and(|existing| {
                    existing.capture_id == capture_id && existing.binding.same_binding(&binding)
                });
                if unchanged {
                    continue;
                }
                registry.bindings.insert(
                    view_id,
                    OwnedBinding {
                        capture_id,
                        binding: binding.clone(),
                    },
                );
                if let Some(notifier) = registry.views.get(&view_id) {
                    updates.push(notifier.clone());
                }
            }
        }
        updates
    });
    for notifier in notifications {
        notifier();
    }
}

pub(crate) fn without_animation(update: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    update();
    CATransaction::commit();
}

pub(crate) fn sync_preview_layer_bounds(layer: &AVCaptureVideoPreviewLayer, bounds: CGRect) {
    let layer_bounds = CGRect::new(CGPoint::ZERO, bounds.size);
    let center = CGPoint::new(
        bounds.origin.x + bounds.size.width * 0.5,
        bounds.origin.y + bounds.size.height * 0.5,
    );
    without_animation(|| {
        layer.setBounds(layer_bounds);
        layer.setPosition(center);
    });
}

pub(crate) fn apply_preview_layer_fit(layer: &AVCaptureVideoPreviewLayer, fit: CameraViewFit) {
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
            // SAFETY: `gravity` is a valid `AVLayerVideoGravity` constant and `layer` is live.
            unsafe { layer.setVideoGravity(gravity) };
        });
    }
}

pub(crate) fn apply_preview_connection_mirror_and_pause(
    layer: &AVCaptureVideoPreviewLayer,
    connection: Option<&AVCaptureConnection>,
    mirrored: bool,
    paused: bool,
) {
    if let Some(connection) = connection {
        // SAFETY: `connection` is a live `AVCaptureConnection`.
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
        // SAFETY: `connection` is a live `AVCaptureConnection`.
        unsafe { connection.setEnabled(!paused) };
    } else {
        // SAFETY: `CATransform3DIdentity` is a static immutable QuartzCore constant.
        layer.setTransform(unsafe { CATransform3DIdentity });
    }
}
