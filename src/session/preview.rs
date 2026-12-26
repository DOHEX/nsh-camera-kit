use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use super::SessionInner;
use crate::backend::{AttachedPreviews, PreviewAttachment, PreviewViewId};
use crate::channel::EventChannel;
use crate::frame::Rotation;
use crate::geometry::{CameraViewFit, CameraViewMirror, ViewfinderGeometry};
use crate::types::{CameraDevice, CameraFacing, CameraFormat};

type PreviewCallback = Box<dyn Fn(u64, PreviewSnapshot) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct PreviewSnapshot {
    pub(crate) facing: Option<CameraFacing>,
    pub(crate) format: Option<CameraFormat>,
    pub(crate) rotation: Rotation,
}

impl PreviewSnapshot {
    pub(crate) const fn effective_mirrored(self, mirror: CameraViewMirror) -> bool {
        mirror.resolve(self.facing)
    }

    pub(crate) fn geometry(
        self,
        view_size: Option<(f64, f64)>,
        fit: CameraViewFit,
        mirror: CameraViewMirror,
    ) -> Option<ViewfinderGeometry> {
        let (view_width, view_height) = view_size?;
        let format = self.format?;
        ViewfinderGeometry::new(
            view_width,
            view_height,
            format.width,
            format.height,
            self.rotation,
            fit,
            self.effective_mirrored(mirror),
        )
        .ok()
    }
}

struct PreviewObserverEntry {
    id: u64,
    active: Arc<AtomicBool>,
    last_revision: AtomicU64,
    callback: PreviewCallback,
}

impl PreviewObserverEntry {
    fn notify(&self, revision: u64, snapshot: PreviewSnapshot) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        if self
            .last_revision
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (revision > current).then_some(revision)
            })
            .is_err()
        {
            return;
        }
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        (self.callback)(revision, snapshot);
    }

    fn deactivate(&self) -> bool {
        self.active.swap(false, Ordering::AcqRel)
    }
}

struct PreviewRegistryState {
    snapshot: PreviewSnapshot,
    revision: u64,
    next_observer_id: u64,
    observers: Arc<[Arc<PreviewObserverEntry>]>,
}

struct PreviewRegistry {
    state: Mutex<PreviewRegistryState>,
}

