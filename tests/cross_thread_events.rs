use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Barrier, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;

use nsh_camera_kit::{
    Authorization, Camera, CameraDevice, CameraError, CameraErrorKind, CameraFacing, CameraFormat,
    CameraInterruptedEvent, CameraSession, CameraSessionConfig, CameraSessionEvent,
    CameraSessionState, CameraStateEvent, EventSubscription, FakeCamera, InterruptionReason, Lens,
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
fn standalone_sync_subscriptions_deliver_cross_thread_device_and_session_events_in_order() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.install();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let device_snapshots = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let session_events = Arc::new(Mutex::new(Vec::<CameraSessionEvent>::new()));

    let device_sink = device_snapshots.clone();
    let device_sub: EventSubscription = Camera::on_devices_change_sync(move |devices| {
        let ids = devices.into_iter().map(|d| d.id).collect();
        device_sink.lock().unwrap().push(ids);
    });

    let event_sink = session_events.clone();
    let session_sub: EventSubscription = session.on_event_sync(move |event| {
        event_sink.lock().unwrap().push(event);
    });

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

    assert_eq!(
        *device_snapshots.lock().unwrap(),
        vec![
            vec!["fake-back".to_owned()],
            vec!["fake-back".to_owned(), "fake-external".to_owned()],
        ]
    );

    let events = session_events.lock().unwrap().clone();
    assert_eq!(events.len(), 8);
    assert_eq!(
        events[0],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Idle,
            CameraSessionState::Starting,
        ))
    );
    assert_eq!(
        events[1],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Starting,
            CameraSessionState::Running,
        ))
    );
    assert_eq!(
        events[2],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Interrupted,
        ))
    );
    assert_eq!(
        events[3],
        CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
            true,
            InterruptionReason::System,
        ))
    );
    assert_eq!(
        events[4],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Interrupted,
            CameraSessionState::Running,
        ))
    );
    assert_eq!(
        events[5],
        CameraSessionEvent::Interrupted(CameraInterruptedEvent::new(
            false,
            InterruptionReason::System,
        ))
    );
    assert_eq!(
        events[6],
        CameraSessionEvent::State(CameraStateEvent::new(
            CameraSessionState::Running,
            CameraSessionState::Idle,
        ))
    );
    match &events[7] {
        CameraSessionEvent::Error(err) => {
            assert_eq!(err.kind, CameraErrorKind::Io);
            assert_eq!(err.message, "backend stream lost");
        }
        other => panic!("expected backend error event, got {other:?}"),
    }

    let error_events = Arc::new(Mutex::new(Vec::<CameraErrorKind>::new()));
    let error_sink = error_events.clone();
    let error_sub = session.on_error_sync(move |ev| {
        error_sink.lock().unwrap().push(ev.kind);
    });

    block_on_ready(session.start()).unwrap();
    let err_fake = fake.clone();
    thread::spawn(move || {
        err_fake.inject_session_error(
            "fake-back",
            CameraError::new(CameraErrorKind::Io, "second backend error"),
        );
    })
    .join()
    .unwrap();
    assert_eq!(*error_events.lock().unwrap(), vec![CameraErrorKind::Io]);

    device_sub.unsubscribe();
    drop(session_sub);
    drop(error_sub);

    let post_fake = fake.clone();
    block_on_ready(session.start()).unwrap();
    thread::spawn(move || {
        post_fake.inject_interruption(InterruptionReason::System);
        assert!(post_fake.unplug_device("fake-external"));
        post_fake.inject_session_error(
            "fake-back",
            CameraError::new(CameraErrorKind::Io, "ignored after unsubscribe"),
        );
    })
    .join()
    .unwrap();

    assert_eq!(device_snapshots.lock().unwrap().len(), 2);
    assert_eq!(error_events.lock().unwrap().len(), 1);
    block_on_ready(session.close());
}

