use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::backend::PreviewViewId;

type ViewNotifier = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CaptureId(u64);

impl CaptureId {
    pub(crate) const fn new(raw: u64) -> Self {
        Self(raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreviewPixelFormat {
    Rgba,
    Bgra,
}

#[derive(Debug, Clone)]
pub(crate) struct PreviewFrame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: PreviewPixelFormat,
    pub(crate) stride: usize,
    pub(crate) bytes: Arc<[u8]>,
}

#[derive(Debug, Clone)]
pub(crate) enum PreviewUpdate {
    Frame(Arc<PreviewFrame>),
    Clear,
}

struct RegisteredView {
    notifier: ViewNotifier,
    pending: Option<PreviewUpdate>,
    scheduled: bool,
}

#[derive(Default)]
struct CaptureEntry {
    view_ids: Vec<PreviewViewId>,
    latest_frame: Option<Arc<PreviewFrame>>,
}

#[derive(Default)]
struct Registry {
    views: HashMap<PreviewViewId, RegisteredView>,
    view_owner: HashMap<PreviewViewId, CaptureId>,
    captures: HashMap<CaptureId, CaptureEntry>,
}

impl Registry {
    fn queue_update(
        &mut self,
        view_id: PreviewViewId,
        update: PreviewUpdate,
    ) -> Option<ViewNotifier> {
        let view = self.views.get_mut(&view_id)?;
        view.pending = Some(update);
        if view.scheduled {
            None
        } else {
            view.scheduled = true;
            Some(view.notifier.clone())
        }
    }

    fn detach_view(
        &mut self,
        capture_id: CaptureId,
        view_id: PreviewViewId,
    ) -> Option<ViewNotifier> {
        if self.view_owner.get(&view_id) == Some(&capture_id) {
            self.view_owner.remove(&view_id);
            self.queue_update(view_id, PreviewUpdate::Clear)
        } else {
            None
        }
    }
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

fn with_registry<R>(update: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard: MutexGuard<'_, Option<Registry>> = REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(guard.get_or_insert_with(Registry::default))
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn register_view(view_id: PreviewViewId, on_changed: impl Fn() + Send + Sync + 'static) {
    let notifier: ViewNotifier = Arc::new(on_changed);
    let immediate = with_registry(|registry| {
        let initial_frame = registry
            .view_owner
            .get(&view_id)
            .copied()
            .and_then(|capture_id| registry.captures.get(&capture_id))
            .and_then(|entry| entry.latest_frame.clone());
        let scheduled = initial_frame.is_some();
        registry.views.insert(
            view_id,
            RegisteredView {
                notifier: notifier.clone(),
                pending: initial_frame.map(PreviewUpdate::Frame),
                scheduled,
            },
        );
        scheduled.then_some(notifier)
    });
    if let Some(notifier) = immediate {
        notifier();
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn unregister_view(view_id: PreviewViewId) {
    with_registry(|registry| {
        registry.views.remove(&view_id);
    });
}

pub(crate) fn sync_capture_views(capture_id: CaptureId, view_ids: &[PreviewViewId], active: bool) {
    let notifications = with_registry(|registry| {
        let mut notify = Vec::new();
        let previous_views = registry
            .captures
            .get(&capture_id)
            .map(|entry| entry.view_ids.clone())
            .unwrap_or_default();

        if !active {
            registry.captures.remove(&capture_id);
            for view_id in previous_views {
                if let Some(notifier) = registry.detach_view(capture_id, view_id) {
                    notify.push(notifier);
                }
            }
            return notify;
        }

        for view_id in &previous_views {
            if !view_ids.contains(view_id)
                && let Some(notifier) = registry.detach_view(capture_id, *view_id)
            {
                notify.push(notifier);
            }
        }

        let latest_frame = registry
            .captures
            .entry(capture_id)
            .or_default()
            .latest_frame
            .clone();
        if let Some(entry) = registry.captures.get_mut(&capture_id) {
            entry.view_ids = view_ids.to_vec();
        }

        for &view_id in view_ids {
            let previous_owner = registry.view_owner.insert(view_id, capture_id);
            if previous_owner != Some(capture_id)
                && let Some(frame) = latest_frame.as_ref()
                && let Some(notifier) =
                    registry.queue_update(view_id, PreviewUpdate::Frame(frame.clone()))
            {
                notify.push(notifier);
            }
        }

        notify
    });
    for notifier in notifications {
        notifier();
    }
}

pub(crate) fn publish_frame(capture_id: CaptureId, frame: Arc<PreviewFrame>) {
    let notifications = with_registry(|registry| {
        let Some(entry) = registry.captures.get_mut(&capture_id) else {
            return Vec::new();
        };
        entry.latest_frame = Some(frame.clone());
        let view_ids = entry.view_ids.clone();
        let mut notify = Vec::new();
        for view_id in view_ids {
            if registry.view_owner.get(&view_id) == Some(&capture_id)
                && let Some(notifier) =
                    registry.queue_update(view_id, PreviewUpdate::Frame(frame.clone()))
            {
                notify.push(notifier);
            }
        }
        notify
    });
    for notifier in notifications {
        notifier();
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn take_update(view_id: PreviewViewId) -> Option<PreviewUpdate> {
    with_registry(|registry| {
        let view = registry.views.get_mut(&view_id)?;
        view.scheduled = false;
        view.pending.take()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn dummy_frame(tag: u8) -> Arc<PreviewFrame> {
        Arc::new(PreviewFrame {
            width: 2,
            height: 2,
            format: PreviewPixelFormat::Rgba,
            stride: 8,
            bytes: Arc::from(vec![tag; 16]),
        })
    }

    #[test]
    fn preview_registry_coalesces_frames_hands_off_across_views_and_ignores_stopped_publish() {
        let view_a = PreviewViewId::from_raw(900_001);
        let view_b = PreviewViewId::from_raw(900_002);
        let capture_id = CaptureId::new(900_010);

        let notify_a = Arc::new(AtomicUsize::new(0));
        let notify_a_cb = notify_a.clone();
        register_view(view_a, move || {
            notify_a_cb.fetch_add(1, Ordering::Relaxed);
        });

        sync_capture_views(capture_id, &[view_a], true);
        publish_frame(capture_id, dummy_frame(1));
        publish_frame(capture_id, dummy_frame(2));
        publish_frame(capture_id, dummy_frame(3));

        assert_eq!(notify_a.load(Ordering::Relaxed), 1);
        match take_update(view_a) {
            Some(PreviewUpdate::Frame(frame)) => {
                assert_eq!(frame.width, 2);
                assert_eq!(frame.height, 2);
                assert_eq!(frame.format, PreviewPixelFormat::Rgba);
                assert_eq!(frame.stride, 8);
                assert_eq!(frame.bytes[0], 3);
            }
            other => panic!("expected latest frame 3, got {other:?}"),
        }
        assert!(take_update(view_a).is_none());

        let notify_b = Arc::new(AtomicUsize::new(0));
        let notify_b_cb = notify_b.clone();
        register_view(view_b, move || {
            notify_b_cb.fetch_add(1, Ordering::Relaxed);
        });
        sync_capture_views(capture_id, &[view_a, view_b], true);
        assert_eq!(notify_b.load(Ordering::Relaxed), 1);
        match take_update(view_b) {
            Some(PreviewUpdate::Frame(frame)) => assert_eq!(frame.bytes[0], 3),
            other => panic!("expected warm handoff frame 3 on view_b, got {other:?}"),
        }

        sync_capture_views(capture_id, &[view_b], true);
        assert!(matches!(take_update(view_a), Some(PreviewUpdate::Clear)));

        sync_capture_views(capture_id, &[], false);
        assert!(matches!(take_update(view_b), Some(PreviewUpdate::Clear)));

        publish_frame(capture_id, dummy_frame(9));
        assert!(with_registry(|registry| !registry
            .captures
            .contains_key(&capture_id)));
        assert!(take_update(view_b).is_none());

        unregister_view(view_a);
        unregister_view(view_b);
    }
}