impl PreviewRegistry {
    fn new() -> Self {
        Self {
            state: Mutex::new(PreviewRegistryState {
                snapshot: PreviewSnapshot::default(),
                revision: 0,
                next_observer_id: 1,
                observers: Arc::new([]),
            }),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, PreviewRegistryState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn snapshot(&self) -> PreviewSnapshot {
        self.lock_state().snapshot
    }

    fn register(
        self: &Arc<Self>,
        callback: PreviewCallback,
    ) -> (u64, PreviewSnapshot, PreviewObserverRegistration) {
        let mut state = self.lock_state();
        let entry_id = state.next_observer_id;
        state.next_observer_id = entry_id.wrapping_add(1);
        let active = Arc::new(AtomicBool::new(true));
        let entry = Arc::new(PreviewObserverEntry {
            id: entry_id,
            active: active.clone(),
            last_revision: AtomicU64::new(state.revision),
            callback,
        });
        state.observers = state.observers.iter().cloned().chain([entry]).collect();
        let revision = state.revision;
        let snapshot = state.snapshot;
        (
            revision,
            snapshot,
            PreviewObserverRegistration {
                registry: Arc::downgrade(self),
                entry_id,
                active,
            },
        )
    }

    fn remove_observer(&self, id: u64) {
        let mut state = self.lock_state();
        state.observers = state
            .observers
            .iter()
            .filter(|entry| entry.id != id)
            .cloned()
            .collect();
    }

    fn update(
        &self,
        update: impl FnOnce(PreviewSnapshot) -> PreviewSnapshot,
    ) -> Option<PreviewNotification> {
        let mut state = self.lock_state();
        let next = update(state.snapshot);
        if next == state.snapshot {
            return None;
        }
        state.revision = state.revision.wrapping_add(1);
        state.snapshot = next;
        let revision = state.revision;
        let observers = state.observers.clone();
        Some(PreviewNotification {
            revision,
            snapshot: next,
            observers,
        })
    }

    fn clear_observers(&self) {
        let observers = {
            let mut state = self.lock_state();
            std::mem::replace(&mut state.observers, Arc::new([]))
        };
        for entry in observers.iter() {
            entry.deactivate();
        }
        drop(observers);
    }
}

pub(super) struct PreviewNotification {
    revision: u64,
    snapshot: PreviewSnapshot,
    observers: Arc<[Arc<PreviewObserverEntry>]>,
}

impl PreviewNotification {
    pub(super) fn emit(self) {
        for observer in self.observers.iter() {
            observer.notify(self.revision, self.snapshot);
        }
    }
}

pub(super) fn emit_preview(notification: Option<PreviewNotification>) {
    if let Some(notification) = notification {
        notification.emit();
    }
}

pub(super) struct PreviewObserverRegistration {
    registry: Weak<PreviewRegistry>,
    entry_id: u64,
    active: Arc<AtomicBool>,
}

impl PreviewObserverRegistration {
    pub(super) fn cancel(&self) {
        if !self.active.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(registry) = self.registry.upgrade() {
            registry.remove_observer(self.entry_id);
        }
    }
}

impl Drop for PreviewObserverRegistration {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct CloseOnDrop(Arc<EventChannel<(u64, PreviewSnapshot)>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct PreviewSubscriptionState {
    channel: Arc<EventChannel<(u64, PreviewSnapshot)>>,
    closed: AtomicBool,
    last_seen_revision: AtomicU64,
    registration: PreviewObserverRegistration,
}

impl PreviewSubscriptionState {
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.channel.close();
        self.registration.cancel();
    }
}

pub(crate) struct PreviewUpdates {
    state: Arc<PreviewSubscriptionState>,
}

impl PreviewUpdates {
    pub(crate) async fn next(&self) -> Option<PreviewSnapshot> {
        loop {
            let (revision, snapshot) = self.state.channel.next().await?;
            if self.state.closed.load(Ordering::Acquire) {
                return None;
            }
            if self
                .state
                .last_seen_revision
                .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    (revision > current).then_some(revision)
                })
                .is_ok()
            {
                return Some(snapshot);
            }
        }
    }

    pub(crate) fn close(&self) {
        self.state.close();
    }
}

impl Drop for PreviewUpdates {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) struct PreviewAttachmentHandle {
    view_id: PreviewViewId,
    detached: AtomicBool,
    state: Arc<PreviewSubscriptionState>,
    session: Weak<SessionInner>,
}

impl PreviewAttachmentHandle {
    pub(crate) fn detach(&self) {
        if self.detached.swap(true, Ordering::AcqRel) {
            return;
        }
        self.state.close();
        if let Some(inner) = self.session.upgrade() {
            inner.detach_preview(self.view_id);
        }
    }
}

impl Drop for PreviewAttachmentHandle {
    fn drop(&mut self) {
        self.detach();
    }
}

pub(super) struct SessionPreviews {
    attached: Arc<AttachedPreviews>,
    registry: Arc<PreviewRegistry>,
}

impl SessionPreviews {
    pub(super) fn new() -> Self {
        Self {
            attached: Arc::new(AttachedPreviews::new()),
            registry: Arc::new(PreviewRegistry::new()),
        }
    }

    pub(super) fn attached(&self) -> Arc<AttachedPreviews> {
        self.attached.clone()
    }

    pub(super) fn attach(&self, attachment: PreviewAttachment) -> bool {
        self.attached.attach(attachment)
    }

    pub(super) fn update(&self, attachment: PreviewAttachment) -> bool {
        self.attached.update(attachment)
    }

    pub(super) fn detach(&self, view_id: PreviewViewId) -> bool {
        self.attached.detach(view_id)
    }

    #[cfg(test)]
    pub(super) fn subscribe(
        &self,
        observer: impl Fn(PreviewSnapshot) + Send + Sync + 'static,
    ) -> (PreviewSnapshot, PreviewObserverRegistration) {
        let (_, snapshot, registration) = self
            .registry
            .register(Box::new(move |_, snapshot| observer(snapshot)));
        (snapshot, registration)
    }

