use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::lease::DeviceLease;
use crate::backend::{BackendSubscription, CameraBackend, CaptureHandle};
use crate::error::CameraError;

static NEXT_CAPTURE_TOKEN: AtomicU64 = AtomicU64::new(1);
static NEXT_DEVICE_SUBSCRIPTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CaptureIdentity {
    pub(super) generation: u64,
    pub(super) capture_token: u64,
    pub(super) subscription_id: u64,
}

impl CaptureIdentity {
    pub(super) fn next(generation: u64) -> Self {
        Self {
            generation,
            capture_token: NEXT_CAPTURE_TOKEN.fetch_add(1, Ordering::Relaxed),
            subscription_id: NEXT_DEVICE_SUBSCRIPTION_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}

pub(super) struct DeviceWatch {
    subscription_id: u64,
    device_id: String,
    backend: Arc<dyn CameraBackend>,
    subscription: Option<BackendSubscription>,
}

impl DeviceWatch {
    pub(super) fn subscribe(
        backend: Arc<dyn CameraBackend>,
        device_id: String,
        subscribe_fn: impl FnOnce(&Arc<dyn CameraBackend>, u64, String) -> BackendSubscription,
    ) -> Self {
        let subscription_id = NEXT_DEVICE_SUBSCRIPTION_ID.fetch_add(1, Ordering::Relaxed);
        Self::with_id(subscription_id, backend, device_id, subscribe_fn)
    }

    pub(super) fn with_id(
        subscription_id: u64,
        backend: Arc<dyn CameraBackend>,
        device_id: String,
        subscribe_fn: impl FnOnce(&Arc<dyn CameraBackend>, u64, String) -> BackendSubscription,
    ) -> Self {
        let subscription = subscribe_fn(&backend, subscription_id, device_id.clone());
        Self {
            subscription_id,
            device_id,
            backend,
            subscription: Some(subscription),
        }
    }

    pub(super) fn cancel(self) {
        drop(self);
    }

    fn matches(&self, subscription_id: u64, watched_id: &str) -> bool {
        self.subscription_id == subscription_id && self.device_id == watched_id
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        if let Some(subscription) = self.subscription.take() {
            subscription.cancel();
        }
    }
}

pub(super) struct CaptureAttempt {
    identity: CaptureIdentity,
    lease: Option<DeviceLease>,
    watch: Option<DeviceWatch>,
}

impl CaptureAttempt {
    pub(super) fn acquire(
        generation: u64,
        session_id: u64,
        backend: Arc<dyn CameraBackend>,
        device_id: String,
        subscribe_fn: impl FnOnce(&Arc<dyn CameraBackend>, u64, String) -> BackendSubscription,
    ) -> Result<Self, CameraError> {
        let lease = DeviceLease::acquire(backend.backend_id(), &device_id, session_id)?;
        let identity = CaptureIdentity::next(generation);
        let watch =
            DeviceWatch::with_id(identity.subscription_id, backend, device_id, subscribe_fn);
        Ok(Self {
            identity,
            lease: Some(lease),
            watch: Some(watch),
        })
    }

    pub(super) fn identity(&self) -> CaptureIdentity {
        self.identity
    }

    fn into_parts(mut self) -> (CaptureIdentity, DeviceLease, DeviceWatch) {
        let lease = self.lease.take().expect("capture attempt holds lease");
        let watch = self.watch.take().expect("capture attempt holds watch");
        (self.identity, lease, watch)
    }
}

impl Drop for CaptureAttempt {
    fn drop(&mut self) {
        if let Some(watch) = self.watch.take() {
            watch.cancel();
        }
        drop(self.lease.take());
    }
}

pub(super) struct StagedCapture {
    identity: CaptureIdentity,
    capture: Option<Arc<dyn CaptureHandle>>,
}

impl StagedCapture {
    pub(super) fn new(identity: CaptureIdentity, capture: Arc<dyn CaptureHandle>) -> Self {
        Self {
            identity,
            capture: Some(capture),
        }
    }

    pub(super) fn identity(&self) -> CaptureIdentity {
        self.identity
    }

    pub(super) fn handle(&self) -> &Arc<dyn CaptureHandle> {
        self.capture.as_ref().expect("staged capture still held")
    }

    fn take_handle(&mut self) -> Arc<dyn CaptureHandle> {
        self.capture.take().expect("staged capture still held")
    }

    pub(super) async fn release_async(mut self) {
        if let Some(capture) = self.capture.as_ref() {
            let _ = capture.stop().await;
        }
        self.capture = None;
    }
}

impl Drop for StagedCapture {
    fn drop(&mut self) {
        if let Some(capture) = self.capture.take() {
            capture.stop_sync();
        }
    }
}

#[derive(Default)]
pub(super) struct ReleasedCapture {
    capture: Option<Arc<dyn CaptureHandle>>,
    lease: Option<DeviceLease>,
    watch: Option<DeviceWatch>,
}

impl ReleasedCapture {
    pub(super) fn release_sync(self) {
        drop(self);
    }

    pub(super) async fn release_async(mut self) {
        if let Some(watch) = self.watch.take() {
            watch.cancel();
        }
        if let Some(capture) = self.capture.as_ref() {
            let _ = capture.stop().await;
        }
        self.capture = None;
        drop(self.lease.take());
    }
}

impl Drop for ReleasedCapture {
    fn drop(&mut self) {
        if let Some(watch) = self.watch.take() {
            watch.cancel();
        }
        if let Some(capture) = self.capture.take() {
            capture.stop_sync();
        }
        drop(self.lease.take());
    }
}

enum OwnedState {
    Empty,
    Watching {
        watch: DeviceWatch,
    },
    Staged {
        identity: CaptureIdentity,
        lease: DeviceLease,
        watch: DeviceWatch,
    },
    Active {
        identity: CaptureIdentity,
        capture: Arc<dyn CaptureHandle>,
        lease: DeviceLease,
        watch: DeviceWatch,
    },
}

impl OwnedState {
    fn into_released(self) -> ReleasedCapture {
        match self {
            Self::Empty => ReleasedCapture::default(),
            Self::Watching { watch } => ReleasedCapture {
                capture: None,
                lease: None,
                watch: Some(watch),
            },
            Self::Staged { lease, watch, .. } => ReleasedCapture {
                capture: None,
                lease: Some(lease),
                watch: Some(watch),
            },
            Self::Active {
                capture,
                lease,
                watch,
                ..
            } => ReleasedCapture {
                capture: Some(capture),
                lease: Some(lease),
                watch: Some(watch),
            },
        }
    }

    fn watch(&self) -> Option<&DeviceWatch> {
        match self {
            Self::Empty => None,
            Self::Watching { watch } | Self::Staged { watch, .. } | Self::Active { watch, .. } => {
                Some(watch)
            }
        }
    }
}

pub(super) struct CaptureOwnership {
    capture_epoch: u64,
    state: OwnedState,
}

impl CaptureOwnership {
    pub(super) fn new() -> Self {
        Self {
            capture_epoch: 0,
            state: OwnedState::Empty,
        }
    }

    fn bump_epoch(&mut self) {
        self.capture_epoch = self.capture_epoch.wrapping_add(1);
    }

    pub(super) fn capture_epoch(&self) -> u64 {
        self.capture_epoch
    }

    pub(super) fn active_capture(&self) -> Option<Arc<dyn CaptureHandle>> {
        match &self.state {
            OwnedState::Active { capture, .. } => Some(capture.clone()),
            _ => None,
        }
    }

    pub(super) fn has_active_capture(&self) -> bool {
        matches!(self.state, OwnedState::Active { .. })
    }

    pub(super) fn backend(&self) -> Option<Arc<dyn CameraBackend>> {
        self.state.watch().map(|watch| watch.backend.clone())
    }

    pub(super) fn is_active_capture(&self, capture_token: u64) -> bool {
        matches!(
            &self.state,
            OwnedState::Active { identity, .. } if identity.capture_token == capture_token
        )
    }

    pub(super) fn matches_backend_event(&self, capture_token: u64) -> bool {
        matches!(
            &self.state,
            OwnedState::Staged { identity, .. } | OwnedState::Active { identity, .. }
                if identity.capture_token == capture_token
        )
    }

    pub(super) fn matches_device_watch(&self, subscription_id: u64, watched_id: &str) -> bool {
        self.state
            .watch()
            .is_some_and(|watch| watch.matches(subscription_id, watched_id))
    }

    pub(super) fn stage_attempt(&mut self, attempt: CaptureAttempt) -> ReleasedCapture {
        let (identity, lease, watch) = attempt.into_parts();
        let previous = std::mem::replace(
            &mut self.state,
            OwnedState::Staged {
                identity,
                lease,
                watch,
            },
        );
        if matches!(previous, OwnedState::Active { .. }) {
            self.bump_epoch();
        }
        previous.into_released()
    }

    pub(super) fn watch_only(&mut self, watch: DeviceWatch) -> ReleasedCapture {
        let previous = std::mem::replace(&mut self.state, OwnedState::Watching { watch });
        if matches!(previous, OwnedState::Active { .. }) {
            self.bump_epoch();
        }
        previous.into_released()
    }

    pub(super) fn commit_capture(
        &mut self,
        mut staged: StagedCapture,
    ) -> Result<Arc<dyn CaptureHandle>, StagedCapture> {
        let matches_staged = matches!(
            &self.state,
            OwnedState::Staged { identity, .. } if *identity == staged.identity()
        );
        if !matches_staged {
            return Err(staged);
        }
        let capture = staged.take_handle();
        let installed = capture.clone();
        let previous = std::mem::replace(&mut self.state, OwnedState::Empty);
        if let OwnedState::Staged {
            identity,
            lease,
            watch,
        } = previous
        {
            self.state = OwnedState::Active {
                identity,
                capture,
                lease,
                watch,
            };
            self.bump_epoch();
            Ok(installed)
        } else {
            unreachable!()
        }
    }

    pub(super) fn release_hardware_keep_watch(&mut self) -> ReleasedCapture {
        let previous = std::mem::replace(&mut self.state, OwnedState::Empty);
        match previous {
            OwnedState::Empty => ReleasedCapture::default(),
            OwnedState::Watching { watch } => {
                self.state = OwnedState::Watching { watch };
                ReleasedCapture::default()
            }
            OwnedState::Staged { lease, watch, .. } => {
                self.state = OwnedState::Watching { watch };
                ReleasedCapture {
                    capture: None,
                    lease: Some(lease),
                    watch: None,
                }
            }
            OwnedState::Active {
                capture,
                lease,
                watch,
                ..
            } => {
                self.state = OwnedState::Watching { watch };
                self.bump_epoch();
                ReleasedCapture {
                    capture: Some(capture),
                    lease: Some(lease),
                    watch: None,
                }
            }
        }
    }

    pub(super) fn release_all(&mut self) -> ReleasedCapture {
        let previous = std::mem::replace(&mut self.state, OwnedState::Empty);
        if matches!(previous, OwnedState::Active { .. }) {
            self.bump_epoch();
        }
        previous.into_released()
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::backend::{
        BackendFuture, BackendId, CaptureStartRequest, DevicesObserver, FrameSink,
        SessionEventObserver,
    };
    use crate::error::CameraErrorKind;
    use crate::frame::Rotation;
    use crate::types::{
        Authorization, CameraDevice, CameraFormat, ExposureMode, FocusMode, NormalizedPoint,
        StabilizationMode, TorchMode,
    };

    struct TestBackend(BackendId);

    impl CameraBackend for TestBackend {
        fn backend_id(&self) -> BackendId {
            self.0
        }

        fn available(&self) -> BackendFuture<bool> {
            Box::pin(ready(true))
        }

        fn devices(&self) -> BackendFuture<Vec<CameraDevice>> {
            Box::pin(ready(Vec::new()))
        }

        fn subscribe_devices(&self, _observer: DevicesObserver) -> BackendSubscription {
            BackendSubscription::inert()
        }

        fn authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn request_authorization(&self) -> BackendFuture<Authorization> {
            Box::pin(ready(Authorization::Granted))
        }

        fn start_capture(
            &self,
            _request: CaptureStartRequest,
            _observer: SessionEventObserver,
            _frames: FrameSink,
        ) -> BackendFuture<Result<Arc<dyn CaptureHandle>, CameraError>> {
            Box::pin(ready(Err(CameraError::new(CameraErrorKind::Io, "unused"))))
        }
    }

    struct CountingCapture {
        stops: Arc<AtomicUsize>,
        pending_async_stop: bool,
    }

    impl CaptureHandle for CountingCapture {
        fn set_paused(&self, _paused: bool) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn reconfigure(
            &self,
            _format: CameraFormat,
            _fps: f64,
            stabilization: StabilizationMode,
        ) -> BackendFuture<Result<StabilizationMode, CameraError>> {
            Box::pin(ready(Ok(stabilization)))
        }

        fn effective_stabilization(&self) -> StabilizationMode {
            StabilizationMode::Off
        }

        fn preview_rotation(&self) -> Rotation {
            Rotation::Upright
        }

        fn on_previews_changed(&self) {}

        fn set_zoom(&self, zoom: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(zoom)))
        }

        fn set_torch(&self, _mode: TorchMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_torch_level(&self, level: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(level)))
        }

        fn set_focus_mode(&self, _mode: FocusMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_exposure_mode(&self, _mode: ExposureMode) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn focus_at(&self, _point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn expose_at(&self, _point: NormalizedPoint) -> BackendFuture<Result<(), CameraError>> {
            Box::pin(ready(Ok(())))
        }

        fn set_exposure_bias(&self, ev: f64) -> BackendFuture<Result<f64, CameraError>> {
            Box::pin(ready(Ok(ev)))
        }

        fn stop(&self) -> BackendFuture<Result<(), CameraError>> {
            if self.pending_async_stop {
                Box::pin(std::future::pending())
            } else {
                self.stops.fetch_add(1, Ordering::AcqRel);
                Box::pin(ready(Ok(())))
            }
        }

        fn stop_sync(&self) {
            self.stops.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn counting_sub(counter: &Arc<AtomicUsize>) -> BackendSubscription {
        let counter = counter.clone();
        BackendSubscription::new(move || {
            counter.fetch_add(1, Ordering::AcqRel);
        })
    }

    #[test]
    fn overlapping_same_session_leases_preserve_busy_until_last_owner_drops() {
        let backend_id = BackendId::new(7101);
        let first = DeviceLease::acquire(backend_id, "cam", 1).unwrap();
        let second = DeviceLease::acquire(backend_id, "cam", 1).unwrap();

        let err = DeviceLease::acquire(backend_id, "cam", 2)
            .err()
            .expect("competing session must fail with Busy");
        assert_eq!(err.kind(), CameraErrorKind::Busy);

        drop(first);
        let err = DeviceLease::acquire(backend_id, "cam", 2)
            .err()
            .expect("remaining owner must still hold lease");
        assert_eq!(err.kind(), CameraErrorKind::Busy);

        drop(second);
        let _reopened = DeviceLease::acquire(backend_id, "cam", 2).unwrap();
    }

    #[test]
    fn released_capture_releases_each_resource_once_for_sync_async_and_cancelled_async() {
        let backend: Arc<dyn CameraBackend> = Arc::new(TestBackend(BackendId::new(7102)));

        let sync_cancels = Arc::new(AtomicUsize::new(0));
        let sync_stops = Arc::new(AtomicUsize::new(0));
        let sync_released = ReleasedCapture {
            capture: Some(Arc::new(CountingCapture {
                stops: sync_stops.clone(),
                pending_async_stop: false,
            })),
            lease: Some(DeviceLease::acquire(backend.backend_id(), "sync-cam", 10).unwrap()),
            watch: Some(DeviceWatch::subscribe(
                backend.clone(),
                "sync-cam".to_owned(),
                |_, _, _| counting_sub(&sync_cancels),
            )),
        };
        sync_released.release_sync();
        assert_eq!(sync_cancels.load(Ordering::Acquire), 1);
        assert_eq!(sync_stops.load(Ordering::Acquire), 1);
        drop(DeviceLease::acquire(backend.backend_id(), "sync-cam", 11).unwrap());

        let async_cancels = Arc::new(AtomicUsize::new(0));
        let async_stops = Arc::new(AtomicUsize::new(0));
        let async_released = ReleasedCapture {
            capture: Some(Arc::new(CountingCapture {
                stops: async_stops.clone(),
                pending_async_stop: false,
            })),
            lease: Some(DeviceLease::acquire(backend.backend_id(), "async-cam", 10).unwrap()),
            watch: Some(DeviceWatch::subscribe(
                backend.clone(),
                "async-cam".to_owned(),
                |_, _, _| counting_sub(&async_cancels),
            )),
        };
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = Box::pin(async_released.release_async());
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(())));
        drop(fut);
        assert_eq!(async_cancels.load(Ordering::Acquire), 1);
        assert_eq!(async_stops.load(Ordering::Acquire), 1);
        drop(DeviceLease::acquire(backend.backend_id(), "async-cam", 11).unwrap());

        let cancel_cancels = Arc::new(AtomicUsize::new(0));
        let cancel_stops = Arc::new(AtomicUsize::new(0));
        let cancel_released = ReleasedCapture {
            capture: Some(Arc::new(CountingCapture {
                stops: cancel_stops.clone(),
                pending_async_stop: true,
            })),
            lease: Some(DeviceLease::acquire(backend.backend_id(), "cancel-cam", 10).unwrap()),
            watch: Some(DeviceWatch::subscribe(
                backend.clone(),
                "cancel-cam".to_owned(),
                |_, _, _| counting_sub(&cancel_cancels),
            )),
        };
        let mut pending_fut = Box::pin(cancel_released.release_async());
        assert!(matches!(pending_fut.as_mut().poll(&mut cx), Poll::Pending));
        drop(pending_fut);
        assert_eq!(cancel_cancels.load(Ordering::Acquire), 1);
        assert_eq!(cancel_stops.load(Ordering::Acquire), 1);
        drop(DeviceLease::acquire(backend.backend_id(), "cancel-cam", 11).unwrap());
    }

    #[test]
    fn ownership_preserves_watch_on_hardware_release_and_rejects_stale_commit() {
        let backend: Arc<dyn CameraBackend> = Arc::new(TestBackend(BackendId::new(7103)));
        let mut ownership = CaptureOwnership::new();

        let first_cancels = Arc::new(AtomicUsize::new(0));
        let first_stops = Arc::new(AtomicUsize::new(0));
        let first_attempt =
            CaptureAttempt::acquire(1, 20, backend.clone(), "cam".to_owned(), |_, _, _| {
                counting_sub(&first_cancels)
            })
            .unwrap();
        let first_identity = first_attempt.identity();
        assert!(ownership.stage_attempt(first_attempt).capture.is_none());
        assert!(ownership.matches_backend_event(first_identity.capture_token));
        assert!(ownership.matches_device_watch(first_identity.subscription_id, "cam"));

        let second_cancels = Arc::new(AtomicUsize::new(0));
        let second_stops = Arc::new(AtomicUsize::new(0));
        let second_attempt =
            CaptureAttempt::acquire(2, 20, backend.clone(), "cam".to_owned(), |_, _, _| {
                counting_sub(&second_cancels)
            })
            .unwrap();
        let second_identity = second_attempt.identity();
        let replaced = ownership.stage_attempt(second_attempt);
        replaced.release_sync();
        assert_eq!(first_cancels.load(Ordering::Acquire), 1);
        assert_eq!(second_cancels.load(Ordering::Acquire), 0);
        assert!(
            DeviceLease::acquire(backend.backend_id(), "cam", 21)
                .err()
                .is_some_and(|err| err.kind() == CameraErrorKind::Busy)
        );

        let stale_staged = StagedCapture::new(
            first_identity,
            Arc::new(CountingCapture {
                stops: first_stops.clone(),
                pending_async_stop: false,
            }),
        );
        let rejected = ownership
            .commit_capture(stale_staged)
            .err()
            .expect("stale attempt commit must be rejected");
        drop(rejected);
        assert_eq!(first_stops.load(Ordering::Acquire), 1);
        assert!(!ownership.has_active_capture());

        let valid_staged = StagedCapture::new(
            second_identity,
            Arc::new(CountingCapture {
                stops: second_stops.clone(),
                pending_async_stop: false,
            }),
        );
        assert!(ownership.commit_capture(valid_staged).is_ok());
        assert!(ownership.has_active_capture());
        assert!(ownership.is_active_capture(second_identity.capture_token));

        let released_hw = ownership.release_hardware_keep_watch();
        released_hw.release_sync();
        assert_eq!(second_stops.load(Ordering::Acquire), 1);
        assert_eq!(second_cancels.load(Ordering::Acquire), 0);
        assert!(!ownership.has_active_capture());
        assert!(!ownership.matches_backend_event(second_identity.capture_token));
        assert!(ownership.matches_device_watch(second_identity.subscription_id, "cam"));
        drop(DeviceLease::acquire(backend.backend_id(), "cam", 21).unwrap());

        let released_all = ownership.release_all();
        released_all.release_sync();
        assert_eq!(second_cancels.load(Ordering::Acquire), 1);
        assert!(!ownership.matches_device_watch(second_identity.subscription_id, "cam"));
    }
}
