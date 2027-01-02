use std::future::Future;
use std::num::NonZeroU32;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread::{self, ThreadId};
use std::time::Duration;

use nsh_camera_kit::{
    Authorization, CameraError, CameraErrorKind, CameraSession, CameraSessionConfig,
    CameraSessionState, FakeCamera, Frame, FrameConsumerOptions, FrameSubscription,
    InterruptionReason, PixelFormat, PixelFormatKind, Plane,
};
use nsh_core::platform::Lifecycle;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;

fn block_on_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match pin!(future).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected future to resolve immediately"),
    }
}

struct Nv12Buffers {
    y: Vec<u8>,
    uv: Vec<u8>,
}

impl Nv12Buffers {
    fn new(luma: u8) -> Self {
        Self {
            y: vec![luma; 4 * 2],
            uv: vec![128; 4],
        }
    }

    fn frame(&self, timestamp_ms: u64) -> Frame<'_> {
        Frame::new(
            4,
            2,
            PixelFormat::Nv12 {
                y: Plane::new(&self.y, 4, 1),
                uv: Plane::new(&self.uv, 4, 2),
            },
        )
        .unwrap()
        .with_timestamp(Duration::from_millis(timestamp_ms))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Received {
    thread: ThreadId,
    luma_address: usize,
    timestamp: Duration,
}

type Inbox = Arc<Mutex<Vec<Received>>>;

fn recording_consumer(inbox: &Inbox) -> impl Fn(&Frame<'_>) + Send + Sync + 'static {
    let inbox = inbox.clone();
    move |frame| {
        inbox.lock().unwrap().push(Received {
            thread: thread::current().id(),
            luma_address: frame.luma_plane().unwrap().data().as_ptr() as usize,
            timestamp: frame.timestamp(),
        });
    }
}

fn granted_fake() -> FakeCamera {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake
}

#[test]
fn frame_consumer_borrows_each_pushed_frame_synchronously_on_the_capture_thread() {
    let fake = granted_fake();
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let inbox = Inbox::default();
    let _subscription = session.on_frame(recording_consumer(&inbox));
    let buffers = Arc::new(Nv12Buffers::new(40));

    assert_eq!(fake.push_frame("fake-back", &buffers.frame(1)), 0);
    assert!(inbox.lock().unwrap().is_empty());

    block_on_ready(session.start()).unwrap();
    let capture_thread = thread::spawn({
        let fake = fake.clone();
        let buffers = buffers.clone();
        let inbox = inbox.clone();
        move || {
            let lent = fake.push_frame("fake-back", &buffers.frame(2));
            (thread::current().id(), lent, inbox.lock().unwrap().len())
        }
    });
    let (capture_thread_id, lent, received_before_return) = capture_thread.join().unwrap();

    assert_eq!(lent, 1);
    assert_eq!(received_before_return, 1);
    assert_eq!(
        *inbox.lock().unwrap(),
        vec![Received {
            thread: capture_thread_id,
            luma_address: buffers.y.as_ptr() as usize,
            timestamp: Duration::from_millis(2),
        }]
    );

    assert_eq!(fake.push_frame("fake-front", &buffers.frame(3)), 0);
    assert_eq!(inbox.lock().unwrap().len(), 1);
}

fn timestamps(inbox: &Inbox) -> Vec<u64> {
    inbox
        .lock()
        .unwrap()
        .iter()
        .map(|received| received.timestamp.as_millis() as u64)
        .collect()
}

#[test]
fn paused_and_interrupted_sessions_stop_lending_until_capture_resumes() {
    let fake = granted_fake();
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let inbox = Inbox::default();
    let _subscription = session.on_frame(recording_consumer(&inbox));
    let buffers = Nv12Buffers::new(90);
    let push = |timestamp_ms| fake.push_frame("fake-back", &buffers.frame(timestamp_ms));

    block_on_ready(session.start()).unwrap();
    assert_eq!(push(1), 1);

    block_on_ready(session.pause()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(push(2), 0);

    block_on_ready(session.resume()).unwrap();
    assert_eq!(push(3), 1);

    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(push(4), 0);

    fake.end_interruption(InterruptionReason::System);
    assert_eq!(push(5), 1);

    block_on_ready(session.stop()).unwrap();
    assert_eq!(push(6), 0);

    block_on_ready(session.start()).unwrap();
    assert_eq!(push(7), 1);

    block_on_ready(session.close());
    assert_eq!(push(8), 0);

    assert_eq!(timestamps(&inbox), vec![1, 3, 5, 7]);
}

#[test]
fn unsubscribing_or_dropping_a_frame_subscription_stops_only_that_consumer() {
    let fake = granted_fake();
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let first = Inbox::default();
    let second = Inbox::default();
    let first_subscription = session.on_frame(recording_consumer(&first));
    let second_subscription = session.on_frame(recording_consumer(&second));

    let one_shot_calls = Arc::new(AtomicUsize::new(0));
    let one_shot_slot: Arc<Mutex<Option<FrameSubscription>>> = Arc::default();
    let one_shot = session.on_frame({
        let calls = one_shot_calls.clone();
        let slot = one_shot_slot.clone();
        move |_frame| {
            calls.fetch_add(1, Ordering::SeqCst);
            let own_subscription = slot.lock().unwrap().take();
            drop(own_subscription);
        }
    });
    *one_shot_slot.lock().unwrap() = Some(one_shot);

    let buffers = Nv12Buffers::new(200);
    let push = |timestamp_ms| fake.push_frame("fake-back", &buffers.frame(timestamp_ms));
    block_on_ready(session.start()).unwrap();

    assert_eq!(push(1), 1);
    assert_eq!(push(2), 1);
    first_subscription.unsubscribe();
    assert_eq!(push(3), 1);
    drop(second_subscription);
    assert_eq!(push(4), 1);

    assert_eq!(timestamps(&first), vec![1, 2]);
    assert_eq!(timestamps(&second), vec![1, 2, 3]);
    assert_eq!(one_shot_calls.load(Ordering::SeqCst), 1);
    assert!(one_shot_slot.lock().unwrap().is_none());
}

#[test]
fn frames_are_lent_only_from_the_active_device_across_switches_and_restarts() {
    let fake = granted_fake();
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let inbox = Inbox::default();
    let _subscription = session.on_frame(recording_consumer(&inbox));
    let buffers = Nv12Buffers::new(1);

    block_on_ready(session.start()).unwrap();
    assert_eq!(fake.push_frame("fake-back", &buffers.frame(1)), 1);

    block_on_ready(session.switch_device("fake-front")).unwrap();
    assert_eq!(fake.push_frame("fake-back", &buffers.frame(2)), 0);
    assert_eq!(fake.push_frame("fake-front", &buffers.frame(3)), 1);

    let other = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(other.start()).unwrap();
    assert_eq!(fake.push_frame("fake-back", &buffers.frame(4)), 1);

    drop(session);
    assert_eq!(fake.push_frame("fake-front", &buffers.frame(5)), 0);

    assert_eq!(timestamps(&inbox), vec![1, 3]);
}

#[test]
fn decimated_consumers_receive_every_nth_lent_frame() {
    let fake = granted_fake();
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let every_frame = Inbox::default();
    let every_third = Inbox::default();
    let _every = session.on_frame(recording_consumer(&every_frame));
    let _third = session.on_frame_with(
        FrameConsumerOptions::new().with_decimation(NonZeroU32::new(3).unwrap()),
        recording_consumer(&every_third),
    );
    let buffers = Nv12Buffers::new(3);
    let push = |timestamp_ms| fake.push_frame("fake-back", &buffers.frame(timestamp_ms));

    block_on_ready(session.start()).unwrap();
    for timestamp_ms in 1..=4 {
        push(timestamp_ms);
    }
    block_on_ready(session.pause()).unwrap();
    push(5);
    push(6);
    block_on_ready(session.resume()).unwrap();
    for timestamp_ms in 7..=9 {
        push(timestamp_ms);
    }

    assert_eq!(timestamps(&every_frame), vec![1, 2, 3, 4, 7, 8, 9]);
    assert_eq!(timestamps(&every_third), vec![1, 4, 9]);
}

fn requested_pixel_format(fake: &FakeCamera) -> Option<PixelFormatKind> {
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    captures[0].pixel_format
}

fn preferring(format: PixelFormatKind) -> FrameConsumerOptions {
    FrameConsumerOptions::new().with_pixel_format(format)
}

#[test]
fn the_earliest_frame_consumer_pixel_format_preference_reaches_the_capture_hardware() {
    let fake = granted_fake();
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));

    let bgra = session.on_frame_with(preferring(PixelFormatKind::Bgra), |_frame| {});
    block_on_ready(session.start()).unwrap();
    assert_eq!(requested_pixel_format(&fake), Some(PixelFormatKind::Bgra));

    let nv12 = session.on_frame_with(preferring(PixelFormatKind::Nv12), |_frame| {});
    let _indifferent = session.on_frame(|_frame| {});
    assert_eq!(requested_pixel_format(&fake), Some(PixelFormatKind::Bgra));

    drop(bgra);
    assert_eq!(requested_pixel_format(&fake), Some(PixelFormatKind::Nv12));

    nv12.unsubscribe();
    assert_eq!(requested_pixel_format(&fake), None);

    let yuy2 = session.on_frame_with(preferring(PixelFormatKind::Yuy2), |_frame| {});
    assert_eq!(requested_pixel_format(&fake), Some(PixelFormatKind::Yuy2));

    block_on_ready(session.switch_device("fake-front")).unwrap();
    assert_eq!(requested_pixel_format(&fake), Some(PixelFormatKind::Yuy2));

    block_on_ready(session.stop()).unwrap();
    drop(yuy2);
    block_on_ready(session.start()).unwrap();
    assert_eq!(requested_pixel_format(&fake), None);
}

#[test]
fn a_preference_registered_while_capture_is_opening_reaches_the_new_capture() {
    let fake = granted_fake();
    fake.set_defer_starts(true);
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let mut start = std::pin::pin!(session.start());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(start.as_mut().poll(&mut cx).is_pending());

    let _bgra = session.on_frame_with(preferring(PixelFormatKind::Bgra), |_frame| {});
    assert!(fake.complete_next_start());
    assert!(matches!(start.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(requested_pixel_format(&fake), Some(PixelFormatKind::Bgra));
}

static BACKGROUND_LENT: Mutex<Vec<u64>> = Mutex::new(Vec::new());

#[test]
fn pausing_stops_lending_before_the_backend_confirms_and_a_failed_pause_lends_again() {
    let fake = granted_fake();
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let inbox = Inbox::default();
    let _subscription = session.on_frame(recording_consumer(&inbox));
    let buffers = Nv12Buffers::new(60);
    let push = |timestamp_ms| fake.push_frame("fake-back", &buffers.frame(timestamp_ms));
    let mut cx = Context::from_waker(Waker::noop());
    block_on_ready(session.start()).unwrap();
    fake.set_defer_pause_changes(true);

    let mut failing_pause = std::pin::pin!(session.pause());
    assert!(failing_pause.as_mut().poll(&mut cx).is_pending());
    assert_eq!(fake.pending_pause_change_count(), 1);
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(push(1), 0);
    assert!(
        fake.complete_next_pause_change(Err(CameraError::new(CameraErrorKind::Io, "pause failed")))
    );
    assert!(matches!(
        failing_pause.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(push(2), 1);

    let mut pause = std::pin::pin!(session.pause());
    assert!(pause.as_mut().poll(&mut cx).is_pending());
    assert_eq!(push(3), 0);
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(pause.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(push(4), 0);

    let mut resume = std::pin::pin!(session.resume());
    assert!(resume.as_mut().poll(&mut cx).is_pending());
    assert_eq!(push(5), 0);
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(resume.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(push(6), 1);

    let mut superseded_pause = std::pin::pin!(session.pause());
    assert!(superseded_pause.as_mut().poll(&mut cx).is_pending());
    assert_eq!(push(7), 0);
    fake.set_defer_pause_changes(false);
    block_on_ready(session.stop()).unwrap();
    block_on_ready(session.start()).unwrap();
    assert_eq!(push(8), 1);
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        superseded_pause.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(push(9), 1);

    assert_eq!(timestamps(&inbox), vec![2, 6, 8, 9]);
}

#[component]
fn BackgroundLendingProbe() -> impl IntoElement {
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let _frames = stored(Some(session.on_frame(|frame| {
        BACKGROUND_LENT
            .lock()
            .unwrap()
            .push(frame.timestamp().as_millis() as u64);
    })));
    let state = signal(SharedString::from("Idle"));
    let _state_sub = stored(Some(session.on_state(move |event| {
        state.set(SharedString::from(format!("{:?}", event.state)));
    })));
    let start_session = session.clone();
    let _keep = stored(session);
    spawn(async move {
        let _ = start_session.start().await;
    });
    nsh_core::element::desktop::window()
        .id("main")
        .content(move || view().child(text(move || format!("state:{}", state.get()))))
}

#[test]
fn backgrounded_sessions_stop_lending_and_resume_lending_in_the_foreground() -> Result<(), String> {
    let fake = granted_fake();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<BackgroundLendingProbe>())
    })
    .map_err(|error| error.to_string())?;
    app.wait_for("text:state:Running")?;

    let buffers = Nv12Buffers::new(10);
    assert_eq!(fake.push_frame("fake-back", &buffers.frame(1)), 1);

    app.set_environment("background", |env| env.lifecycle = Lifecycle::Background)?;
    app.wait_for("text:state:Interrupted")?;
    assert_eq!(fake.push_frame("fake-back", &buffers.frame(2)), 0);

    app.set_environment("active", |env| env.lifecycle = Lifecycle::Active)?;
    app.wait_for("text:state:Running")?;
    assert_eq!(fake.push_frame("fake-back", &buffers.frame(3)), 1);

    assert_eq!(*BACKGROUND_LENT.lock().unwrap(), vec![1, 3]);
    Ok(())
}