    pub(super) fn subscribe_channel(
        &self,
        view_id: PreviewViewId,
        session: Weak<SessionInner>,
    ) -> (PreviewSnapshot, PreviewUpdates, PreviewAttachmentHandle) {
        let channel = Arc::new(EventChannel::new());
        let observer_channel = CloseOnDrop(channel.clone());
        let (initial_revision, initial, registration) =
            self.registry.register(Box::new(move |revision, snapshot| {
                observer_channel.0.push((revision, snapshot));
            }));
        let state = Arc::new(PreviewSubscriptionState {
            channel,
            closed: AtomicBool::new(false),
            last_seen_revision: AtomicU64::new(initial_revision),
            registration,
        });
        let updates = PreviewUpdates {
            state: state.clone(),
        };
        let handle = PreviewAttachmentHandle {
            view_id,
            detached: AtomicBool::new(false),
            state,
            session,
        };
        (initial, updates, handle)
    }

    pub(super) fn set_active(
        &self,
        device: &CameraDevice,
        format: CameraFormat,
        rotation: Rotation,
    ) -> Option<PreviewNotification> {
        let facing = Some(device.facing);
        let format = Some(format);
        self.registry.update(move |_| PreviewSnapshot {
            facing,
            format,
            rotation,
        })
    }

    pub(super) fn set_device_and_format(
        &self,
        device: &CameraDevice,
        format: CameraFormat,
    ) -> Option<PreviewNotification> {
        let facing = Some(device.facing);
        let format = Some(format);
        self.registry.update(move |current| PreviewSnapshot {
            facing,
            format,
            rotation: current.rotation,
        })
    }

    pub(super) fn set_facing(&self, facing: CameraFacing) -> Option<PreviewNotification> {
        self.registry.update(move |current| PreviewSnapshot {
            facing: Some(facing),
            ..current
        })
    }

    pub(super) fn set_rotation(&self, rotation: Rotation) -> Option<PreviewNotification> {
        self.registry.update(move |current| PreviewSnapshot {
            rotation,
            ..current
        })
    }

    pub(super) fn clear_active(&self) -> Option<PreviewNotification> {
        self.registry.update(|_| PreviewSnapshot::default())
    }

    pub(super) fn clear_observers(&self) {
        self.registry.clear_observers();
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::geometry::ViewRect;
    use crate::types::Lens;

    fn sample_device(id: &str, facing: CameraFacing) -> CameraDevice {
        CameraDevice::new(id, id, facing, Lens::Wide)
    }

    fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        pin!(future).poll(&mut cx)
    }

    #[test]
    fn attachment_stack_orders_handoff_preserves_order_on_update_and_is_idempotent() {
        let previews = SessionPreviews::new();
        let a = PreviewViewId::from_raw(1);
        let b = PreviewViewId::from_raw(2);
        let attach_a = PreviewAttachment {
            view_id: a,
            fit: CameraViewFit::Cover,
            mirror: CameraViewMirror::Auto,
        };
        let attach_b = PreviewAttachment {
            view_id: b,
            fit: CameraViewFit::Contain,
            mirror: CameraViewMirror::On,
        };

        assert!(previews.attach(attach_a));
        assert!(!previews.attach(attach_a));
        assert!(previews.attach(attach_b));
        assert!(!previews.attach(attach_b));
        assert_eq!(previews.attached().snapshot(), vec![attach_a, attach_b]);

        let updated_a = PreviewAttachment {
            fit: CameraViewFit::Contain,
            ..attach_a
        };
        assert!(previews.update(updated_a));
        assert!(!previews.update(updated_a));
        assert_eq!(previews.attached().snapshot(), vec![updated_a, attach_b]);

        let missing = PreviewAttachment {
            view_id: PreviewViewId::from_raw(99),
            fit: CameraViewFit::Cover,
            mirror: CameraViewMirror::Auto,
        };
        assert!(!previews.update(missing));

        assert!(previews.attach(updated_a));
        assert_eq!(previews.attached().snapshot(), vec![attach_b, updated_a]);

        assert!(previews.detach(updated_a.view_id));
        assert!(!previews.detach(updated_a.view_id));
        assert_eq!(previews.attached().snapshot(), vec![attach_b]);

        assert!(previews.detach(b));
        assert!(previews.attached().snapshot().is_empty());
    }

