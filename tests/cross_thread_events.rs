use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Barrier};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use nsh_camera_kit::{
    Authorization, Camera, CameraDevice, CameraError, CameraErrorKind, CameraFacing, CameraFormat,
    CameraInterruptedEvent, CameraSession, CameraSessionConfig, CameraSessionEvent,
    CameraSessionState, CameraStateEvent, EventReceiver, FakeCamera, InterruptionReason, Lens,
};

fn block_on_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match pin!(future).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected future to resolve immediately"),
    }
}

#[test]
fn event_receiver_is_send_and_sync_and_delivers_cross_thread_events_in_order() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EventReceiver<Vec<CameraDevice>>>();
    assert_send_sync::<EventReceiver<CameraSessionEvent>>();

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.install();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let device_events = Camera::device_events();
    let session_events = session.events();

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);

    let worker_fake = fake.clone();
    let extra_device = CameraDevice::new(
        "fake-external",
        "External Camera",
        CameraFacing::External,
        Lens::External,
    )
    .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
    let handle = thread::spawn(move || {
        worker_fake.inject_interruption(InterruptionReason::System);
        assert!(worker_fake.unplug_device("fake-front"));
        worker_fake.end_interruption(InterruptionReason::System);
        worker_fake.plug_device(extra_device);
        worker_fake.inject_session_error(
            "fake-back",
            CameraError::new(CameraErrorKind::Io, "backend stream lost"),
        );
    });
    handle.join().unwrap();

    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(
        fake.devices().into_iter().map(|d| d.id).collect::<Vec<_>>(),
        vec!["fake-back".to_owned(), "fake-external".to_owned()]
    );

    let mut received_devices = Vec::new();
    while let Some(devices) = device_events.try_recv() {
        received_devices.push(devices.into_iter().map(|d| d.id).collect::<Vec<_>>());
    }
    assert_eq!(
        received_devices,
        vec![
            vec!["fake-back".to_owned()],
            vec!["fake-back".to_owned(), "fake-external".to_owned()],
        ]
    );

    let mut received_session = Vec::new();
    while let Some(event) = session_events.try_recv() {
        received_session.push(event);
    }
    assert_eq!(received_session.len(), 8);
    assert_eq!(
        received_session[0],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        ))
    );
    assert_eq!(
        received_session[1],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Starting,
            CameraSessionState::Running,
        ))
    );
    assert_eq!(
        received_session[2],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Interrupted,
        ))
    );
    assert_eq!(
        received_session[3],
        CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
            true,
            InterruptionReason::System,
        ))
    );
    assert_eq!(
        received_session[4],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Interrupted,
            CameraSessionState::Running,
        ))
    );
    assert_eq!(
        received_session[5],
        CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
            false,
            InterruptionReason::System,
        ))
    );
    assert_eq!(
        received_session[6],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Idle,
        ))
    );
    match &received_session[7] {
        CameraSessionEvent::Error(err) => {
            assert_eq!(err.kind, CameraErrorKind::Io);
            assert_eq!(err.message, "backend stream lost");
        }
        other => panic!("expected backend error event, got {other:?}"),
    }

    device_events.unsubscribe();
    session_events.close();
    assert!(session_events.try_recv().is_none());
    assert!(block_on_ready(session_events.next()).is_none());

    let post_fake = fake.clone();
    block_on_ready(session.start()).unwrap();
    thread::spawn(move || {
        post_fake.inject_interruption(InterruptionReason::System);
        assert!(post_fake.unplug_device("fake-external"));
        post_fake.inject_session_error(
            "fake-back",
            CameraError::new(CameraErrorKind::Io, "ignored after close"),
        );
    })
    .join()
    .unwrap();
    assert!(session_events.try_recv().is_none());

    block_on_ready(session.close());
}

#[test]
fn event_receiver_supports_blocking_recv_async_next_and_cross_thread_close() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.install();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(session.start()).unwrap();

    let session_events = Arc::new(session.events());
    let device_events = Camera::device_events();
    let barrier = Arc::new(Barrier::new(2));

    let worker_fake = fake.clone();
    let worker_barrier = barrier.clone();
    let emitter = thread::spawn(move || {
        worker_barrier.wait();
        worker_fake.inject_interruption(InterruptionReason::System);
        assert!(worker_fake.unplug_device("fake-front"));
        worker_fake.end_interruption(InterruptionReason::System);
    });

    barrier.wait();
    assert_eq!(
        session_events.recv(),
        Some(CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Interrupted,
        )))
    );
    assert_eq!(
        session_events.recv_timeout(Duration::from_secs(1)),
        Some(CameraSessionEvent::Interrupted(
            CameraInterruptedEvent::new(true, InterruptionReason::System)
        ))
    );
    assert_eq!(
        session_events.recv(),
        Some(CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Interrupted,
            CameraSessionState::Running,
        )))
    );
    assert_eq!(
        session_events.recv(),
        Some(CameraSessionEvent::Interrupted(
            CameraInterruptedEvent::new(false, InterruptionReason::System)
        ))
    );
    let next_devices = block_on_ready(device_events.next()).expect("device snapshot delivered");
    assert_eq!(
        next_devices.into_iter().map(|d| d.id).collect::<Vec<_>>(),
        vec!["fake-back".to_owned()]
    );
    emitter.join().unwrap();

    let closer_events = session_events.clone();
    let closer_barrier = Arc::new(Barrier::new(2));
    let worker_closer_barrier = closer_barrier.clone();
    let closer = thread::spawn(move || {
        worker_closer_barrier.wait();
        closer_events.close();
    });
    closer_barrier.wait();
    assert!(session_events.recv().is_none());
    closer.join().unwrap();

    drop(device_events);
    block_on_ready(session.close());
}

