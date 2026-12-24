use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, sel};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSOperationQueue};
use objc2_ui_kit::{
    UIApplication, UIDevice, UIDeviceOrientationDidChangeNotification, UISceneActivationState,
    UIWindow, UIWindowScene,
};

use crate::apple::mapping::{
    IosDeviceOrientation, IosInterfaceOrientation, resolve_interface_orientation,
};
use crate::backend::BackendSubscription;

type OrientationWatcher = Arc<dyn Fn(IosInterfaceOrientation) + Send + Sync>;

static ORIENTATION: AtomicU8 = AtomicU8::new(IosInterfaceOrientation::Portrait.to_u8());
static NEXT_WATCHER: AtomicU64 = AtomicU64::new(1);
static WATCHERS: Mutex<Vec<(u64, OrientationWatcher)>> = Mutex::new(Vec::new());

struct ObserverToken {
    _device_changed: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

// SAFETY: `NSNotificationCenter` observer tokens are opaque immutable handles retained for the process lifetime.
unsafe impl Send for ObserverToken {}
// SAFETY: `NSNotificationCenter` observer tokens are never mutated after creation.
unsafe impl Sync for ObserverToken {}

fn watchers() -> MutexGuard<'static, Vec<(u64, OrientationWatcher)>> {
    WATCHERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn current_cached() -> IosInterfaceOrientation {
    IosInterfaceOrientation::from_u8(ORIENTATION.load(Ordering::Acquire))
}

pub(crate) fn current() -> IosInterfaceOrientation {
    ensure_listening();
    if let Some(mtm) = MainThreadMarker::new() {
        return refresh_now(mtm, None);
    }
    current_cached()
}

pub(crate) fn refresh_from_window(
    mtm: MainThreadMarker,
    window: Option<&UIWindow>,
) -> IosInterfaceOrientation {
    ensure_listening_on_main(mtm);
    refresh_now(mtm, window)
}

pub(crate) fn watch(
    watcher: impl Fn(IosInterfaceOrientation) + Send + Sync + 'static,
) -> BackendSubscription {
    ensure_listening();
    let id = NEXT_WATCHER.fetch_add(1, Ordering::Relaxed);
    watchers().push((id, Arc::new(watcher)));
    BackendSubscription::new(move || watchers().retain(|(entry, _)| *entry != id))
}

fn ensure_listening() {
    if let Some(mtm) = MainThreadMarker::new() {
        ensure_listening_on_main(mtm);
        let _ = refresh_now(mtm, None);
        return;
    }
    DispatchQueue::main().exec_async(|| {
        if let Some(mtm) = MainThreadMarker::new() {
            ensure_listening_on_main(mtm);
            let _ = refresh_now(mtm, None);
        }
    });
}

fn ensure_listening_on_main(mtm: MainThreadMarker) {
    static OBSERVER: OnceLock<ObserverToken> = OnceLock::new();
    let _ = OBSERVER.get_or_init(|| {
        UIDevice::currentDevice(mtm).beginGeneratingDeviceOrientationNotifications();
        let center = NSNotificationCenter::defaultCenter();
        let main_queue = NSOperationQueue::mainQueue();
        let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    let _ = refresh_now(mtm, None);
                    DispatchQueue::main().exec_async(|| {
                        if let Some(mtm) = MainThreadMarker::new() {
                            let _ = refresh_now(mtm, None);
                        }
                    });
                }
            }));
        });
        // SAFETY: `UIDeviceOrientationDidChangeNotification` is a static framework constant and the block is retained for the process lifetime.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(UIDeviceOrientationDidChangeNotification),
                None,
                Some(&main_queue),
                &block,
            )
        };
        ObserverToken {
            _device_changed: token,
        }
    });
}

fn refresh_now(mtm: MainThreadMarker, window: Option<&UIWindow>) -> IosInterfaceOrientation {
    let scene = scene_interface_orientation(mtm, window);
    let device =
        IosDeviceOrientation::from_ui_device_raw(UIDevice::currentDevice(mtm).orientation().0);
    let previous = current_cached();
    let next = resolve_interface_orientation(scene, device, previous);
    if ORIENTATION.swap(next.to_u8(), Ordering::AcqRel) != next.to_u8() {
        let notified: Vec<OrientationWatcher> = watchers()
            .iter()
            .map(|(_, watcher)| watcher.clone())
            .collect();
        for watcher in notified {
            watcher(next);
        }
    }
    next
}

fn read_window_scene_orientation(scene: &UIWindowScene) -> Option<IosInterfaceOrientation> {
    if scene.respondsToSelector(sel!(effectiveGeometry)) {
        return IosInterfaceOrientation::from_ui_interface_raw(
            scene.effectiveGeometry().interfaceOrientation().0,
        );
    }
    #[allow(deprecated)]
    IosInterfaceOrientation::from_ui_interface_raw(scene.interfaceOrientation().0)
}

fn scene_interface_orientation(
    mtm: MainThreadMarker,
    window: Option<&UIWindow>,
) -> Option<IosInterfaceOrientation> {
    if let Some(scene) = window.and_then(UIWindow::windowScene)
        && let Some(orientation) = read_window_scene_orientation(&scene)
    {
        return Some(orientation);
    }
    let scenes = UIApplication::sharedApplication(mtm)
        .connectedScenes()
        .allObjects();
    let mut fallback = None;
    for index in 0..scenes.count() {
        let scene = scenes.objectAtIndex(index);
        let Ok(window_scene) = scene.downcast::<UIWindowScene>() else {
            continue;
        };
        let Some(orientation) = read_window_scene_orientation(&window_scene) else {
            continue;
        };
        if window_scene.activationState() == UISceneActivationState::ForegroundActive {
            return Some(orientation);
        }
        if fallback.is_none() {
            fallback = Some(orientation);
        }
    }
    fallback
}