#[test]
fn standalone_local_subscriptions_buffer_cross_thread_events_for_drain_and_respect_unsubscribe() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.install();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let device_ids: Rc<RefCell<Vec<Vec<String>>>> = Rc::new(RefCell::new(Vec::new()));
    let interruptions: Rc<RefCell<Vec<CameraInterruptedEvent>>> = Rc::new(RefCell::new(Vec::new()));

    let device_sink = device_ids.clone();
    let device_sub = Camera::on_devices_change(move |devices| {
        device_sink
            .borrow_mut()
            .push(devices.into_iter().map(|d| d.id).collect());
    });

    let interrupt_sink = interruptions.clone();
    let interrupt_sub = session.on_interrupted(move |event| {
        interrupt_sink.borrow_mut().push(event);
    });

    block_on_ready(session.start()).unwrap();

    let worker_fake = fake.clone();
    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = barrier.clone();
    let handle = thread::spawn(move || {
        worker_fake.inject_interruption(InterruptionReason::System);
        assert!(worker_fake.unplug_device("fake-front"));
        worker_fake.end_interruption(InterruptionReason::System);
        worker_barrier.wait();
    });
    barrier.wait();
    handle.join().unwrap();

    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(device_sub.drain(), 1);
    assert_eq!(interrupt_sub.drain(), 2);
    assert_eq!(device_sub.drain(), 0);
    assert_eq!(interrupt_sub.drain(), 0);

    assert_eq!(*device_ids.borrow(), vec![vec!["fake-back".to_owned()]]);
    assert_eq!(
        *interruptions.borrow(),
        vec![
            CameraInterruptedEvent::new(true, InterruptionReason::System),
            CameraInterruptedEvent::new(false, InterruptionReason::System),
        ]
    );

    device_sub.unsubscribe();
    drop(interrupt_sub);

    let post_fake = fake.clone();
    thread::spawn(move || {
        post_fake.inject_interruption(InterruptionReason::System);
        post_fake.plug_device(
            CameraDevice::new(
                "after-unsub",
                "After Unsub",
                CameraFacing::External,
                Lens::External,
            )
            .with_formats(vec![CameraFormat::new(640, 480, 15.0, 30.0)]),
        );
    })
    .join()
    .unwrap();

    assert_eq!(device_ids.borrow().len(), 1);
    assert_eq!(interruptions.borrow().len(), 2);
    block_on_ready(session.close());
}

#[test]
fn event_subscription_is_send_and_sync_and_typed_sync_helpers_receive_cross_thread_events() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EventSubscription>();

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.install();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let states = Arc::new(Mutex::new(
        Vec::<(CameraSessionState, CameraSessionState)>::new(),
    ));
    let interrupts = Arc::new(Mutex::new(Vec::<CameraInterruptedEvent>::new()));

    let states_sink = states.clone();
    let state_sub = session.on_state_sync(move |ev| {
        states_sink.lock().unwrap().push((ev.previous, ev.state));
    });
    let interrupts_sink = interrupts.clone();
    let interrupt_sub = session.on_interrupted_sync(move |ev| {
        interrupts_sink.lock().unwrap().push(ev);
    });

    block_on_ready(session.start()).unwrap();
    let worker_fake = fake.clone();
    thread::spawn(move || {
        worker_fake.inject_interruption(InterruptionReason::System);
        worker_fake.end_interruption(InterruptionReason::System);
    })
    .join()
    .unwrap();

    assert_eq!(
        *states.lock().unwrap(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Interrupted),
            (CameraSessionState::Interrupted, CameraSessionState::Running),
        ]
    );
    assert_eq!(
        *interrupts.lock().unwrap(),
        vec![
            CameraInterruptedEvent::new(true, InterruptionReason::System),
            CameraInterruptedEvent::new(false, InterruptionReason::System),
        ]
    );

    thread::spawn(move || {
        state_sub.unsubscribe();
        drop(interrupt_sub);
    })
    .join()
    .unwrap();

    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(states.lock().unwrap().len(), 4);
    assert_eq!(interrupts.lock().unwrap().len(), 2);
    block_on_ready(session.close());
}

#[test]
fn sync_callback_reentrant_event_does_not_deadlock_and_preserves_order() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.install();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let seen = Arc::new(Mutex::new(Vec::<CameraSessionState>::new()));
    let seen_cb = seen.clone();
    let reentrant_fake = fake.clone();
    let triggered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let triggered_cb = triggered.clone();

    let _sub = session.on_state_sync(move |ev| {
        seen_cb.lock().unwrap().push(ev.state);
        if ev.state == CameraSessionState::Interrupted
            && !triggered_cb.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            reentrant_fake.end_interruption(InterruptionReason::System);
        }
    });

    block_on_ready(session.start()).unwrap();
    fake.inject_interruption(InterruptionReason::System);

    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            CameraSessionState::Starting,
            CameraSessionState::Running,
            CameraSessionState::Interrupted,
            CameraSessionState::Running,
        ]
    );
    block_on_ready(session.close());
}