#[test]
fn closing_event_receiver_wakes_multiple_waiters_and_keeps_peer_receiving_fifo() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Wake;

    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.install();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let target = Arc::new(session.events());
    let peer = session.events();

    block_on_ready(session.start()).unwrap();
    assert_eq!(
        peer.try_recv(),
        Some(CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        )))
    );
    assert_eq!(
        peer.try_recv(),
        Some(CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Starting,
            CameraSessionState::Running,
        )))
    );
    assert!(target.try_recv().is_some());
    assert!(target.try_recv().is_some());

    let buffered = session.events();
    assert_eq!(block_on_ready(session.set_zoom(2.0)).unwrap(), 2.0);
    assert!(matches!(
        peer.try_recv(),
        Some(CameraSessionEvent::Controls(_))
    ));
    assert!(matches!(
        target.try_recv(),
        Some(CameraSessionEvent::Controls(_))
    ));
    buffered.close();
    assert!(buffered.try_recv().is_none());

    let waker_a = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker_b = Arc::new(FlagWaker(AtomicBool::new(false)));
    let async_waker_a = Waker::from(waker_a.clone());
    let async_waker_b = Waker::from(waker_b.clone());
    let mut next_a = std::pin::pin!(target.next());
    let mut next_b = std::pin::pin!(target.next());
    assert!(matches!(
        next_a
            .as_mut()
            .poll(&mut Context::from_waker(&async_waker_a)),
        Poll::Pending
    ));
    assert!(matches!(
        next_b
            .as_mut()
            .poll(&mut Context::from_waker(&async_waker_b)),
        Poll::Pending
    ));

    let barrier = Arc::new(Barrier::new(3));
    let blocking_a = {
        let rx = target.clone();
        let barrier = barrier.clone();
        thread::spawn(move || {
            barrier.wait();
            rx.recv()
        })
    };
    let blocking_b = {
        let rx = target.clone();
        let barrier = barrier.clone();
        thread::spawn(move || {
            barrier.wait();
            rx.recv_timeout(Duration::from_secs(5))
        })
    };

    barrier.wait();
    thread::sleep(Duration::from_millis(20));
    target.close();

    assert!(blocking_a.join().unwrap().is_none());
    assert!(blocking_b.join().unwrap().is_none());
    assert!(waker_a.0.load(Ordering::Acquire));
    assert!(waker_b.0.load(Ordering::Acquire));
    assert!(matches!(
        next_a
            .as_mut()
            .poll(&mut Context::from_waker(&async_waker_a)),
        Poll::Ready(None)
    ));
    assert!(matches!(
        next_b
            .as_mut()
            .poll(&mut Context::from_waker(&async_waker_b)),
        Poll::Ready(None)
    ));

    let worker_fake = fake.clone();
    thread::spawn(move || {
        worker_fake.inject_interruption(InterruptionReason::System);
        worker_fake.end_interruption(InterruptionReason::System);
        worker_fake.inject_session_error(
            "fake-back",
            CameraError::new(CameraErrorKind::Io, "post-close peer delivery"),
        );
    })
    .join()
    .unwrap();

    assert!(target.try_recv().is_none());
    assert!(buffered.try_recv().is_none());
    assert_eq!(
        peer.try_recv(),
        Some(CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Interrupted,
        )))
    );
    assert_eq!(
        peer.try_recv(),
        Some(CameraSessionEvent::Interrupted(
            CameraInterruptedEvent::new(true, InterruptionReason::System)
        ))
    );
    assert_eq!(
        peer.try_recv(),
        Some(CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Interrupted,
            CameraSessionState::Running,
        )))
    );
    assert_eq!(
        peer.try_recv(),
        Some(CameraSessionEvent::Interrupted(
            CameraInterruptedEvent::new(false, InterruptionReason::System)
        ))
    );
    assert_eq!(
        peer.try_recv(),
        Some(CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Idle,
        )))
    );
    assert!(matches!(
        peer.try_recv(),
        Some(CameraSessionEvent::Controls(_))
    ));
    match peer.try_recv() {
        Some(CameraSessionEvent::Error(err)) => {
            assert_eq!(err.kind, CameraErrorKind::Io);
            assert_eq!(err.message, "post-close peer delivery");
        }
        other => panic!("expected post-close error on peer, got {other:?}"),
    }

    drop(peer);
    block_on_ready(session.close());
}