    #[test]
    fn snapshot_transitions_update_fields_and_suppress_equivalent_notifications() {
        let previews = SessionPreviews::new();
        let received = Arc::new(Mutex::new(Vec::new()));
        let recorded = received.clone();
        let (initial, _sub) = previews.subscribe(move |snapshot| {
            recorded.lock().unwrap().push(snapshot);
        });
        assert_eq!(initial, PreviewSnapshot::default());

        assert!(previews.clear_active().is_none());

        let back = sample_device("back", CameraFacing::Back);
        let front = sample_device("front", CameraFacing::Front);
        let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
        let hd = CameraFormat::new(1280, 720, 15.0, 60.0);

        let n1 = previews
            .set_active(&back, fhd, Rotation::Upright)
            .expect("initial active snapshot emits");
        assert!(previews.set_active(&back, fhd, Rotation::Upright).is_none());
        assert!(previews.set_device_and_format(&back, fhd).is_none());
        assert!(previews.set_facing(CameraFacing::Back).is_none());
        assert!(previews.set_rotation(Rotation::Upright).is_none());
        n1.emit();

        let n2 = previews
            .set_device_and_format(&back, hd)
            .expect("format change emits");
        n2.emit();

        let n3 = previews
            .set_rotation(Rotation::Clockwise90)
            .expect("rotation change emits");
        n3.emit();

        let n4 = previews
            .set_device_and_format(&front, hd)
            .expect("facing change emits");
        n4.emit();

        let n5 = previews
            .set_facing(CameraFacing::External)
            .expect("hotplug facing change emits");
        assert!(previews.set_facing(CameraFacing::External).is_none());
        n5.emit();

        let n6 = previews.clear_active().expect("clear emits");
        assert!(previews.clear_active().is_none());
        n6.emit();

        assert_eq!(previews.registry.snapshot(), PreviewSnapshot::default());
        assert_eq!(
            *received.lock().unwrap(),
            vec![
                PreviewSnapshot {
                    facing: Some(CameraFacing::Back),
                    format: Some(fhd),
                    rotation: Rotation::Upright,
                },
                PreviewSnapshot {
                    facing: Some(CameraFacing::Back),
                    format: Some(hd),
                    rotation: Rotation::Upright,
                },
                PreviewSnapshot {
                    facing: Some(CameraFacing::Back),
                    format: Some(hd),
                    rotation: Rotation::Clockwise90,
                },
                PreviewSnapshot {
                    facing: Some(CameraFacing::Front),
                    format: Some(hd),
                    rotation: Rotation::Clockwise90,
                },
                PreviewSnapshot {
                    facing: Some(CameraFacing::External),
                    format: Some(hd),
                    rotation: Rotation::Clockwise90,
                },
                PreviewSnapshot::default(),
            ]
        );
    }

    #[test]
    fn out_of_order_notifications_do_not_regress_observers() {
        let previews = SessionPreviews::new();
        let received = Arc::new(Mutex::new(Vec::new()));
        let recorded = received.clone();
        let (_, _sub) = previews.subscribe(move |snapshot| {
            recorded.lock().unwrap().push(snapshot);
        });

        let back = sample_device("back", CameraFacing::Back);
        let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
        let older = previews.set_active(&back, fhd, Rotation::Upright).unwrap();
        let newer = previews.set_rotation(Rotation::Clockwise90).unwrap();

        newer.emit();
        older.emit();

        let expected = PreviewSnapshot {
            facing: Some(CameraFacing::Back),
            format: Some(fhd),
            rotation: Rotation::Clockwise90,
        };
        assert_eq!(*received.lock().unwrap(), vec![expected]);

        let (_, updates, handle) =
            previews.subscribe_channel(PreviewViewId::from_raw(9), Weak::new());
        let current_rev = updates.state.last_seen_revision.load(Ordering::Acquire);
        updates.state.channel.push((current_rev + 2, expected));
        updates.state.channel.push((
            current_rev + 1,
            PreviewSnapshot {
                facing: Some(CameraFacing::Front),
                format: Some(fhd),
                rotation: Rotation::Upright,
            },
        ));
        let latest = PreviewSnapshot {
            facing: Some(CameraFacing::Back),
            format: Some(fhd),
            rotation: Rotation::Clockwise180,
        };
        updates.state.channel.push((current_rev + 3, latest));
        assert_eq!(poll_once(updates.next()), Poll::Ready(Some(expected)));
        assert_eq!(poll_once(updates.next()), Poll::Ready(Some(latest)));
        handle.detach();
    }

    #[test]
    fn cancellation_reentrancy_and_clear_observers_clean_up_without_deadlock() {
        let previews = Arc::new(SessionPreviews::new());
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let self_sub: Arc<Mutex<Option<PreviewObserverRegistration>>> = Arc::new(Mutex::new(None));
        let sibling_sub: Arc<Mutex<Option<PreviewObserverRegistration>>> =
            Arc::new(Mutex::new(None));
        let late_sub: Arc<Mutex<Option<PreviewObserverRegistration>>> = Arc::new(Mutex::new(None));

        *self_sub.lock().unwrap() = Some({
            let previews_for_cb = previews.clone();
            let log = log.clone();
            let self_sub = self_sub.clone();
            let sibling_sub = sibling_sub.clone();
            let late_sub = late_sub.clone();
            let (_, sub) = previews.subscribe(move |_| {
                log.lock().unwrap().push("self");
                drop(self_sub.lock().unwrap().take());
                drop(sibling_sub.lock().unwrap().take());
                let late_log = log.clone();
                let (_, sub) = previews_for_cb.subscribe(move |_| {
                    late_log.lock().unwrap().push("late");
                });
                *late_sub.lock().unwrap() = Some(sub);
            });
            sub
        });
        *sibling_sub.lock().unwrap() = Some({
            let log = log.clone();
            let (_, sub) = previews.subscribe(move |_| {
                log.lock().unwrap().push("sibling");
            });
            sub
        });

        let (_, updates, handle) =
            previews.subscribe_channel(PreviewViewId::from_raw(7), Weak::new());

        let first = previews.set_rotation(Rotation::Clockwise90).unwrap();
        first.emit();
        assert_eq!(*log.lock().unwrap(), vec!["self"]);
        assert_eq!(
            poll_once(updates.next()),
            Poll::Ready(Some(PreviewSnapshot {
                facing: None,
                format: None,
                rotation: Rotation::Clockwise90,
            }))
        );

        let next = previews.set_rotation(Rotation::Clockwise180).unwrap();
        next.emit();
        assert_eq!(*log.lock().unwrap(), vec!["self", "late"]);
        assert_eq!(
            poll_once(updates.next()),
            Poll::Ready(Some(PreviewSnapshot {
                facing: None,
                format: None,
                rotation: Rotation::Clockwise180,
            }))
        );

        previews.clear_observers();
        assert_eq!(poll_once(updates.next()), Poll::Ready(None));
        emit_preview(previews.set_rotation(Rotation::Clockwise270));
        assert_eq!(*log.lock().unwrap(), vec!["self", "late"]);

        handle.detach();
    }

    #[test]
    fn snapshot_derives_effective_mirroring_and_geometry() {
        let missing_format = PreviewSnapshot {
            facing: Some(CameraFacing::Front),
            format: None,
            rotation: Rotation::Upright,
        };
        assert!(missing_format.effective_mirrored(CameraViewMirror::Auto));
        assert!(!missing_format.effective_mirrored(CameraViewMirror::Off));
        assert!(missing_format.effective_mirrored(CameraViewMirror::On));
        assert_eq!(
            missing_format.geometry(
                Some((400.0, 300.0)),
                CameraViewFit::Cover,
                CameraViewMirror::Auto
            ),
            None
        );

        let active = PreviewSnapshot {
            facing: Some(CameraFacing::Front),
            format: Some(CameraFormat::new(1920, 1080, 15.0, 30.0)),
            rotation: Rotation::Clockwise90,
        };
        assert_eq!(
            active.geometry(None, CameraViewFit::Contain, CameraViewMirror::Auto),
            None
        );
        let geo = active
            .geometry(
                Some((300.0, 600.0)),
                CameraViewFit::Contain,
                CameraViewMirror::Auto,
            )
            .expect("valid snapshot produces geometry");
        assert!(geo.mirrored);
        assert_eq!(geo.rotation, Rotation::Clockwise90);
        assert_eq!(geo.fit, CameraViewFit::Contain);
        assert_eq!(
            geo.content_rect,
            ViewRect::new(0.0, 33.333333333333314, 300.0, 533.3333333333334)
        );

        let unmirrored = active
            .geometry(
                Some((300.0, 600.0)),
                CameraViewFit::Contain,
                CameraViewMirror::Off,
            )
            .expect("valid snapshot produces geometry");
        assert!(!unmirrored.mirrored);
    }
}
