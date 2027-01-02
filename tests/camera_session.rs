use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use nsh_camera_kit::{
    Authorization, CameraControlsEvent, CameraDevice, CameraError, CameraErrorEvent,
    CameraErrorKind, CameraFacing, CameraFormat, CameraInterruptedEvent, CameraSession,
    CameraSessionConfig, CameraSessionState, CameraStateEvent, EACCES, EBUSY, EINVAL, EIO, ENOENT,
    ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_PERMISSION_UNDECLARED, ERR_UNSUPPORTED,
    ExposureBiasRange, ExposureMode, FakeCamera, FocusMode, Frame, InterruptionReason, Lens,
    NormalizedPoint, PixelFormat, Plane, Resolution, StabilizationMode, TorchMode,
};
use nsh_camera_kit::{CameraSessionEvent, CameraSubscription};
use nsh_core::platform::{Idiom, Lifecycle, Os};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Environment, Points, Root, Size};
use nsh_testing::Headless;

fn block_on_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match pin!(future).poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected future to resolve immediately"),
    }
}

#[test]
fn start_enforces_explicit_authorization_and_never_prompts() {
    let fake = FakeCamera::new();
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new());
    let errors: Rc<RefCell<Vec<CameraErrorEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let error_sink = errors.clone();
    let _sub = session.on_error(move |event| error_sink.borrow_mut().push(event));

    let err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::NotDetermined);
    assert_eq!(err.code(), EACCES);
    assert_eq!(fake.authorization_request_count(), 0);
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    fake.set_authorization(Authorization::Denied);
    let err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::Denied);
    assert_eq!(err.code(), EACCES);
    assert_eq!(fake.authorization_request_count(), 0);

    fake.set_authorization(Authorization::Restricted);
    let err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::Denied);
    assert_eq!(err.code(), EACCES);
    assert_eq!(fake.authorization_request_count(), 0);

    fake.set_authorization(Authorization::Undeclared);
    let err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::Undeclared);
    assert_eq!(err.code(), ERR_PERMISSION_UNDECLARED);
    assert_eq!(fake.authorization_request_count(), 0);

    fake.set_authorization(Authorization::Unavailable);
    let err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::Unavailable);
    assert_eq!(err.code(), ERR_FEATURE_UNAVAILABLE_ON_PLATFORM);

    fake.set_authorization(Authorization::Granted);
    fake.set_available(false);
    let err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::Unavailable);
    assert_eq!(err.code(), ERR_FEATURE_UNAVAILABLE_ON_PLATFORM);

    fake.set_available(true);
    let missing_session =
        CameraSession::new(CameraSessionConfig::new().with_device_id("missing-cam"));
    let err = block_on_ready(missing_session.start()).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::DeviceNotFound);
    assert_eq!(err.code(), ENOENT);
    assert_eq!(fake.authorization_request_count(), 0);

    assert_eq!(errors.borrow().len(), 6);
    assert_eq!(errors.borrow()[0].kind, CameraErrorKind::NotDetermined);
    assert_eq!(errors.borrow()[1].kind, CameraErrorKind::Denied);
    assert_eq!(errors.borrow()[3].kind, CameraErrorKind::Undeclared);
}

#[test]
fn lifecycle_transitions_snapshots_configure_switch_and_idempotent_close() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_facing(CameraFacing::Back)
            .with_target_resolution(Resolution::new(1280, 720))
            .with_target_fps(60.0),
    );
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(session.device(), None);
    assert_eq!(session.format(), None);
    assert_eq!(session.zoom(), 1.0);
    assert_eq!(session.torch(), TorchMode::Off);
    assert_eq!(session.exposure_bias(), 0.0);
    assert_eq!(session.focus_mode(), FocusMode::ContinuousAuto);
    assert_eq!(session.exposure_mode(), ExposureMode::ContinuousAuto);

    let states: Rc<RefCell<Vec<CameraStateEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let state_sink = states.clone();
    let sub = session.on_state(move |event| state_sink.borrow_mut().push(event));

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-back")
    );
    assert_eq!(
        session.format(),
        Some(CameraFormat::new(1280, 720, 15.0, 60.0))
    );
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].fps, 60.0);
    assert!(!fake.active_captures()[0].paused);

    block_on_ready(session.pause()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(fake.active_captures().len(), 1);
    assert!(fake.active_captures()[0].paused);

    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);

    let full_hd = CameraFormat::new(1920, 1080, 15.0, 30.0);
    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("fake-back")
                .with_format(full_hd)
                .with_fps(24.0),
        ),
    )
    .unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(session.format(), Some(full_hd));
    assert_eq!(fake.active_captures()[0].format, full_hd);
    assert_eq!(fake.active_captures()[0].fps, 24.0);

    block_on_ready(session.switch_device("fake-front")).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert_eq!(
        session.format(),
        Some(CameraFormat::new(1280, 720, 15.0, 30.0))
    );
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-front");

    let missing_switch = block_on_ready(session.switch_device("nope")).unwrap_err();
    assert_eq!(missing_switch.kind(), CameraErrorKind::DeviceNotFound);
    assert_eq!(missing_switch.code(), ENOENT);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );

    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(session.device(), None);
    assert_eq!(session.format(), None);
    assert!(fake.active_captures().is_empty());

    block_on_ready(session.close());
    block_on_ready(session.close());
    assert_eq!(session.state(), CameraSessionState::Closed);
    assert!(block_on_ready(session.start()).is_err());

    let observed_states: Vec<(CameraSessionState, CameraSessionState)> = states
        .borrow()
        .iter()
        .map(|ev| (ev.previous, ev.state))
        .collect();
    assert_eq!(
        observed_states,
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Paused),
            (CameraSessionState::Paused, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Idle),
            (CameraSessionState::Idle, CameraSessionState::Closed),
        ]
    );

    sub.unsubscribe();
}

#[test]
fn competing_sessions_fail_with_ebusy_and_drop_releases_hardware() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let first = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let second = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let third = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));

    block_on_ready(first.start()).unwrap();
    let busy = block_on_ready(second.start()).unwrap_err();
    assert_eq!(busy.kind(), CameraErrorKind::Busy);
    assert_eq!(busy.code(), EBUSY);
    assert_eq!(second.state(), CameraSessionState::Idle);
    assert_eq!(first.state(), CameraSessionState::Running);

    block_on_ready(third.start()).unwrap();
    assert_eq!(third.state(), CameraSessionState::Running);

    let busy_switch = block_on_ready(third.switch_device("fake-back")).unwrap_err();
    assert_eq!(busy_switch.kind(), CameraErrorKind::Busy);
    assert_eq!(busy_switch.code(), EBUSY);
    assert_eq!(
        third.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );

    block_on_ready(first.pause()).unwrap();
    let still_busy = block_on_ready(second.start()).unwrap_err();
    assert_eq!(still_busy.kind(), CameraErrorKind::Busy);
    assert_eq!(still_busy.code(), EBUSY);

    drop(first);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-front");

    block_on_ready(second.start()).unwrap();
    assert_eq!(second.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 2);

    drop(second);
    drop(third);
    assert!(fake.active_captures().is_empty());
}

#[test]
fn unplugging_active_device_mid_session_surfaces_enoent_and_releases_capture() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    fake.plug_device(
        CameraDevice::new("usb-cam", "USB Cam", CameraFacing::External, Lens::External)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
    );

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("usb-cam"));
    let errors: Rc<RefCell<Vec<CameraErrorEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let error_sink = errors.clone();
    let _sub = session.on_error(move |event| error_sink.borrow_mut().push(event));

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);

    assert!(fake.unplug_device("usb-cam"));
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(session.device(), None);
    assert_eq!(session.format(), None);
    assert!(fake.active_captures().is_empty());

    let seen = errors.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].kind, CameraErrorKind::DeviceNotFound);
    assert_eq!(seen[0].code, ENOENT);
}

#[test]
fn monotonic_generation_counters_discard_stale_start_after_stop_and_switch() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_defer_starts(true);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let mut start_fut = std::pin::pin!(session.start());
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    assert!(matches!(start_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(session.state(), CameraSessionState::Starting);
    assert_eq!(fake.pending_start_count(), 1);

    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Idle);

    assert!(fake.complete_next_start());
    let stale_result = match start_fut.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("stale start should settle after completion"),
    };
    assert!(stale_result.is_err());
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    let mut second_start = std::pin::pin!(session.start());
    assert!(matches!(second_start.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(session.state(), CameraSessionState::Starting);

    fake.set_defer_starts(false);
    block_on_ready(session.switch_device("fake-front")).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );

    assert!(fake.complete_next_start());
    let stale_second = match second_start.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("stale start should settle after switch"),
    };
    assert!(stale_second.is_err());
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-front");
}

#[component]
fn UnsupportedSurfaceSessionProbe() -> impl IntoElement {
    let result = signal(SharedString::from("pending"));
    spawn(async move {
        let session = CameraSession::new(CameraSessionConfig::new());
        let outcome = match session.start().await {
            Ok(()) => "ok".to_owned(),
            Err(err) => format!("{}:{}", err.code(), err.kind().as_str()),
        };
        result.set(SharedString::from(outcome));
    });
    nsh_core::element::desktop::window()
        .id("main")
        .content(move || view().flex_1().child(text(result)))
}

#[test]
fn unsupported_surfaces_fail_session_start_with_feature_unavailable() -> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "should not be reached on unsupported surfaces",
    )));

    let environments = [
        Environment {
            os: Os::Web,
            ..Environment::default()
        },
        Environment {
            os: Os::MacOs,
            platform: Some("gpui"),
            ..Environment::default()
        },
        Environment {
            os: Os::Linux,
            idiom: Idiom::Terminal,
            cell: Some(Size::new(Points(8.0), Points(16.0))),
            ..Environment::default()
        },
    ];

    for environment in environments {
        let mut app = Headless::start(EngineConfig {
            environment,
            context: fake.engine_context(),
            ..EngineConfig::new(Root::of::<UnsupportedSurfaceSessionProbe>())
        })
        .map_err(|error| error.to_string())?;
        app.wait_for("text:ERR_FEATURE_UNAVAILABLE_ON_PLATFORM:unavailable")?;
    }

    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct BackgroundProbeProps {
    pause_in_background: Prop<bool>,
}

#[component]
fn BackgroundProbe(props: BackgroundProbeProps) -> impl IntoElement {
    let pause_in_background = props.pause_in_background.get_untracked();
    let session = CameraSession::new(
        CameraSessionConfig::new().with_pause_in_background(pause_in_background),
    );
    let state_text = signal(SharedString::from("Idle"));
    let interrupted_log = signal(SharedString::from("none"));
    let error_log = signal(SharedString::from("none"));

    let _state_sub = stored(Some(session.on_state(move |ev: CameraStateEvent| {
        state_text.set(SharedString::from(format!("{:?}", ev.state)));
    })));
    let _int_sub = stored(Some(session.on_interrupted(
        move |ev: CameraInterruptedEvent| {
            let entry = format!("{}:{:?}", ev.interrupted, ev.reason);
            interrupted_log.update(|log| {
                if log.as_str() == "none" {
                    *log = SharedString::from(entry);
                } else {
                    *log = SharedString::from(format!("{log},{entry}"));
                }
            });
        },
    )));
    let _err_sub = stored(Some(session.on_error(move |ev: CameraErrorEvent| {
        error_log.set(SharedString::from(format!("{}:{:?}", ev.code, ev.kind)));
    })));

    let start_session = session.clone();
    let pause_session = session.clone();
    let stop_session = session.clone();
    let _keep_session = stored(session);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let start_session = start_session.clone();
            let pause_session = pause_session.clone();
            let stop_session = stop_session.clone();
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "state:{};int:{};err:{}",
                        state_text.get(),
                        interrupted_log.get(),
                        error_log.get()
                    )
                }))
                .child(
                    view()
                        .test_id("start")
                        .on_press(move || {
                            let session = start_session.clone();
                            spawn(async move {
                                let _ = session.start().await;
                            });
                        })
                        .child(text("Start")),
                )
                .child(
                    view()
                        .test_id("pause")
                        .on_press(move || {
                            let session = pause_session.clone();
                            spawn(async move {
                                let _ = session.pause().await;
                            });
                        })
                        .child(text("Pause")),
                )
                .child(
                    view()
                        .test_id("stop")
                        .on_press(move || {
                            let session = stop_session.clone();
                            spawn(async move {
                                let _ = session.stop().await;
                            });
                        })
                        .child(text("Stop")),
                )
        })
}

#[test]
fn pause_in_background_suspends_on_background_and_resumes_on_foreground() -> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<BackgroundProbe>(|| BackgroundProbeProps {
            pause_in_background: Prop::from(true),
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:state:Idle;int:none;err:none")?;
    app.press("id:start")?;
    app.wait_for("text:state:Running;int:none;err:none")?;
    assert_eq!(fake.active_captures().len(), 1);

    app.set_environment("background", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    app.wait_for("text:state:Interrupted;int:true:Background;err:none")?;
    assert!(fake.active_captures().is_empty());

    app.set_environment("active", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    app.wait_for("text:state:Running;int:true:Background,false:Background;err:none")?;
    assert_eq!(fake.active_captures().len(), 1);
    assert!(!fake.active_captures()[0].paused);

    app.press("id:pause")?;
    app.wait_for("text:state:Paused;int:true:Background,false:Background;err:none")?;
    assert!(fake.active_captures()[0].paused);

    app.set_environment("background-while-paused", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    app.wait_for(
        "text:state:Interrupted;int:true:Background,false:Background,true:Background;err:none",
    )?;
    assert!(fake.active_captures().is_empty());

    app.set_environment("active-while-paused", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    app.wait_for(
        "text:state:Paused;int:true:Background,false:Background,true:Background,false:Background;err:none",
    )?;
    assert_eq!(fake.active_captures().len(), 1);
    assert!(fake.active_captures()[0].paused);

    app.set_environment("background-before-stop", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    app.wait_for(
        "text:state:Interrupted;int:true:Background,false:Background,true:Background,false:Background,true:Background;err:none",
    )?;
    app.press("id:stop")?;
    app.wait_for(
        "text:state:Idle;int:true:Background,false:Background,true:Background,false:Background,true:Background;err:none",
    )?;
    app.set_environment("active-after-stop", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    assert!(fake.active_captures().is_empty());
    assert!(app.screen().shows(
        "state:Idle;int:true:Background,false:Background,true:Background,false:Background,true:Background;err:none"
    ));

    Ok(())
}

#[test]
fn pause_in_background_false_keeps_session_running_in_background() -> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<BackgroundProbe>(|| BackgroundProbeProps {
            pause_in_background: Prop::from(false),
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:state:Idle;int:none;err:none")?;
    app.press("id:start")?;
    app.wait_for("text:state:Running;int:none;err:none")?;
    assert_eq!(fake.active_captures().len(), 1);

    app.set_environment("background", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    assert_eq!(fake.active_captures().len(), 1);
    assert!(app.screen().shows("state:Running;int:none;err:none"));

    app.set_environment("active", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    assert_eq!(fake.active_captures().len(), 1);
    assert!(app.screen().shows("state:Running;int:none;err:none"));

    Ok(())
}

#[test]
fn os_interruption_and_background_unplug_emit_expected_events_in_headless() -> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<BackgroundProbe>(|| BackgroundProbeProps {
            pause_in_background: Prop::from(true),
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:state:Idle;int:none;err:none")?;
    app.press("id:start")?;
    app.wait_for("text:state:Running;int:none;err:none")?;

    fake.inject_interruption(InterruptionReason::System);
    app.wait_for("text:state:Interrupted;int:true:System;err:none")?;

    fake.end_interruption(InterruptionReason::System);
    app.wait_for("text:state:Running;int:true:System,false:System;err:none")?;

    app.set_environment("background-before-unplug", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    app.wait_for("text:state:Interrupted;int:true:System,false:System,true:Background;err:none")?;

    assert!(fake.unplug_device("fake-back"));
    app.wait_for(
        "text:state:Idle;int:true:System,false:System,true:Background;err:ENOENT:DeviceNotFound",
    )?;
    assert!(fake.active_captures().is_empty());

    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct SessionConsumerProps {
    session: Prop<CameraSession>,
}

#[component]
fn SessionConsumer(props: SessionConsumerProps) -> impl IntoElement {
    let session = props.session.get_untracked();
    let label = signal(SharedString::from(format!("prop:{:?}", session.state())));
    let _sub = stored(Some(session.on_state(move |ev: CameraStateEvent| {
        label.set(SharedString::from(format!("prop:{:?}", ev.state)));
    })));
    nsh_core::element::desktop::window()
        .id("main")
        .content(move || view().flex_1().child(text(label)))
}

#[test]
fn camera_session_implements_js_value_as_a_typed_component_prop() -> Result<(), String> {
    let mut probe_registry = nsh_core::element::Registry::ui_set("test/session-prop");
    probe_registry.register::<SessionConsumer>();
    let declared = nsh_core::element::declarations(&probe_registry, &[]);
    assert!(
        declared.contains("session: CameraSession;"),
        "expected `session: CameraSession;` in:\n{declared}"
    );

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let session = CameraSession::new(CameraSessionConfig::new());
    let passed = session.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<SessionConsumer>(move || SessionConsumerProps {
            session: Prop::from(passed.clone()),
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:prop:Idle")?;
    let _guard = fake.enter();
    block_on_ready(session.start()).map_err(|err| err.to_string())?;
    app.wait_for("text:prop:Running")?;
    block_on_ready(session.close());
    app.wait_for("text:prop:Closed")?;
    Ok(())
}

#[test]
fn unplugging_device_during_in_flight_start_surfaces_enoent_and_drops_handle() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_defer_starts(true);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let errors: Rc<RefCell<Vec<CameraErrorEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let error_sink = errors.clone();
    let _sub = session.on_error(move |event| error_sink.borrow_mut().push(event));

    let mut start_fut = std::pin::pin!(session.start());
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    assert!(matches!(start_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(session.state(), CameraSessionState::Starting);

    assert!(fake.unplug_device("fake-back"));
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(errors.borrow().len(), 1);
    assert_eq!(errors.borrow()[0].code, ENOENT);

    assert!(fake.complete_next_start());
    let result = match start_fut.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("in-flight start should settle after completion"),
    };
    assert!(result.is_err());
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());
}

#[test]
fn background_during_in_flight_resume_and_os_interruption_never_leaves_hardware_running()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<BackgroundProbe>(|| BackgroundProbeProps {
            pause_in_background: Prop::from(true),
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:state:Idle;int:none;err:none")?;
    app.press("id:start")?;
    app.wait_for("text:state:Running;int:none;err:none")?;

    app.set_environment("bg-1", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    app.wait_for("text:state:Interrupted;int:true:Background;err:none")?;

    fake.set_defer_starts(true);
    app.set_environment("active-deferred", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    assert_eq!(fake.pending_start_count(), 1);

    app.set_environment("bg-during-resume", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    assert!(fake.complete_next_start());
    app.set_environment("settle-bg", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    assert!(fake.active_captures().is_empty());
    assert!(
        app.screen()
            .shows("state:Interrupted;int:true:Background;err:none")
    );

    fake.set_defer_starts(false);
    app.set_environment("active-2", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    app.wait_for("text:state:Running;int:true:Background,false:Background;err:none")?;

    fake.inject_interruption(InterruptionReason::System);
    app.wait_for(
        "text:state:Interrupted;int:true:Background,false:Background,true:System;err:none",
    )?;

    app.set_environment("bg-during-os-int", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    assert!(fake.active_captures().is_empty());

    fake.end_interruption(InterruptionReason::System);
    assert!(fake.active_captures().is_empty());

    app.set_environment("active-after-os-int", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    app.wait_for(
        "text:state:Running;int:true:Background,false:Background,true:System,true:Background,false:Background;err:none",
    )?;
    assert_eq!(fake.active_captures().len(), 1);

    Ok(())
}

#[component]
fn ToggleBackgroundConfigProbe() -> impl IntoElement {
    let session = CameraSession::new(CameraSessionConfig::new().with_pause_in_background(false));
    let state_text = signal(SharedString::from("Idle"));
    let _sub = stored(Some(session.on_state(move |ev: CameraStateEvent| {
        state_text.set(SharedString::from(format!("{:?}", ev.state)));
    })));
    let start_session = session.clone();
    let enable_bg_pause = session.clone();
    let _keep = stored(session);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let start_session = start_session.clone();
            let enable_bg_pause = enable_bg_pause.clone();
            view()
                .flex_1()
                .child(text(move || format!("toggle:{}", state_text.get())))
                .child(
                    view()
                        .test_id("start")
                        .on_press(move || {
                            let session = start_session.clone();
                            spawn(async move {
                                let _ = session.start().await;
                            });
                        })
                        .child(text("Start")),
                )
                .child(
                    view()
                        .test_id("enable-bg-pause")
                        .on_press(move || {
                            let session = enable_bg_pause.clone();
                            spawn(async move {
                                let _ = session
                                    .configure(
                                        CameraSessionConfig::new().with_pause_in_background(true),
                                    )
                                    .await;
                            });
                        })
                        .child(text("EnableBgPause")),
                )
        })
}

#[test]
fn configure_enabling_pause_in_background_while_backgrounded_suspends_capture() -> Result<(), String>
{
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<ToggleBackgroundConfigProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:toggle:Idle")?;
    app.press("id:start")?;
    app.wait_for("text:toggle:Running")?;

    app.set_environment("background", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    assert_eq!(fake.active_captures().len(), 1);

    app.press("id:enable-bg-pause")?;
    app.wait_for("text:toggle:Interrupted")?;
    assert!(fake.active_captures().is_empty());

    app.set_environment("active", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    app.wait_for("text:toggle:Running")?;
    assert_eq!(fake.active_captures().len(), 1);

    Ok(())
}

#[test]
fn set_zoom_clamps_to_device_bounds_updates_snapshot_and_emits_controls_event() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_devices(vec![
        CameraDevice::new(
            "zoom-cam",
            "Zoom Camera",
            CameraFacing::Back,
            Lens::MultiCam,
        )
        .with_default(true)
        .with_zoom_range(0.5, 6.0)
        .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)]),
    ]);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("zoom-cam"));
    let controls: Rc<RefCell<Vec<CameraControlsEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let controls_sink = controls.clone();
    let _sub = session.on_controls(move |ev| controls_sink.borrow_mut().push(ev));

    let idle_err = block_on_ready(session.set_zoom(2.0)).unwrap_err();
    assert_eq!(idle_err.kind(), CameraErrorKind::Io);
    assert_eq!(idle_err.code(), EIO);

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.zoom(), 1.0);

    let applied_high = block_on_ready(session.set_zoom(12.5)).unwrap();
    assert_eq!(applied_high, 6.0);
    assert_eq!(session.zoom(), 6.0);
    assert_eq!(fake.active_captures()[0].zoom, 6.0);

    let applied_low = block_on_ready(session.set_zoom(0.1)).unwrap();
    assert_eq!(applied_low, 0.5);
    assert_eq!(session.zoom(), 0.5);
    assert_eq!(fake.active_captures()[0].zoom, 0.5);

    let applied_mid = block_on_ready(session.set_zoom(2.5)).unwrap();
    assert_eq!(applied_mid, 2.5);
    assert_eq!(session.zoom(), 2.5);

    let nan_err = block_on_ready(session.set_zoom(f64::NAN)).unwrap_err();
    assert_eq!(nan_err.kind(), CameraErrorKind::InvalidArgument);
    assert_eq!(nan_err.code(), EINVAL);
    assert_eq!(session.zoom(), 2.5);

    let inf_err = block_on_ready(session.set_zoom(f64::INFINITY)).unwrap_err();
    assert_eq!(inf_err.kind(), CameraErrorKind::InvalidArgument);
    assert_eq!(inf_err.code(), EINVAL);

    let seen = controls.borrow();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].zoom, 6.0);
    assert_eq!(seen[1].zoom, 0.5);
    assert_eq!(seen[2].zoom, 2.5);
    assert_eq!(seen[2].torch, TorchMode::Off);
    assert_eq!(seen[2].torch_level, 0.0);
    assert_eq!(seen[2].exposure_bias, 0.0);
    assert_eq!(seen[2].focus_mode, FocusMode::ContinuousAuto);
    assert_eq!(seen[2].exposure_mode, ExposureMode::ContinuousAuto);
    assert_eq!(seen[2].focus_point, None);
    assert_eq!(seen[2].exposure_point, None);
    assert_eq!(seen[2].stabilization, StabilizationMode::Off);
}

#[test]
fn set_exposure_bias_and_torch_clamp_or_fail_with_err_unsupported() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_devices(vec![
        CameraDevice::new("full-cam", "Full Cam", CameraFacing::Back, Lens::Wide)
            .with_default(true)
            .with_torch(true)
            .with_torch_level(true)
            .with_exposure_bias_range(Some(ExposureBiasRange::new(-2.0, 2.0)))
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
        CameraDevice::new(
            "binary-torch",
            "Binary Torch",
            CameraFacing::Back,
            Lens::Wide,
        )
        .with_torch(true)
        .with_torch_level(false)
        .with_exposure_bias_range(None)
        .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
        CameraDevice::new("bare-cam", "Bare Cam", CameraFacing::Front, Lens::Wide)
            .with_torch(false)
            .with_torch_level(false)
            .with_exposure_bias_range(None)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
    ]);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("full-cam"));
    let controls: Rc<RefCell<Vec<CameraControlsEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let controls_sink = controls.clone();
    let _sub = session.on_controls(move |ev| controls_sink.borrow_mut().push(ev));

    block_on_ready(session.start()).unwrap();

    assert_eq!(block_on_ready(session.set_exposure_bias(4.5)).unwrap(), 2.0);
    assert_eq!(session.exposure_bias(), 2.0);
    assert_eq!(fake.active_captures()[0].exposure_bias, 2.0);

    assert_eq!(
        block_on_ready(session.set_exposure_bias(-9.0)).unwrap(),
        -2.0
    );
    assert_eq!(session.exposure_bias(), -2.0);

    let nan_ev = block_on_ready(session.set_exposure_bias(f64::NAN)).unwrap_err();
    assert_eq!(nan_ev.kind(), CameraErrorKind::InvalidArgument);
    assert_eq!(nan_ev.code(), EINVAL);

    block_on_ready(session.set_torch(TorchMode::On)).unwrap();
    assert_eq!(session.torch(), TorchMode::On);
    assert_eq!(session.torch_level(), 1.0);
    assert_eq!(fake.active_captures()[0].torch, TorchMode::On);
    assert_eq!(fake.active_captures()[0].torch_level, 1.0);

    assert_eq!(block_on_ready(session.set_torch_level(1.8)).unwrap(), 1.0);
    assert_eq!(block_on_ready(session.set_torch_level(0.4)).unwrap(), 0.4);
    assert_eq!(session.torch(), TorchMode::On);
    assert_eq!(session.torch_level(), 0.4);
    assert_eq!(fake.active_captures()[0].torch_level, 0.4);

    assert_eq!(block_on_ready(session.set_torch_level(-0.2)).unwrap(), 0.0);
    assert_eq!(session.torch(), TorchMode::Off);
    assert_eq!(session.torch_level(), 0.0);
    assert_eq!(fake.active_captures()[0].torch, TorchMode::Off);

    let nan_torch = block_on_ready(session.set_torch_level(f64::NAN)).unwrap_err();
    assert_eq!(nan_torch.kind(), CameraErrorKind::InvalidArgument);
    assert_eq!(nan_torch.code(), EINVAL);

    block_on_ready(session.set_torch(TorchMode::Off)).unwrap();
    assert_eq!(session.torch(), TorchMode::Off);
    assert_eq!(session.torch_level(), 0.0);

    block_on_ready(session.switch_device("binary-torch")).unwrap();
    block_on_ready(session.set_torch(TorchMode::On)).unwrap();
    assert_eq!(session.torch(), TorchMode::On);
    assert_eq!(session.torch_level(), 1.0);

    let no_level = block_on_ready(session.set_torch_level(0.5)).unwrap_err();
    assert_eq!(no_level.kind(), CameraErrorKind::Unsupported);
    assert_eq!(no_level.code(), ERR_UNSUPPORTED);

    let no_ev = block_on_ready(session.set_exposure_bias(0.5)).unwrap_err();
    assert_eq!(no_ev.kind(), CameraErrorKind::Unsupported);
    assert_eq!(no_ev.code(), ERR_UNSUPPORTED);

    block_on_ready(session.switch_device("bare-cam")).unwrap();
    assert_eq!(session.torch(), TorchMode::Off);
    assert_eq!(session.torch_level(), 0.0);

    let no_torch_on = block_on_ready(session.set_torch(TorchMode::On)).unwrap_err();
    assert_eq!(no_torch_on.kind(), CameraErrorKind::Unsupported);
    assert_eq!(no_torch_on.code(), ERR_UNSUPPORTED);

    let no_torch_off = block_on_ready(session.set_torch(TorchMode::Off)).unwrap_err();
    assert_eq!(no_torch_off.kind(), CameraErrorKind::Unsupported);
    assert_eq!(no_torch_off.code(), ERR_UNSUPPORTED);

    let no_torch_level = block_on_ready(session.set_torch_level(0.25)).unwrap_err();
    assert_eq!(no_torch_level.kind(), CameraErrorKind::Unsupported);
    assert_eq!(no_torch_level.code(), ERR_UNSUPPORTED);

    assert!(controls.borrow().len() >= 8);
}

#[test]
fn focus_and_exposure_modes_and_points_validate_coords_and_capabilities() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_devices(vec![
        CameraDevice::new("poi-cam", "POI Cam", CameraFacing::Back, Lens::Wide)
            .with_default(true)
            .with_focus_point(true)
            .with_exposure_point(true)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
        CameraDevice::new("no-poi-cam", "No POI Cam", CameraFacing::Front, Lens::Wide)
            .with_focus_point(false)
            .with_exposure_point(false)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
    ]);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("poi-cam"));
    let controls: Rc<RefCell<Vec<CameraControlsEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let controls_sink = controls.clone();
    let _sub = session.on_controls(move |ev| controls_sink.borrow_mut().push(ev));

    block_on_ready(session.start()).unwrap();

    block_on_ready(session.focus_at(0.0, 1.0)).unwrap();
    assert_eq!(session.focus_point(), Some(NormalizedPoint::new(0.0, 1.0)));
    assert_eq!(
        fake.active_captures()[0].focus_point,
        Some(NormalizedPoint::new(0.0, 1.0))
    );

    block_on_ready(session.set_focus_mode(FocusMode::Locked)).unwrap();
    assert_eq!(session.focus_mode(), FocusMode::Locked);
    assert_eq!(session.focus_point(), Some(NormalizedPoint::new(0.0, 1.0)));
    assert_eq!(fake.active_captures()[0].focus_mode, FocusMode::Locked);

    block_on_ready(session.expose_at(0.25, 0.75)).unwrap();
    assert_eq!(
        session.exposure_point(),
        Some(NormalizedPoint::new(0.25, 0.75))
    );
    assert_eq!(
        fake.active_captures()[0].exposure_point,
        Some(NormalizedPoint::new(0.25, 0.75))
    );

    block_on_ready(session.set_exposure_mode(ExposureMode::Locked)).unwrap();
    assert_eq!(session.exposure_mode(), ExposureMode::Locked);
    assert_eq!(
        session.exposure_point(),
        Some(NormalizedPoint::new(0.25, 0.75))
    );
    assert_eq!(
        fake.active_captures()[0].exposure_mode,
        ExposureMode::Locked
    );

    for (x, y) in [
        (-0.01, 0.5),
        (1.01, 0.5),
        (0.5, -0.01),
        (0.5, 1.01),
        (f64::NAN, 0.5),
        (0.5, f64::INFINITY),
    ] {
        let focus_err = block_on_ready(session.focus_at(x, y)).unwrap_err();
        assert_eq!(focus_err.kind(), CameraErrorKind::InvalidArgument);
        assert_eq!(focus_err.code(), EINVAL);

        let expose_err = block_on_ready(session.expose_at(x, y)).unwrap_err();
        assert_eq!(expose_err.kind(), CameraErrorKind::InvalidArgument);
        assert_eq!(expose_err.code(), EINVAL);
    }

    block_on_ready(session.set_focus_mode(FocusMode::ContinuousAuto)).unwrap();
    assert_eq!(session.focus_mode(), FocusMode::ContinuousAuto);
    assert_eq!(session.focus_point(), None);
    assert_eq!(fake.active_captures()[0].focus_point, None);

    block_on_ready(session.set_exposure_mode(ExposureMode::ContinuousAuto)).unwrap();
    assert_eq!(session.exposure_mode(), ExposureMode::ContinuousAuto);
    assert_eq!(session.exposure_point(), None);
    assert_eq!(fake.active_captures()[0].exposure_point, None);

    block_on_ready(session.switch_device("no-poi-cam")).unwrap();
    let focus_unsup = block_on_ready(session.focus_at(0.5, 0.5)).unwrap_err();
    assert_eq!(focus_unsup.kind(), CameraErrorKind::Unsupported);
    assert_eq!(focus_unsup.code(), ERR_UNSUPPORTED);

    let expose_unsup = block_on_ready(session.expose_at(0.5, 0.5)).unwrap_err();
    assert_eq!(expose_unsup.kind(), CameraErrorKind::Unsupported);
    assert_eq!(expose_unsup.code(), ERR_UNSUPPORTED);

    assert_eq!(controls.borrow().len(), 6);
}

#[test]
fn stabilization_config_and_control_persistence_across_pause_resume_and_switch() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_stabilization(StabilizationMode::Cinematic),
    );
    let controls: Rc<RefCell<Vec<CameraControlsEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let controls_sink = controls.clone();
    let _sub = session.on_controls(move |ev| controls_sink.borrow_mut().push(ev));

    assert_eq!(session.stabilization(), StabilizationMode::Off);
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.stabilization(), StabilizationMode::Cinematic);
    assert_eq!(
        fake.active_captures()[0].stabilization,
        StabilizationMode::Cinematic
    );
    assert_eq!(controls.borrow().len(), 1);
    assert_eq!(
        controls.borrow()[0].stabilization,
        StabilizationMode::Cinematic
    );

    assert_eq!(block_on_ready(session.set_zoom(5.0)).unwrap(), 5.0);
    assert_eq!(block_on_ready(session.set_torch_level(0.6)).unwrap(), 0.6);
    assert_eq!(
        block_on_ready(session.set_exposure_bias(1.25)).unwrap(),
        1.25
    );
    block_on_ready(session.focus_at(0.3, 0.7)).unwrap();
    block_on_ready(session.set_focus_mode(FocusMode::Locked)).unwrap();
    block_on_ready(session.expose_at(0.4, 0.6)).unwrap();
    block_on_ready(session.set_exposure_mode(ExposureMode::Locked)).unwrap();

    block_on_ready(session.pause()).unwrap();
    assert_eq!(session.zoom(), 5.0);
    assert_eq!(session.torch(), TorchMode::On);
    assert_eq!(session.torch_level(), 0.6);
    assert_eq!(session.exposure_bias(), 1.25);
    assert_eq!(session.focus_mode(), FocusMode::Locked);
    assert_eq!(session.focus_point(), Some(NormalizedPoint::new(0.3, 0.7)));
    assert_eq!(session.exposure_mode(), ExposureMode::Locked);
    assert_eq!(
        session.exposure_point(),
        Some(NormalizedPoint::new(0.4, 0.6))
    );
    assert_eq!(session.stabilization(), StabilizationMode::Cinematic);

    assert_eq!(block_on_ready(session.set_zoom(4.0)).unwrap(), 4.0);
    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.zoom(), 4.0);
    assert_eq!(session.torch(), TorchMode::On);
    assert_eq!(session.torch_level(), 0.6);
    assert_eq!(session.exposure_bias(), 1.25);
    assert_eq!(session.focus_mode(), FocusMode::Locked);
    assert_eq!(session.focus_point(), Some(NormalizedPoint::new(0.3, 0.7)));
    assert_eq!(session.exposure_mode(), ExposureMode::Locked);
    assert_eq!(
        session.exposure_point(),
        Some(NormalizedPoint::new(0.4, 0.6))
    );
    assert_eq!(session.stabilization(), StabilizationMode::Cinematic);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("fake-back")
                .with_stabilization(StabilizationMode::Standard),
        ),
    )
    .unwrap();
    assert_eq!(session.stabilization(), StabilizationMode::Standard);
    assert_eq!(
        fake.active_captures()[0].stabilization,
        StabilizationMode::Standard
    );
    assert_eq!(
        controls.borrow().last().map(|ev| ev.stabilization),
        Some(StabilizationMode::Standard)
    );

    block_on_ready(session.switch_device("fake-front")).unwrap();
    assert_eq!(session.zoom(), 2.0);
    assert_eq!(session.torch(), TorchMode::Off);
    assert_eq!(session.torch_level(), 0.0);
    assert_eq!(session.exposure_bias(), 1.25);
    assert_eq!(session.focus_mode(), FocusMode::Locked);
    assert_eq!(session.focus_point(), None);
    assert_eq!(session.exposure_mode(), ExposureMode::Locked);
    assert_eq!(
        session.exposure_point(),
        Some(NormalizedPoint::new(0.4, 0.6))
    );
    assert_eq!(session.stabilization(), StabilizationMode::Off);
    assert_eq!(fake.active_captures()[0].zoom, 2.0);
    assert_eq!(fake.active_captures()[0].exposure_bias, 1.25);
    assert_eq!(
        fake.active_captures()[0].stabilization,
        StabilizationMode::Off
    );
    assert_eq!(
        controls
            .borrow()
            .last()
            .map(|ev| (ev.zoom, ev.torch, ev.stabilization)),
        Some((2.0, TorchMode::Off, StabilizationMode::Off))
    );
}

#[component]
fn ControlsHeadlessProbe() -> impl IntoElement {
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_stabilization(StabilizationMode::Auto),
    );
    let summary = signal(SharedString::from("init"));
    let last_error = signal(SharedString::from("none"));

    let format_controls = |s: &CameraSession| {
        SharedString::from(format!(
            "state={:?}|zoom={}|torch={:?}:{:.2}|ev={:.2}|focus={:?}|exp={:?}|stab={:?}",
            s.state(),
            s.zoom(),
            s.torch(),
            s.torch_level(),
            s.exposure_bias(),
            s.focus_mode(),
            s.exposure_mode(),
            s.stabilization()
        ))
    };

    let s_for_state = session.clone();
    let _state_sub = stored(Some(session.on_state(move |_ev| {
        summary.set(format_controls(&s_for_state));
    })));
    let s_for_controls = session.clone();
    let _controls_sub = stored(Some(session.on_controls(move |_ev| {
        summary.set(format_controls(&s_for_controls));
    })));

    let start_s = session.clone();
    let apply_s = session.clone();
    let pause_s = session.clone();
    let resume_s = session.clone();
    let switch_s = session.clone();
    let bad_torch_s = session.clone();
    let _keep = stored(session);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let start_s = start_s.clone();
            let apply_s = apply_s.clone();
            let pause_s = pause_s.clone();
            let resume_s = resume_s.clone();
            let switch_s = switch_s.clone();
            let bad_torch_s = bad_torch_s.clone();
            view()
                .flex_1()
                .child(text(move || format!("ctrl:{}", summary.get())))
                .child(text(move || format!("err:{}", last_error.get())))
                .child(
                    view()
                        .test_id("start")
                        .on_press(move || {
                            let s = start_s.clone();
                            spawn(async move {
                                let _ = s.start().await;
                            });
                        })
                        .child(text("Start")),
                )
                .child(
                    view()
                        .test_id("apply")
                        .on_press(move || {
                            let s = apply_s.clone();
                            spawn(async move {
                                let _ = s.set_zoom(20.0).await;
                                let _ = s.set_torch_level(0.5).await;
                                let _ = s.set_exposure_bias(-5.0).await;
                                let _ = s.focus_at(0.5, 0.5).await;
                                let _ = s.set_focus_mode(FocusMode::Locked).await;
                            });
                        })
                        .child(text("Apply")),
                )
                .child(
                    view()
                        .test_id("pause")
                        .on_press(move || {
                            let s = pause_s.clone();
                            spawn(async move {
                                let _ = s.pause().await;
                            });
                        })
                        .child(text("Pause")),
                )
                .child(
                    view()
                        .test_id("resume")
                        .on_press(move || {
                            let s = resume_s.clone();
                            spawn(async move {
                                let _ = s.resume().await;
                            });
                        })
                        .child(text("Resume")),
                )
                .child(
                    view()
                        .test_id("switch-front")
                        .on_press(move || {
                            let s = switch_s.clone();
                            spawn(async move {
                                let _ = s.switch_device("fake-front").await;
                            });
                        })
                        .child(text("SwitchFront")),
                )
                .child(
                    view()
                        .test_id("bad-torch")
                        .on_press(move || {
                            let s = bad_torch_s.clone();
                            spawn(async move {
                                if let Err(err) = s.set_torch(TorchMode::On).await {
                                    last_error.set(SharedString::from(err.code()));
                                }
                            });
                        })
                        .child(text("BadTorch")),
                )
        })
}

#[test]
fn headless_rust_controls_clamping_persistence_and_background_restore() -> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<ControlsHeadlessProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:ctrl:init")?;
    app.press("id:start")?;
    app.wait_for(
        "text:ctrl:state=Running|zoom=1|torch=Off:0.00|ev=0.00|focus=ContinuousAuto|exp=ContinuousAuto|stab=Auto",
    )?;

    app.press("id:apply")?;
    app.wait_for(
        "text:ctrl:state=Running|zoom=8|torch=On:0.50|ev=-2.00|focus=Locked|exp=ContinuousAuto|stab=Auto",
    )?;

    app.press("id:pause")?;
    app.wait_for(
        "text:ctrl:state=Paused|zoom=8|torch=On:0.50|ev=-2.00|focus=Locked|exp=ContinuousAuto|stab=Auto",
    )?;

    app.press("id:resume")?;
    app.wait_for(
        "text:ctrl:state=Running|zoom=8|torch=On:0.50|ev=-2.00|focus=Locked|exp=ContinuousAuto|stab=Auto",
    )?;

    app.set_environment("background", |env| {
        env.lifecycle = Lifecycle::Background;
    })?;
    app.wait_for(
        "text:ctrl:state=Interrupted|zoom=8|torch=On:0.50|ev=-2.00|focus=Locked|exp=ContinuousAuto|stab=Auto",
    )?;
    assert!(fake.active_captures().is_empty());

    app.set_environment("active", |env| {
        env.lifecycle = Lifecycle::Active;
    })?;
    app.wait_for(
        "text:ctrl:state=Running|zoom=8|torch=On:0.50|ev=-2.00|focus=Locked|exp=ContinuousAuto|stab=Auto",
    )?;
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].zoom, 8.0);
    assert_eq!(fake.active_captures()[0].torch, TorchMode::On);
    assert_eq!(fake.active_captures()[0].torch_level, 0.5);
    assert_eq!(fake.active_captures()[0].exposure_bias, -2.0);
    assert_eq!(fake.active_captures()[0].focus_mode, FocusMode::Locked);
    assert_eq!(
        fake.active_captures()[0].stabilization,
        StabilizationMode::Auto
    );

    app.press("id:switch-front")?;
    app.wait_for(
        "text:ctrl:state=Running|zoom=2|torch=Off:0.00|ev=-2.00|focus=Locked|exp=ContinuousAuto|stab=Off",
    )?;

    app.press("id:bad-torch")?;
    app.wait_for("text:err:ERR_UNSUPPORTED")?;

    Ok(())
}

#[test]
fn hotplug_capability_update_and_stop_emit_controls_reset_events() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let controls: Rc<RefCell<Vec<CameraControlsEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let controls_sink = controls.clone();
    let _sub = session.on_controls(move |ev| controls_sink.borrow_mut().push(ev));

    block_on_ready(session.start()).unwrap();
    assert_eq!(block_on_ready(session.set_zoom(6.0)).unwrap(), 6.0);
    assert_eq!(block_on_ready(session.set_exposure_bias(1.5)).unwrap(), 1.5);
    block_on_ready(session.expose_at(0.4, 0.6)).unwrap();

    fake.plug_device(
        CameraDevice::new("fake-back", "Reduced Back", CameraFacing::Back, Lens::Wide)
            .with_default(true)
            .with_zoom_range(1.0, 3.0)
            .with_exposure_point(false)
            .with_exposure_bias_range(None)
            .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)]),
    );

    assert_eq!(session.zoom(), 3.0);
    assert_eq!(session.exposure_bias(), 0.0);
    assert_eq!(session.exposure_point(), None);
    let after_update = *controls
        .borrow()
        .last()
        .expect("controls event after hotplug");
    assert_eq!(after_update.zoom, 3.0);
    assert_eq!(after_update.exposure_bias, 0.0);
    assert_eq!(after_update.exposure_point, None);

    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.zoom(), 1.0);
    let after_stop = *controls.borrow().last().expect("controls event after stop");
    assert_eq!(after_stop.zoom, 1.0);
    assert_eq!(after_stop.torch, TorchMode::Off);
    assert_eq!(after_stop.stabilization, StabilizationMode::Off);
}

#[test]
fn start_clamps_non_unit_min_zoom_and_controls_survive_pause_without_superseded_error() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_devices(vec![
        CameraDevice::new("tele-cam", "Telephoto", CameraFacing::Back, Lens::Telephoto)
            .with_default(true)
            .with_zoom_range(2.0, 10.0)
            .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)]),
    ]);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("tele-cam"));
    let controls: Rc<RefCell<Vec<CameraControlsEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let controls_sink = controls.clone();
    let _sub = session.on_controls(move |ev| controls_sink.borrow_mut().push(ev));

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.zoom(), 2.0);
    assert_eq!(fake.active_captures()[0].zoom, 2.0);
    assert_eq!(controls.borrow().len(), 1);
    assert_eq!(controls.borrow()[0].zoom, 2.0);

    let zoom_fut = session.set_zoom(5.0);
    block_on_ready(session.pause()).unwrap();
    let applied = block_on_ready(zoom_fut).unwrap();
    assert_eq!(applied, 5.0);
    assert_eq!(session.zoom(), 5.0);
    assert_eq!(fake.active_captures()[0].zoom, 5.0);
}

#[test]
fn backend_interruptions_and_errors_still_reach_a_session_after_pause_resume_and_configure() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));

    block_on_ready(session.start()).unwrap();
    block_on_ready(session.pause()).unwrap();
    block_on_ready(session.resume()).unwrap();
    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);
    fake.end_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Running);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("fake-back")
                .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0)),
        ),
    )
    .unwrap();
    fake.inject_session_error(
        "fake-back",
        CameraError::new(CameraErrorKind::Io, "pipeline crashed"),
    );
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());
}

fn tiny_bgra_frame(buf: &[u8]) -> Frame<'_> {
    Frame::new(2, 2, PixelFormat::Bgra(Plane::new(buf, 8, 4))).expect("valid tiny frame")
}

#[test]
fn pause_overlapping_deferred_device_switch_settles_with_matching_warm_capture_and_ownership() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });

    block_on_ready(session.start()).unwrap();
    let pixels = [42u8; 16];
    let frame = tiny_bgra_frame(&pixels);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    fake.set_defer_starts(true);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let mut switch_fut = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(switch_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_start_count(), 1);

    let mut pause_fut = std::pin::pin!(session.pause());
    let mut pause_result = match pause_fut.as_mut().poll(&mut cx) {
        Poll::Ready(result) => Some(result),
        Poll::Pending => None,
    };

    assert!(fake.complete_next_start());
    let switch_result = match switch_fut.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("switch should settle once deferred start completes"),
    };
    let pause_result = match pause_result.take() {
        Some(result) => result,
        None => match pause_fut.as_mut().poll(&mut cx) {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("pause should settle once overlapping switch settles"),
        },
    };

    assert!(
        switch_result.is_ok(),
        "switch_device failed: {switch_result:?}"
    );
    assert!(pause_result.is_ok(), "pause failed: {pause_result:?}");
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-front");
    assert!(captures[0].paused);

    assert_eq!(fake.push_frame("fake-front", &frame), 0);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    fake.set_defer_starts(false);
    let front_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    let busy = block_on_ready(front_competitor.start()).unwrap_err();
    assert_eq!(busy.kind(), CameraErrorKind::Busy);
    assert_eq!(busy.code(), EBUSY);

    let back_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(back_competitor.start()).unwrap();
    block_on_ready(back_competitor.stop()).unwrap();

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-front");
    assert!(!captures[0].paused);
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 2);

    block_on_ready(session.close());
}

#[test]
fn stop_and_close_during_deferred_device_switch_release_ownership_even_with_delayed_completion() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(session.start()).unwrap();

    fake.set_defer_starts(true);
    let mut switch_fut = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(switch_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_start_count(), 1);

    let mut pause_fut = std::pin::pin!(session.pause());
    let _ = pause_fut.as_mut().poll(&mut cx);

    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    let pause_after_stop = match pause_fut.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("pause should settle after stop"),
    };
    assert!(pause_after_stop.is_err());

    fake.set_defer_starts(false);
    let competitor = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    block_on_ready(competitor.start()).unwrap();
    block_on_ready(competitor.stop()).unwrap();

    assert!(fake.complete_next_start());
    let delayed_switch = match switch_fut.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("delayed switch should settle after stop"),
    };
    assert!(delayed_switch.is_err());
    assert!(fake.active_captures().is_empty());

    block_on_ready(session.start()).unwrap();
    fake.set_defer_starts(true);
    let mut close_switch_fut = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(
        close_switch_fut.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    block_on_ready(session.close());
    assert_eq!(session.state(), CameraSessionState::Closed);

    fake.set_defer_starts(false);
    let after_close_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    block_on_ready(after_close_competitor.start()).unwrap();
    block_on_ready(after_close_competitor.stop()).unwrap();

    assert!(fake.complete_next_start());
    let delayed_close_switch = match close_switch_fut.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("delayed switch should settle after close"),
    };
    assert!(delayed_close_switch.is_err());
    assert!(fake.active_captures().is_empty());
}

#[test]
fn failed_deferred_switch_during_pause_overlap_releases_ownership_and_stays_recoverable() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(session.start()).unwrap();

    fake.set_defer_starts(true);
    let mut switch_fut = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(switch_fut.as_mut().poll(&mut cx), Poll::Pending));

    let mut pause_fut = std::pin::pin!(session.pause());
    let _ = pause_fut.as_mut().poll(&mut cx);

    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "front sensor failed",
    )));
    assert!(fake.complete_next_start());

    let switch_err = match switch_fut.as_mut().poll(&mut cx) {
        Poll::Ready(Err(err)) => err,
        other => panic!("expected switch error, got {other:?}"),
    };
    assert_eq!(switch_err.code(), EIO);
    let pause_err = match pause_fut.as_mut().poll(&mut cx) {
        Poll::Ready(Err(err)) => err,
        other => panic!("expected pause error, got {other:?}"),
    };
    assert_eq!(pause_err.code(), EIO);
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    fake.set_start_error(None);
    fake.set_defer_starts(false);
    let front_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    block_on_ready(front_competitor.start()).unwrap();
    block_on_ready(front_competitor.stop()).unwrap();

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    block_on_ready(session.close());
}

#[test]
fn switch_device_during_system_interruption_recovers_on_selected_device_preserving_running_and_paused()
 {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_target_resolution(Resolution::new(1920, 1080)),
    );
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });

    let pixels = [7u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-back")
    );
    assert_eq!(
        session.format(),
        Some(CameraFormat::new(1920, 1080, 15.0, 30.0))
    );

    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);

    block_on_ready(session.switch_device("fake-front")).unwrap();
    fake.end_interruption(InterruptionReason::System);

    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert_eq!(
        session.format(),
        Some(CameraFormat::new(1280, 720, 15.0, 30.0))
    );
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-front");
    assert!(!captures[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    let back_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(back_competitor.start()).unwrap();
    block_on_ready(back_competitor.stop()).unwrap();

    let front_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    assert_eq!(
        block_on_ready(front_competitor.start()).unwrap_err().code(),
        EBUSY
    );

    block_on_ready(session.pause()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);

    block_on_ready(session.switch_device("fake-back")).unwrap();
    fake.end_interruption(InterruptionReason::System);

    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-back")
    );
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-back");
    assert!(captures[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(fake.push_frame("fake-front", &frame), 0);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 2);

    block_on_ready(session.close());
}

#[test]
fn switch_device_during_system_interruption_reports_enoent_or_ebusy_and_releases_ownership() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let errors: Rc<RefCell<Vec<CameraErrorEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let error_sink = errors.clone();
    let _err_sub = session.on_error(move |ev| error_sink.borrow_mut().push(ev));

    block_on_ready(session.start()).unwrap();
    fake.inject_interruption(InterruptionReason::System);
    block_on_ready(session.switch_device("fake-front")).unwrap();

    let front_device = fake
        .devices()
        .into_iter()
        .find(|d| d.id == "fake-front")
        .unwrap();
    assert!(fake.unplug_device("fake-front"));
    fake.end_interruption(InterruptionReason::System);

    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());
    assert_eq!(errors.borrow().len(), 1);
    assert_eq!(errors.borrow()[0].code, ENOENT);
    assert_eq!(errors.borrow()[0].kind, CameraErrorKind::DeviceNotFound);

    let back_probe = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(back_probe.start()).unwrap();
    block_on_ready(back_probe.stop()).unwrap();

    fake.plug_device(front_device);
    block_on_ready(session.start()).unwrap();
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );

    block_on_ready(session.switch_device("fake-back")).unwrap();
    fake.inject_interruption(InterruptionReason::System);
    block_on_ready(session.switch_device("fake-front")).unwrap();

    let front_holder = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    block_on_ready(front_holder.start()).unwrap();

    fake.end_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(errors.borrow().len(), 2);
    assert_eq!(errors.borrow()[1].code, EBUSY);
    assert_eq!(errors.borrow()[1].kind, CameraErrorKind::Busy);

    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-front");

    let back_probe_2 = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(back_probe_2.start()).unwrap();
    block_on_ready(back_probe_2.stop()).unwrap();

    block_on_ready(front_holder.stop()).unwrap();
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );

    block_on_ready(session.close());
}

#[test]
fn pause_then_resume_overlapping_deferred_switch_settles_running_with_live_capture() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });
    let pixels = [9u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    fake.set_defer_starts(true);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let mut switch_fut = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(switch_fut.as_mut().poll(&mut cx), Poll::Pending));

    let mut pause_fut = std::pin::pin!(session.pause());
    assert!(matches!(pause_fut.as_mut().poll(&mut cx), Poll::Pending));

    let mut resume_fut = std::pin::pin!(session.resume());
    assert!(matches!(resume_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert!(matches!(
        pause_fut.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));

    assert!(fake.complete_next_start());
    assert!(matches!(
        switch_fut.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(matches!(
        resume_fut.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));

    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-front");
    assert!(!captures[0].paused);
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    block_on_ready(session.close());
}

#[test]
fn switch_device_during_in_flight_system_interruption_recovery_supersedes_stale_device() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(session.start()).unwrap();
    fake.inject_interruption(InterruptionReason::System);
    block_on_ready(session.switch_device("fake-front")).unwrap();

    fake.set_defer_starts(true);
    fake.end_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);
    assert_eq!(fake.pending_start_count(), 1);

    fake.set_defer_starts(false);
    block_on_ready(session.switch_device("fake-back")).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-back")
    );

    assert!(fake.complete_next_start());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while fake.active_captures().len() != 1 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-back");

    let front_probe = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    block_on_ready(front_probe.start()).unwrap();
    block_on_ready(front_probe.stop()).unwrap();

    block_on_ready(session.close());
}

#[test]
fn dropping_pending_start_returns_to_idle_releases_lease_and_allows_competing_and_fresh_starts() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    fake.set_defer_starts(true);
    let _guard = fake.enter();

    let first = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let states: Rc<RefCell<Vec<(CameraSessionState, CameraSessionState)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let state_sink = states.clone();
    let _state_sub = first.on_state(move |ev| {
        state_sink.borrow_mut().push((ev.previous, ev.state));
    });
    let errors: Rc<RefCell<Vec<CameraErrorEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let error_sink = errors.clone();
    let _err_sub = first.on_error(move |ev| {
        error_sink.borrow_mut().push(ev);
    });

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut start_fut = Box::pin(first.start());
    assert!(matches!(start_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(first.state(), CameraSessionState::Starting);
    assert_eq!(fake.pending_start_count(), 1);

    drop(start_fut);

    assert_eq!(first.state(), CameraSessionState::Idle);
    assert_eq!(first.device(), None);
    assert_eq!(first.format(), None);
    assert!(fake.active_captures().is_empty());
    assert_eq!(
        *states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Idle),
        ]
    );
    assert!(errors.borrow().is_empty());

    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());
    assert_eq!(
        *states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Idle),
        ]
    );
    assert!(errors.borrow().is_empty());

    fake.set_defer_starts(false);
    let second = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(second.start()).unwrap();
    assert_eq!(second.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-back");

    let busy = block_on_ready(first.start()).unwrap_err();
    assert_eq!(busy.kind(), CameraErrorKind::Busy);
    assert_eq!(busy.code(), EBUSY);
    assert_eq!(first.state(), CameraSessionState::Idle);
    assert_eq!(second.state(), CameraSessionState::Running);

    block_on_ready(second.stop()).unwrap();
    assert!(fake.active_captures().is_empty());

    block_on_ready(first.start()).unwrap();
    assert_eq!(first.state(), CameraSessionState::Running);
    assert_eq!(
        first.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-back")
    );
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-back");

    block_on_ready(first.close());
    block_on_ready(second.close());
}

fn abandon_pending_start(session: &CameraSession) {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut start_fut = Box::pin(session.start());
    assert!(matches!(start_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(session.state(), CameraSessionState::Starting);
    drop(start_fut);
    assert_eq!(session.state(), CameraSessionState::Idle);
}

#[test]
fn late_completion_after_next_acquisition_and_close_never_displaces_capture_or_revives_session() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let pixels = [21u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    let first = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let first_states: Rc<RefCell<Vec<(CameraSessionState, CameraSessionState)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let first_state_sink = first_states.clone();
    let _first_state_sub = first.on_state(move |ev| {
        first_state_sink.borrow_mut().push((ev.previous, ev.state));
    });
    let first_errors: Rc<RefCell<Vec<CameraErrorEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let first_error_sink = first_errors.clone();
    let _first_err_sub = first.on_error(move |ev| {
        first_error_sink.borrow_mut().push(ev);
    });
    let first_frames = Arc::new(AtomicUsize::new(0));
    let first_frames_cb = first_frames.clone();
    let _first_frame_sub = first.on_frame(move |_| {
        first_frames_cb.fetch_add(1, Ordering::Relaxed);
    });

    fake.set_defer_starts(true);
    abandon_pending_start(&first);
    assert_eq!(fake.pending_start_count(), 1);
    assert_eq!(
        *first_states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Idle),
        ]
    );

    fake.set_defer_starts(false);
    let second = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let second_frames = Arc::new(AtomicUsize::new(0));
    let second_frames_cb = second_frames.clone();
    let _second_frame_sub = second.on_frame(move |_| {
        second_frames_cb.fetch_add(1, Ordering::Relaxed);
    });
    block_on_ready(second.start()).unwrap();
    assert_eq!(second.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);

    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Idle);
    assert_eq!(second.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-back");
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(second_frames.load(Ordering::Relaxed), 1);
    assert_eq!(first_frames.load(Ordering::Relaxed), 0);
    assert_eq!(first_states.borrow().len(), 2);
    assert!(first_errors.borrow().is_empty());

    block_on_ready(second.stop()).unwrap();

    fake.set_defer_starts(true);
    abandon_pending_start(&first);

    fake.set_defer_starts(false);
    block_on_ready(first.start()).unwrap();
    assert_eq!(first.state(), CameraSessionState::Running);
    let states_before_late_self = first_states.borrow().len();

    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(first_states.borrow().len(), states_before_late_self);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(first_frames.load(Ordering::Relaxed), 1);
    assert!(first_errors.borrow().is_empty());

    block_on_ready(first.stop()).unwrap();

    fake.set_defer_starts(true);
    abandon_pending_start(&first);

    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "stale start failure before acquisition",
    )));
    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Idle);
    assert!(first_errors.borrow().is_empty());
    assert!(fake.active_captures().is_empty());

    fake.set_start_error(None);
    abandon_pending_start(&first);

    fake.set_defer_starts(false);
    block_on_ready(second.start()).unwrap();
    assert_eq!(second.state(), CameraSessionState::Running);

    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "stale start failure after acquisition",
    )));
    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Idle);
    assert_eq!(second.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert!(first_errors.borrow().is_empty());

    fake.set_start_error(None);
    block_on_ready(second.stop()).unwrap();

    fake.set_defer_starts(true);
    abandon_pending_start(&first);

    let back_device = fake
        .devices()
        .into_iter()
        .find(|d| d.id == "fake-back")
        .unwrap();
    assert!(fake.unplug_device("fake-back"));
    assert_eq!(first.state(), CameraSessionState::Idle);
    assert!(first_errors.borrow().is_empty());
    fake.plug_device(back_device.clone());
    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    abandon_pending_start(&first);

    fake.set_defer_starts(false);
    block_on_ready(first.switch_device("fake-front")).unwrap();
    block_on_ready(first.start()).unwrap();
    assert_eq!(first.state(), CameraSessionState::Running);
    assert_eq!(
        first.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert!(fake.unplug_device("fake-back"));
    assert_eq!(first.state(), CameraSessionState::Running);
    assert_eq!(
        first.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert!(first_errors.borrow().is_empty());
    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-front");
    fake.plug_device(back_device);
    block_on_ready(first.stop()).unwrap();

    fake.set_authorization(Authorization::NotDetermined);
    let auth_err = block_on_ready(first.start()).unwrap_err();
    assert_eq!(auth_err.kind(), CameraErrorKind::NotDetermined);
    assert_eq!(auth_err.code(), EACCES);
    assert_eq!(fake.authorization_request_count(), 0);
    assert_eq!(first.state(), CameraSessionState::Idle);
    fake.set_authorization(Authorization::Granted);

    fake.set_defer_starts(true);
    abandon_pending_start(&first);
    block_on_ready(first.close());
    assert_eq!(first.state(), CameraSessionState::Closed);
    let states_at_close = first_states.borrow().len();
    let errors_at_close = first_errors.borrow().len();

    assert!(fake.complete_next_start());
    assert_eq!(first.state(), CameraSessionState::Closed);
    assert!(fake.active_captures().is_empty());
    assert_eq!(first_states.borrow().len(), states_at_close);
    assert_eq!(first_errors.borrow().len(), errors_at_close);

    assert!(fake.unplug_device("fake-front"));
    assert_eq!(first.state(), CameraSessionState::Closed);
    assert_eq!(first_states.borrow().len(), states_at_close);
    assert_eq!(first_errors.borrow().len(), errors_at_close);

    block_on_ready(second.close());
}

#[test]
fn dropped_pending_pause_reconciles_on_resume_and_resumes_frame_lending() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let states: Rc<RefCell<Vec<(CameraSessionState, CameraSessionState)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let state_sink = states.clone();
    let _state_sub = session.on_state(move |ev| {
        state_sink.borrow_mut().push((ev.previous, ev.state));
    });
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });
    let pixels = [17u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    fake.set_defer_pause_changes(true);
    let mut dropped_pause = Box::pin(session.pause());
    assert!(matches!(
        dropped_pause.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert_eq!(fake.pending_pause_change_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    drop(dropped_pause);

    assert!(fake.complete_next_pause_change(Ok(())));
    assert_eq!(fake.active_captures().len(), 1);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    let mut resume_fut = std::pin::pin!(session.resume());
    assert!(matches!(resume_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_pause_change_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        resume_fut.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 2);
    assert_eq!(
        *states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
        ]
    );

    let mut dropped_pause_for_start = Box::pin(session.pause());
    assert!(matches!(
        dropped_pause_for_start.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    drop(dropped_pause_for_start);
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    fake.set_defer_pause_changes(false);
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 3);

    block_on_ready(session.close());
}

#[test]
fn same_device_format_reconfigure_during_completed_pause_preserves_format_and_resumes_live_capture()
{
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let hd = CameraFormat::new(1920, 1080, 15.0, 30.0);
    let sd = CameraFormat::new(1280, 720, 15.0, 60.0);

    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(hd),
    );
    let states: Rc<RefCell<Vec<(CameraSessionState, CameraSessionState)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let state_sink = states.clone();
    let _state_sub = session.on_state(move |ev| {
        state_sink.borrow_mut().push((ev.previous, ev.state));
    });
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });
    let pixels = [29u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.format(), Some(hd));
    assert_eq!(fake.active_captures()[0].format, hd);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    fake.set_defer_pause_changes(true);
    let mut pause_fut = std::pin::pin!(session.pause());
    assert!(matches!(pause_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_pause_change_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(fake.active_captures()[0].paused);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("fake-back")
                .with_format(sd),
        ),
    )
    .unwrap();
    assert_eq!(session.format(), Some(sd));
    assert_eq!(fake.active_captures()[0].format, sd);

    assert!(matches!(
        pause_fut.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(session.format(), Some(sd));
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.active_captures()[0].format, sd);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    fake.set_defer_pause_changes(false);
    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(session.format(), Some(sd));
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.active_captures()[0].format, sd);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 2);
    assert_eq!(
        *states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Paused),
            (CameraSessionState::Paused, CameraSessionState::Running),
        ]
    );

    block_on_ready(session.close());
}

#[test]
fn superseded_pause_and_resume_acknowledgements_cannot_undo_newer_transitions() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let states: Rc<RefCell<Vec<(CameraSessionState, CameraSessionState)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let state_sink = states.clone();
    let _state_sub = session.on_state(move |ev| {
        state_sink.borrow_mut().push((ev.previous, ev.state));
    });
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });
    let pixels = [33u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    fake.set_defer_pause_changes(true);
    let mut pause_fut = std::pin::pin!(session.pause());
    assert!(matches!(pause_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    let mut resume_fut = std::pin::pin!(session.resume());
    assert!(matches!(resume_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert!(matches!(
        pause_fut.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));

    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(resume_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        resume_fut.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    let mut paused_again = std::pin::pin!(session.pause());
    assert!(matches!(paused_again.as_mut().poll(&mut cx), Poll::Pending));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        paused_again.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);

    let mut superseded_resume = std::pin::pin!(session.resume());
    assert!(matches!(
        superseded_resume.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    let mut overriding_pause = std::pin::pin!(session.pause());
    assert!(matches!(
        overriding_pause.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert!(matches!(
        superseded_resume.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));

    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        overriding_pause.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        overriding_pause.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    fake.set_defer_pause_changes(false);
    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    fake.set_defer_pause_changes(true);

    let mut second_pause = std::pin::pin!(session.pause());
    assert!(matches!(second_pause.as_mut().poll(&mut cx), Poll::Pending));
    block_on_ready(session.stop()).unwrap();
    assert!(matches!(
        second_pause.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    fake.set_defer_pause_changes(false);
    block_on_ready(session.start()).unwrap();
    fake.set_defer_pause_changes(true);
    let mut pause_before_close = std::pin::pin!(session.pause());
    assert!(matches!(
        pause_before_close.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    block_on_ready(session.close());
    assert!(matches!(
        pause_before_close.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert_eq!(session.state(), CameraSessionState::Closed);
    assert!(fake.active_captures().is_empty());

    assert_eq!(
        *states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Paused),
            (CameraSessionState::Paused, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Idle),
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Closed),
        ]
    );
}

#[test]
fn interruption_during_deferred_pause_or_resume_reconciles_to_committed_state() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });
    let pixels = [41u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    block_on_ready(session.start()).unwrap();
    fake.set_defer_pause_changes(true);

    let mut pause_fut = std::pin::pin!(session.pause());
    assert!(matches!(pause_fut.as_mut().poll(&mut cx), Poll::Pending));
    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);
    assert!(matches!(
        pause_fut.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(fake.active_captures()[0].paused);

    fake.set_defer_pause_changes(false);
    fake.end_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    block_on_ready(session.pause()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);

    fake.set_defer_pause_changes(true);
    let mut resume_fut = std::pin::pin!(session.resume());
    assert!(matches!(resume_fut.as_mut().poll(&mut cx), Poll::Pending));
    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);
    assert!(matches!(
        resume_fut.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(!fake.active_captures()[0].paused);

    fake.set_defer_pause_changes(false);
    fake.end_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 2);

    block_on_ready(session.close());
}

#[test]
fn switch_device_during_deferred_pause_supersedes_pause_and_opens_running() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });
    let pixels = [53u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    fake.set_defer_pause_changes(true);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut pause_fut = std::pin::pin!(session.pause());
    assert!(matches!(pause_fut.as_mut().poll(&mut cx), Poll::Pending));

    fake.set_defer_pause_changes(false);
    block_on_ready(session.switch_device("fake-front")).unwrap();
    assert!(matches!(
        pause_fut.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert!(fake.complete_next_pause_change(Ok(())));

    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "fake-front");
    assert!(!captures[0].paused);
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    block_on_ready(session.close());
}

#[test]
fn ownership_reopens_after_release_and_keeps_ebusy_while_active_across_lifecycles() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let assert_busy = |device_id: &str| {
        let competitor = CameraSession::new(CameraSessionConfig::new().with_device_id(device_id));
        let err = block_on_ready(competitor.start()).unwrap_err();
        assert_eq!(err.kind(), CameraErrorKind::Busy);
        assert_eq!(err.code(), EBUSY);
        block_on_ready(competitor.close());
    };
    let assert_reopens = |device_id: &str| {
        let competitor = CameraSession::new(CameraSessionConfig::new().with_device_id(device_id));
        block_on_ready(competitor.start()).unwrap();
        block_on_ready(competitor.stop()).unwrap();
        block_on_ready(competitor.close());
    };

    let owner = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(owner.start()).unwrap();
    assert_busy("fake-back");
    block_on_ready(owner.stop()).unwrap();
    assert_reopens("fake-back");

    block_on_ready(owner.start()).unwrap();
    block_on_ready(owner.switch_device("fake-front")).unwrap();
    assert_reopens("fake-back");
    assert_busy("fake-front");
    block_on_ready(owner.close());
    assert_reopens("fake-front");

    let dropped = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(dropped.start()).unwrap();
    assert_busy("fake-back");
    drop(dropped);
    assert!(fake.active_captures().is_empty());
    assert_reopens("fake-back");

    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "transient open failure",
    )));
    let failed = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    assert_eq!(block_on_ready(failed.start()).unwrap_err().code(), EIO);
    fake.set_start_error(None);
    assert_reopens("fake-back");

    fake.set_defer_starts(true);
    abandon_pending_start(&failed);
    fake.set_defer_starts(false);
    assert_reopens("fake-back");
    assert!(fake.complete_next_start());
    assert_reopens("fake-back");

    block_on_ready(failed.close());
}

#[test]
fn late_attempt_cannot_release_successor_lease_or_publish_frames() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_cb = delivered.clone();
    let _frame_sub = session.on_frame(move |_| {
        delivered_cb.fetch_add(1, Ordering::Relaxed);
    });
    let pixels = [45u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    fake.set_defer_starts(true);
    let mut stale_start = Box::pin(session.start());
    assert!(matches!(stale_start.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_start_count(), 1);

    fake.set_defer_starts(false);
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(fake.complete_next_start());
    assert_eq!(fake.active_captures().len(), 2);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);

    assert!(matches!(
        stale_start.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    drop(stale_start);
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-back");

    let back_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    assert_eq!(
        block_on_ready(back_competitor.start()).unwrap_err().code(),
        EBUSY
    );
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 2);

    fake.set_defer_starts(true);
    let mut stale_switch = Box::pin(session.switch_device("fake-front"));
    assert!(matches!(stale_switch.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_start_count(), 1);

    fake.set_defer_starts(false);
    block_on_ready(session.switch_device("fake-front")).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );

    assert!(fake.complete_next_start());
    assert_eq!(fake.active_captures().len(), 2);
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 3);

    assert!(matches!(
        stale_switch.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    drop(stale_switch);
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "fake-front");

    let front_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    assert_eq!(
        block_on_ready(front_competitor.start()).unwrap_err().code(),
        EBUSY
    );
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(delivered.load(Ordering::Relaxed), 4);

    block_on_ready(back_competitor.close());
    block_on_ready(front_competitor.close());
    block_on_ready(session.close());
}

#[component]
fn BackgroundWatchProbe() -> impl IntoElement {
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_pause_in_background(true),
    );
    let state = signal(SharedString::from("Idle"));
    let last_error = signal(SharedString::from("none"));
    let _state_sub = stored(Some(session.on_state(move |ev| {
        state.set(SharedString::from(format!("{:?}", ev.state)));
    })));
    let _err_sub = stored(Some(session.on_error(move |ev| {
        last_error.set(SharedString::from(ev.code));
    })));
    let start_session = session.clone();
    let _keep = stored(session);
    spawn(async move {
        let _ = start_session.start().await;
    });
    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            view()
                .child(text(move || format!("state:{}", state.get())))
                .child(text(move || format!("err:{}", last_error.get())))
        })
}

#[test]
fn background_interrupted_session_releases_hardware_while_preserving_hotplug_watch()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<BackgroundWatchProbe>())
    })
    .map_err(|error| error.to_string())?;
    app.wait_for("text:state:Running")?;

    let _guard = fake.enter();
    let competitor = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    assert_eq!(
        block_on_ready(competitor.start()).unwrap_err().code(),
        EBUSY
    );

    app.set_environment("background", |env| env.lifecycle = Lifecycle::Background)?;
    app.wait_for("text:state:Interrupted")?;
    assert!(fake.active_captures().is_empty());

    block_on_ready(competitor.start()).unwrap();
    block_on_ready(competitor.stop()).unwrap();
    block_on_ready(competitor.close());

    assert!(fake.unplug_device("fake-back"));
    app.wait_for("text:state:Idle")?;
    app.wait_for(&format!("text:err:{ENOENT}"))?;
    Ok(())
}

#[test]
fn cancelling_interrupted_recovery_releases_staged_lease_and_returns_to_idle() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_pause_in_background(true),
    );
    block_on_ready(session.start()).unwrap();
    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);

    block_on_ready(session.switch_device("fake-front")).unwrap();
    fake.set_defer_starts(true);
    fake.end_interruption(InterruptionReason::System);
    assert_eq!(session.state(), CameraSessionState::Interrupted);
    assert_eq!(fake.pending_start_count(), 1);

    let mut cx = Context::from_waker(Waker::noop());
    let mut recovery = Box::pin(session.switch_device("fake-back"));
    assert!(matches!(recovery.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(session.state(), CameraSessionState::Interrupted);
    assert_eq!(fake.pending_start_count(), 2);
    drop(recovery);
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    fake.set_defer_starts(false);
    let front_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    block_on_ready(front_competitor.start()).unwrap();
    block_on_ready(front_competitor.stop()).unwrap();
    block_on_ready(front_competitor.close());

    let back_competitor =
        CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(back_competitor.start()).unwrap();
    block_on_ready(back_competitor.stop()).unwrap();
    block_on_ready(back_competitor.close());

    assert!(fake.complete_next_start());
    assert!(fake.complete_next_start());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while !fake.active_captures().is_empty() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(fake.active_captures().is_empty());

    block_on_ready(session.close());
}

#[test]
fn controls_event_counts_and_snapshots_across_pause_resume_configure_switch_hotplug_and_stop() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let controls: Rc<RefCell<Vec<CameraControlsEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let controls_sink = controls.clone();
    let _sub = session.on_controls(move |ev| controls_sink.borrow_mut().push(ev));

    block_on_ready(session.start()).unwrap();
    assert_eq!(controls.borrow().len(), 0);
    block_on_ready(session.stop()).unwrap();
    assert_eq!(controls.borrow().len(), 0);

    let tele_device = CameraDevice::new("tele-cam", "Tele", CameraFacing::Back, Lens::Telephoto)
        .with_zoom_range(2.0, 10.0)
        .with_torch(true)
        .with_torch_level(true)
        .with_focus_point(true)
        .with_exposure_point(true)
        .with_exposure_bias_range(Some(ExposureBiasRange::new(-3.0, 3.0)))
        .with_stabilization(true)
        .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)]);
    let limited_device =
        CameraDevice::new("limited-cam", "Limited", CameraFacing::Front, Lens::Wide)
            .with_zoom_range(1.0, 4.0)
            .with_torch(false)
            .with_torch_level(false)
            .with_focus_point(false)
            .with_exposure_point(true)
            .with_exposure_bias_range(Some(ExposureBiasRange::new(-1.0, 1.0)))
            .with_stabilization(false)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
    let minimal_device =
        CameraDevice::new("minimal-cam", "Minimal", CameraFacing::Front, Lens::Wide)
            .with_zoom_range(1.0, 2.0)
            .with_torch(false)
            .with_torch_level(false)
            .with_focus_point(false)
            .with_exposure_point(false)
            .with_exposure_bias_range(None)
            .with_stabilization(false)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
    fake.plug_device(tele_device);
    fake.plug_device(limited_device);
    fake.plug_device(minimal_device);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("tele-cam")
                .with_stabilization(StabilizationMode::Cinematic),
        ),
    )
    .unwrap();
    block_on_ready(session.start()).unwrap();
    assert_eq!(controls.borrow().len(), 1);
    assert_eq!(session.zoom(), 2.0);
    assert_eq!(session.stabilization(), StabilizationMode::Cinematic);
    assert_eq!(fake.active_captures()[0].zoom, 2.0);
    assert_eq!(
        fake.active_captures()[0].stabilization,
        StabilizationMode::Cinematic
    );

    assert_eq!(block_on_ready(session.set_zoom(6.0)).unwrap(), 6.0);
    assert_eq!(block_on_ready(session.set_torch_level(0.5)).unwrap(), 0.5);
    assert_eq!(block_on_ready(session.set_exposure_bias(2.5)).unwrap(), 2.5);
    block_on_ready(session.focus_at(0.2, 0.8)).unwrap();
    block_on_ready(session.set_focus_mode(FocusMode::Locked)).unwrap();
    block_on_ready(session.expose_at(0.3, 0.7)).unwrap();
    block_on_ready(session.set_exposure_mode(ExposureMode::Locked)).unwrap();
    assert_eq!(controls.borrow().len(), 8);

    block_on_ready(session.pause()).unwrap();
    assert_eq!(controls.borrow().len(), 8);
    assert_eq!(session.zoom(), 6.0);
    assert_eq!(session.torch(), TorchMode::On);
    assert_eq!(session.torch_level(), 0.5);
    assert_eq!(session.exposure_bias(), 2.5);
    assert_eq!(session.stabilization(), StabilizationMode::Cinematic);

    assert_eq!(block_on_ready(session.set_zoom(7.0)).unwrap(), 7.0);
    assert_eq!(controls.borrow().len(), 9);
    block_on_ready(session.resume()).unwrap();
    assert_eq!(controls.borrow().len(), 9);
    assert_eq!(session.zoom(), 7.0);
    assert_eq!(fake.active_captures()[0].zoom, 7.0);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("tele-cam")
                .with_stabilization(StabilizationMode::Cinematic),
        ),
    )
    .unwrap();
    assert_eq!(controls.borrow().len(), 9);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("tele-cam")
                .with_stabilization(StabilizationMode::Standard),
        ),
    )
    .unwrap();
    assert_eq!(controls.borrow().len(), 10);
    assert_eq!(session.stabilization(), StabilizationMode::Standard);
    assert_eq!(
        fake.active_captures()[0].stabilization,
        StabilizationMode::Standard
    );

    block_on_ready(session.switch_device("limited-cam")).unwrap();
    assert_eq!(controls.borrow().len(), 11);
    assert_eq!(session.zoom(), 4.0);
    assert_eq!(session.torch(), TorchMode::Off);
    assert_eq!(session.torch_level(), 0.0);
    assert_eq!(session.exposure_bias(), 1.0);
    assert_eq!(session.focus_point(), None);
    assert_eq!(session.focus_mode(), FocusMode::Locked);
    assert_eq!(
        session.exposure_point(),
        Some(NormalizedPoint::new(0.3, 0.7))
    );
    assert_eq!(session.exposure_mode(), ExposureMode::Locked);
    assert_eq!(session.stabilization(), StabilizationMode::Off);
    assert_eq!(fake.active_captures()[0].zoom, 4.0);
    assert_eq!(fake.active_captures()[0].exposure_bias, 1.0);
    assert_eq!(
        fake.active_captures()[0].stabilization,
        StabilizationMode::Off
    );

    block_on_ready(session.switch_device("limited-cam")).unwrap();
    assert_eq!(controls.borrow().len(), 11);

    let same_caps_rename = CameraDevice::new(
        "limited-cam",
        "Limited Renamed",
        CameraFacing::Front,
        Lens::Wide,
    )
    .with_zoom_range(1.0, 4.0)
    .with_torch(false)
    .with_torch_level(false)
    .with_focus_point(false)
    .with_exposure_point(true)
    .with_exposure_bias_range(Some(ExposureBiasRange::new(-1.0, 1.0)))
    .with_stabilization(false)
    .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
    fake.plug_device(same_caps_rename);
    assert_eq!(controls.borrow().len(), 11);

    let reduced_limited = CameraDevice::new(
        "limited-cam",
        "Limited Reduced",
        CameraFacing::Front,
        Lens::Wide,
    )
    .with_zoom_range(1.0, 2.0)
    .with_torch(false)
    .with_torch_level(false)
    .with_focus_point(false)
    .with_exposure_point(false)
    .with_exposure_bias_range(None)
    .with_stabilization(false)
    .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]);
    fake.plug_device(reduced_limited);
    assert_eq!(controls.borrow().len(), 12);
    assert_eq!(session.zoom(), 2.0);
    assert_eq!(session.exposure_bias(), 0.0);
    assert_eq!(session.exposure_point(), None);

    block_on_ready(session.switch_device("minimal-cam")).unwrap();
    assert_eq!(controls.borrow().len(), 12);

    block_on_ready(session.stop()).unwrap();
    assert_eq!(controls.borrow().len(), 13);
    let reset = *controls.borrow().last().unwrap();
    assert_eq!(reset.zoom, 1.0);
    assert_eq!(reset.torch, TorchMode::Off);
    assert_eq!(reset.torch_level, 0.0);
    assert_eq!(reset.exposure_bias, 0.0);
    assert_eq!(reset.focus_mode, FocusMode::ContinuousAuto);
    assert_eq!(reset.exposure_mode, ExposureMode::ContinuousAuto);
    assert_eq!(reset.focus_point, None);
    assert_eq!(reset.exposure_point, None);
    assert_eq!(reset.stabilization, StabilizationMode::Off);

    block_on_ready(session.stop()).unwrap();
    assert_eq!(controls.borrow().len(), 13);

    block_on_ready(session.close());
}

#[test]
fn reentrant_direct_callbacks_read_snapshots_and_unsubscribe_without_deadlock() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let all_tags = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let state_log = Rc::new(RefCell::new(
        Vec::<(CameraSessionState, CameraSessionState)>::new(),
    ));
    let interrupted_log = Rc::new(RefCell::new(Vec::<(bool, InterruptionReason)>::new()));
    let error_log = Rc::new(RefCell::new(Vec::<CameraErrorKind>::new()));

    let _all_sub = session.on_event({
        let all_tags = all_tags.clone();
        move |event| {
            let tag = match event {
                CameraSessionEvent::State(_) => "state",
                CameraSessionEvent::Interrupted(_) => "interrupted",
                CameraSessionEvent::Controls(_) => "controls",
                CameraSessionEvent::Error(_) => "error",
                other => panic!("unexpected session event: {other:?}"),
            };
            all_tags.borrow_mut().push(tag);
        }
    });
    let _state_sub = session.on_state({
        let state_log = state_log.clone();
        move |ev| state_log.borrow_mut().push((ev.previous, ev.state))
    });
    let _int_sub = session.on_interrupted({
        let interrupted_log = interrupted_log.clone();
        move |ev| {
            interrupted_log
                .borrow_mut()
                .push((ev.interrupted, ev.reason))
        }
    });
    let _err_sub = session.on_error({
        let error_log = error_log.clone();
        move |ev| error_log.borrow_mut().push(ev.kind)
    });

    block_on_ready(session.start()).unwrap();
    assert_eq!(block_on_ready(session.set_zoom(2.0)).unwrap(), 2.0);

    let self_sub: Rc<RefCell<Option<CameraSubscription>>> = Rc::new(RefCell::new(None));
    let sibling_sub: Rc<RefCell<Option<CameraSubscription>>> = Rc::new(RefCell::new(None));
    let captured_snapshot = Rc::new(RefCell::new(None));
    let self_hits = Rc::new(RefCell::new(0usize));
    let sibling_hits = Rc::new(RefCell::new(0usize));

    *self_sub.borrow_mut() = Some(session.on_state({
        let session = session.clone();
        let self_sub = self_sub.clone();
        let sibling_sub = sibling_sub.clone();
        let captured_snapshot = captured_snapshot.clone();
        let self_hits = self_hits.clone();
        move |ev| {
            *self_hits.borrow_mut() += 1;
            *captured_snapshot.borrow_mut() = Some((
                ev.state,
                session.state(),
                session.device().map(|d| d.id),
                session.format().map(|f| (f.width, f.height)),
                session.zoom(),
                session.torch(),
            ));
            drop(self_sub.borrow_mut().take());
            drop(sibling_sub.borrow_mut().take());
        }
    }));
    *sibling_sub.borrow_mut() = Some(session.on_state({
        let sibling_hits = sibling_hits.clone();
        move |_| *sibling_hits.borrow_mut() += 1
    }));

    fake.inject_interruption(InterruptionReason::System);
    assert_eq!(*self_hits.borrow(), 1);
    assert_eq!(*sibling_hits.borrow(), 0);
    assert_eq!(
        *captured_snapshot.borrow(),
        Some((
            CameraSessionState::Interrupted,
            CameraSessionState::Interrupted,
            Some("fake-back".to_owned()),
            Some((1920, 1080)),
            2.0,
            TorchMode::Off,
        ))
    );

    fake.end_interruption(InterruptionReason::System);
    assert!(fake.unplug_device("fake-back"));
    assert_eq!(*self_hits.borrow(), 1);
    assert_eq!(*sibling_hits.borrow(), 0);
    assert_eq!(
        *all_tags.borrow(),
        vec![
            "state",
            "state",
            "controls",
            "state",
            "interrupted",
            "state",
            "interrupted",
            "state",
            "controls",
            "error",
        ]
    );
    assert_eq!(
        *interrupted_log.borrow(),
        vec![
            (true, InterruptionReason::System),
            (false, InterruptionReason::System),
        ]
    );
    assert_eq!(*error_log.borrow(), vec![CameraErrorKind::DeviceNotFound]);
    assert_eq!(state_log.borrow().len(), 5);

    block_on_ready(session.close());
}

#[test]
fn engine_thread_callbacks_filter_read_snapshots_and_unsubscribe_reentrantly() -> Result<(), String>
{
    #[component]
    fn EngineEventsProbe() -> impl IntoElement {
        let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
        let all_log = signal(SharedString::from(""));
        let controls_hits = signal(0usize);
        let sibling_hits = signal(0usize);
        let callback_snap = signal(SharedString::from("none"));
        let self_sub: Rc<RefCell<Option<CameraSubscription>>> = Rc::new(RefCell::new(None));
        let sibling_sub: Rc<RefCell<Option<CameraSubscription>>> = Rc::new(RefCell::new(None));

        let _all_sub = stored(Some(session.on_event(move |event| {
            let tag = match event {
                CameraSessionEvent::State(ev) => format!("s:{:?}->{:?}", ev.previous, ev.state),
                CameraSessionEvent::Interrupted(ev) => {
                    format!("i:{}:{:?}", ev.interrupted, ev.reason)
                }
                CameraSessionEvent::Controls(ev) => format!("c:{}", ev.zoom),
                CameraSessionEvent::Error(ev) => format!("e:{:?}", ev.kind),
                other => panic!("unexpected session event: {other:?}"),
            };
            all_log.update(|log| {
                if log.is_empty() {
                    *log = SharedString::from(tag);
                } else {
                    *log = SharedString::from(format!("{log},{tag}"));
                }
            });
        })));

        *self_sub.borrow_mut() = Some(session.on_controls({
            let session = session.clone();
            let self_sub = self_sub.clone();
            let sibling_sub = sibling_sub.clone();
            move |ev| {
                controls_hits.update(|n| *n += 1);
                if ev.zoom == 3.0 {
                    callback_snap.set(SharedString::from(format!(
                        "{:?}:{}",
                        session.state(),
                        session.zoom()
                    )));
                    drop(self_sub.borrow_mut().take());
                    drop(sibling_sub.borrow_mut().take());
                }
            }
        }));
        *sibling_sub.borrow_mut() = Some(session.on_controls(move |_| {
            sibling_hits.update(|n| *n += 1);
        }));

        let _keep_self = stored(self_sub);
        let _keep_sibling = stored(sibling_sub);
        let start_session = session.clone();
        let zoom3_session = session.clone();
        let zoom5_session = session.clone();
        let _keep_session = stored(session);

        nsh_core::element::desktop::window()
            .id("main")
            .content(move || {
                let start_session = start_session.clone();
                let zoom3_session = zoom3_session.clone();
                let zoom5_session = zoom5_session.clone();
                view()
                    .flex_1()
                    .child(text(move || format!("all:{}", all_log.get())))
                    .child(text(move || {
                        format!(
                            "hits:{};sib:{};snap:{}",
                            controls_hits.get(),
                            sibling_hits.get(),
                            callback_snap.get()
                        )
                    }))
                    .child(
                        view()
                            .test_id("start")
                            .on_press(move || {
                                let session = start_session.clone();
                                spawn(async move {
                                    let _ = session.start().await;
                                });
                            })
                            .child(text("Start")),
                    )
                    .child(
                        view()
                            .test_id("zoom3")
                            .on_press(move || {
                                let session = zoom3_session.clone();
                                spawn(async move {
                                    let _ = session.set_zoom(3.0).await;
                                });
                            })
                            .child(text("Zoom3")),
                    )
                    .child(
                        view()
                            .test_id("zoom5")
                            .on_press(move || {
                                let session = zoom5_session.clone();
                                spawn(async move {
                                    let _ = session.set_zoom(5.0).await;
                                });
                            })
                            .child(text("Zoom5")),
                    )
            })
    }

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let mut app = Headless::start(EngineConfig {
        environment: Environment {
            os: Os::Linux,
            idiom: Idiom::Desktop,
            window: Size::new(Points(800.0), Points(600.0)),
            ..Environment::default()
        },
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<EngineEventsProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:hits:0;sib:0;snap:none")?;
    app.press("id:start")?;
    app.wait_for("text:all:s:Idle->Starting,s:Starting->Running")?;

    app.press("id:zoom3")?;
    app.wait_for("text:hits:1;sib:0;snap:Running:3")?;

    app.press("id:zoom5")?;
    app.wait_for("text:all:s:Idle->Starting,s:Starting->Running,c:3,c:5")?;
    app.wait_for("text:hits:1;sib:0;snap:Running:3")?;

    fake.inject_interruption(InterruptionReason::System);
    app.wait_for(
        "text:all:s:Idle->Starting,s:Starting->Running,c:3,c:5,s:Running->Interrupted,i:true:System",
    )?;
    fake.end_interruption(InterruptionReason::System);
    assert!(fake.unplug_device("fake-back"));
    app.wait_for(
        "text:all:s:Idle->Starting,s:Starting->Running,c:3,c:5,s:Running->Interrupted,i:true:System,s:Interrupted->Running,i:false:System,s:Running->Idle,c:1,e:DeviceNotFound",
    )?;
    app.wait_for("text:hits:1;sib:0;snap:Running:3")?;

    Ok(())
}

#[test]
fn borrowed_frame_delivery_stays_separate_from_session_events() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let event_count = Rc::new(RefCell::new(0usize));
    let event_sub = session.on_event({
        let event_count = event_count.clone();
        move |_| *event_count.borrow_mut() += 1
    });
    let frame_count = Arc::new(AtomicUsize::new(0));
    let _frame_sub = session.on_frame({
        let frame_count = frame_count.clone();
        move |_| {
            frame_count.fetch_add(1, Ordering::Relaxed);
        }
    });

    block_on_ready(session.start()).unwrap();
    let events_after_start = *event_count.borrow();
    let pixels = [7u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(frame_count.load(Ordering::Relaxed), 3);
    assert_eq!(*event_count.borrow(), events_after_start);

    drop(event_sub);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(frame_count.load(Ordering::Relaxed), 5);

    block_on_ready(session.close());
}

struct LifecycleProbe {
    states: Rc<RefCell<Vec<(CameraSessionState, CameraSessionState)>>>,
    errors: Rc<RefCell<Vec<CameraErrorKind>>>,
    delivered: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    _state_sub: CameraSubscription,
    _err_sub: CameraSubscription,
    _frame_sub: nsh_camera_kit::FrameSubscription,
}

impl LifecycleProbe {
    fn attach(session: &CameraSession) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let states = Rc::new(RefCell::new(Vec::new()));
        let state_sink = states.clone();
        let state_sub = session.on_state(move |ev| {
            state_sink.borrow_mut().push((ev.previous, ev.state));
        });
        let errors = Rc::new(RefCell::new(Vec::new()));
        let error_sink = errors.clone();
        let err_sub = session.on_error(move |ev| error_sink.borrow_mut().push(ev.kind));
        let delivered = Arc::new(AtomicUsize::new(0));
        let delivered_cb = delivered.clone();
        let frame_sub = session.on_frame(move |_| {
            delivered_cb.fetch_add(1, Ordering::Relaxed);
        });
        Self {
            states,
            errors,
            delivered,
            _state_sub: state_sub,
            _err_sub: err_sub,
            _frame_sub: frame_sub,
        }
    }

    fn delivered(&self) -> usize {
        self.delivered.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[test]
fn ordinary_lifecycle_repeated_calls_failed_start_recovery_and_terminal_closed() {
    let fake = FakeCamera::new();
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let probe = LifecycleProbe::attach(&session);
    let pixels = [19u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    assert_eq!(block_on_ready(session.pause()).unwrap_err().code(), EIO);
    assert_eq!(block_on_ready(session.resume()).unwrap_err().code(), EIO);
    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(probe.states.borrow().is_empty());

    let auth_err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(auth_err.kind(), CameraErrorKind::NotDetermined);
    assert_eq!(auth_err.code(), EACCES);
    assert_eq!(fake.authorization_request_count(), 0);
    assert_eq!(session.state(), CameraSessionState::Idle);

    fake.set_authorization(Authorization::Granted);
    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "transient start failure",
    )));
    let start_err = block_on_ready(session.start()).unwrap_err();
    assert_eq!(start_err.kind(), CameraErrorKind::Io);
    assert_eq!(start_err.code(), EIO);
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(session.device(), None);
    assert_eq!(session.format(), None);
    assert!(fake.active_captures().is_empty());

    fake.set_start_error(None);
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 1);

    block_on_ready(session.start()).unwrap();
    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 2);

    block_on_ready(session.pause()).unwrap();
    block_on_ready(session.pause()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(fake.active_captures().len(), 1);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(probe.delivered(), 2);

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.capture_start_count(), 1);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 3);

    block_on_ready(session.stop()).unwrap();
    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(session.device(), None);
    assert_eq!(session.format(), None);
    assert!(fake.active_captures().is_empty());
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    block_on_ready(session.close());
    block_on_ready(session.close());
    assert_eq!(session.state(), CameraSessionState::Closed);

    let states_at_close = probe.states.borrow().len();
    let errors_at_close = probe.errors.borrow().len();
    assert_eq!(block_on_ready(session.start()).unwrap_err().code(), EIO);
    assert_eq!(block_on_ready(session.stop()).unwrap_err().code(), EIO);
    assert_eq!(block_on_ready(session.pause()).unwrap_err().code(), EIO);
    assert_eq!(block_on_ready(session.resume()).unwrap_err().code(), EIO);
    assert_eq!(
        block_on_ready(session.configure(CameraSessionConfig::new()))
            .unwrap_err()
            .code(),
        EIO
    );
    assert_eq!(
        block_on_ready(session.switch_device("fake-front"))
            .unwrap_err()
            .code(),
        EIO
    );
    assert_eq!(session.state(), CameraSessionState::Closed);
    assert_eq!(probe.states.borrow().len(), states_at_close);
    assert_eq!(probe.errors.borrow().len(), errors_at_close);
    assert_eq!(
        *probe.states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Idle),
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Idle),
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Paused),
            (CameraSessionState::Paused, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Idle),
            (CameraSessionState::Idle, CameraSessionState::Closed),
        ]
    );
    assert_eq!(
        *probe.errors.borrow(),
        vec![CameraErrorKind::NotDetermined, CameraErrorKind::Io]
    );
}

#[test]
fn deferred_starts_with_cancellation_stop_close_supersession_and_retry() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let probe = LifecycleProbe::attach(&session);
    let pixels = [27u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    fake.set_defer_starts(true);
    let mut start_for_stop = std::pin::pin!(session.start());
    assert!(matches!(
        start_for_stop.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert_eq!(session.state(), CameraSessionState::Starting);
    assert_eq!(block_on_ready(session.pause()).unwrap_err().code(), EIO);
    assert_eq!(block_on_ready(session.resume()).unwrap_err().code(), EIO);
    assert_eq!(session.state(), CameraSessionState::Starting);

    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Idle);
    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "stale error after stop",
    )));
    assert!(fake.complete_next_start());
    assert!(matches!(
        start_for_stop.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(probe.errors.borrow().is_empty());
    assert!(fake.active_captures().is_empty());
    fake.set_start_error(None);

    let mut failed_deferred = std::pin::pin!(session.start());
    assert!(matches!(
        failed_deferred.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Io,
        "deferred open failed",
    )));
    assert!(fake.complete_next_start());
    assert_eq!(
        match failed_deferred.as_mut().poll(&mut cx) {
            Poll::Ready(Err(err)) => err.code(),
            other => panic!("expected deferred start error, got {other:?}"),
        },
        EIO
    );
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(probe.errors.borrow().len(), 1);
    fake.set_start_error(None);

    let mut first_overlap = std::pin::pin!(session.start());
    assert!(matches!(
        first_overlap.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    let mut second_overlap = Box::pin(session.start());
    assert!(matches!(
        second_overlap.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert_eq!(fake.pending_start_count(), 2);
    drop(second_overlap);
    assert_eq!(session.state(), CameraSessionState::Idle);

    assert!(fake.complete_next_start());
    assert!(matches!(
        first_overlap.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert!(fake.complete_next_start());
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.active_captures().is_empty());

    let mut stale_before_win = std::pin::pin!(session.start());
    assert!(matches!(
        stale_before_win.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    fake.set_defer_starts(false);
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 1);

    assert!(fake.complete_next_start());
    assert!(matches!(
        stale_before_win.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 2);
    block_on_ready(session.stop()).unwrap();

    fake.set_defer_starts(true);
    let mut start_before_close = std::pin::pin!(session.start());
    assert!(matches!(
        start_before_close.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    block_on_ready(session.close());
    assert_eq!(session.state(), CameraSessionState::Closed);
    let states_at_close = probe.states.borrow().len();
    let errors_at_close = probe.errors.borrow().len();

    assert!(fake.complete_next_start());
    assert!(matches!(
        start_before_close.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(session.state(), CameraSessionState::Closed);
    assert!(fake.active_captures().is_empty());
    assert_eq!(probe.states.borrow().len(), states_at_close);
    assert_eq!(probe.errors.borrow().len(), errors_at_close);
}

#[test]
fn deferred_pause_and_resume_with_coalescing_failure_cancellation_stop_close_and_retry() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let probe = LifecycleProbe::attach(&session);
    let pixels = [39u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    block_on_ready(session.start()).unwrap();
    fake.set_defer_pause_changes(true);

    let mut pause_a = std::pin::pin!(session.pause());
    let mut pause_b = std::pin::pin!(session.pause());
    assert!(matches!(pause_a.as_mut().poll(&mut cx), Poll::Pending));
    assert!(matches!(pause_b.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_pause_change_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        pause_a.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(matches!(
        pause_b.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    let mut failed_resume = std::pin::pin!(session.resume());
    assert!(matches!(
        failed_resume.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert!(
        fake.complete_next_pause_change(Err(CameraError::new(
            CameraErrorKind::Io,
            "resume failed",
        )))
    );
    assert!(matches!(
        failed_resume.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(probe.errors.borrow().len(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    let mut retry_resume = std::pin::pin!(session.resume());
    assert!(matches!(retry_resume.as_mut().poll(&mut cx), Poll::Pending));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        retry_resume.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 1);

    let mut failed_pause = std::pin::pin!(session.pause());
    assert!(matches!(failed_pause.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert!(
        fake.complete_next_pause_change(Err(
            CameraError::new(CameraErrorKind::Io, "pause failed",)
        ))
    );
    assert!(matches!(
        failed_pause.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(probe.errors.borrow().len(), 2);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 2);

    let mut pause_ok = std::pin::pin!(session.pause());
    assert!(matches!(pause_ok.as_mut().poll(&mut cx), Poll::Pending));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        pause_ok.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);

    let mut cancelled_resume_for_pause = Box::pin(session.resume());
    assert!(matches!(
        cancelled_resume_for_pause.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    drop(cancelled_resume_for_pause);
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(!fake.active_captures()[0].paused);

    let mut reconcile_pause = std::pin::pin!(session.pause());
    assert!(matches!(
        reconcile_pause.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(matches!(
        reconcile_pause.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    let mut cancelled_resume_for_resume = Box::pin(session.resume());
    assert!(matches!(
        cancelled_resume_for_resume.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    drop(cancelled_resume_for_resume);
    assert!(fake.complete_next_pause_change(Ok(())));
    let mut finish_resume = std::pin::pin!(session.resume());
    assert!(matches!(
        finish_resume.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Running);
    assert!(!fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 3);

    let mut pause_before_stop = Box::pin(session.pause());
    assert!(matches!(
        pause_before_stop.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    drop(pause_before_stop);
    block_on_ready(session.stop()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert!(fake.complete_next_pause_change(Ok(())));
    assert!(fake.active_captures().is_empty());

    fake.set_defer_pause_changes(false);
    block_on_ready(session.start()).unwrap();
    block_on_ready(session.pause()).unwrap();
    fake.set_defer_pause_changes(true);
    let mut cancelled_resume_before_close = Box::pin(session.resume());
    assert!(matches!(
        cancelled_resume_before_close.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    drop(cancelled_resume_before_close);
    block_on_ready(session.close());
    assert_eq!(session.state(), CameraSessionState::Closed);
    let states_at_close = probe.states.borrow().len();
    assert!(fake.complete_next_pause_change(Ok(())));
    assert_eq!(session.state(), CameraSessionState::Closed);
    assert!(fake.active_captures().is_empty());
    assert_eq!(probe.states.borrow().len(), states_at_close);
    assert_eq!(
        *probe.states.borrow(),
        vec![
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Paused),
            (CameraSessionState::Paused, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Paused),
            (CameraSessionState::Paused, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Idle),
            (CameraSessionState::Idle, CameraSessionState::Starting),
            (CameraSessionState::Starting, CameraSessionState::Running),
            (CameraSessionState::Running, CameraSessionState::Paused),
            (CameraSessionState::Paused, CameraSessionState::Closed),
        ]
    );
}

#[test]
fn overlapping_switches_preserve_agreed_pause_target_and_settle_every_waiter_once() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let usb_format = CameraFormat::new(640, 480, 15.0, 30.0);
    fake.plug_device(
        CameraDevice::new("usb-cam", "USB Cam", CameraFacing::External, Lens::External)
            .with_formats(vec![usb_format]),
    );
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let probe = LifecycleProbe::attach(&session);
    let pixels = [61u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 1);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    fake.set_defer_starts(true);
    let mut first_switch = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(first_switch.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_start_count(), 1);

    let mut pause_a = std::pin::pin!(session.pause());
    let mut pause_b = std::pin::pin!(session.pause());
    assert!(matches!(pause_a.as_mut().poll(&mut cx), Poll::Pending));
    assert!(matches!(pause_b.as_mut().poll(&mut cx), Poll::Pending));

    let mut second_switch = std::pin::pin!(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("usb-cam")
                .with_format(usb_format),
        ),
    );
    assert!(matches!(
        second_switch.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    assert_eq!(fake.pending_start_count(), 2);

    assert!(matches!(pause_a.as_mut().poll(&mut cx), Poll::Pending));
    assert!(matches!(pause_b.as_mut().poll(&mut cx), Poll::Pending));

    assert!(fake.complete_next_start());
    let first_result = match first_switch.as_mut().poll(&mut cx) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("superseded first switch should resolve once its start completes"),
    };
    assert_eq!(first_result.unwrap_err().code(), EIO);
    assert_eq!(fake.push_frame("fake-front", &frame), 0);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert!(matches!(pause_a.as_mut().poll(&mut cx), Poll::Pending));
    assert!(matches!(pause_b.as_mut().poll(&mut cx), Poll::Pending));

    assert!(fake.complete_next_start());
    assert!(matches!(
        second_switch.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(matches!(
        pause_a.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(matches!(
        pause_b.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));

    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("usb-cam")
    );
    assert_eq!(session.format(), Some(usb_format));
    let captures = fake.active_captures();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].device_id, "usb-cam");
    assert_eq!(captures[0].format, usb_format);
    assert!(captures[0].paused);
    assert_eq!(fake.push_frame("usb-cam", &frame), 0);
    assert_eq!(fake.push_frame("fake-front", &frame), 0);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(probe.delivered(), 1);

    fake.set_defer_starts(false);
    for released_id in ["fake-back", "fake-front"] {
        let probe_session =
            CameraSession::new(CameraSessionConfig::new().with_device_id(released_id));
        block_on_ready(probe_session.start()).unwrap();
        block_on_ready(probe_session.stop()).unwrap();
        block_on_ready(probe_session.close());
    }
    let usb_competitor = CameraSession::new(CameraSessionConfig::new().with_device_id("usb-cam"));
    assert_eq!(
        block_on_ready(usb_competitor.start()).unwrap_err().code(),
        EBUSY
    );
    block_on_ready(usb_competitor.close());

    block_on_ready(session.resume()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.push_frame("usb-cam", &frame), 1);
    assert_eq!(probe.delivered(), 2);

    block_on_ready(session.close());
}

#[test]
fn cancelling_or_unplugging_deferred_switch_settles_waiting_pause_once_and_allows_retry() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let usb_device =
        CameraDevice::new("usb-cam", "USB Cam", CameraFacing::External, Lens::External)
            .with_formats(vec![CameraFormat::new(640, 480, 15.0, 30.0)]);
    fake.plug_device(usb_device.clone());
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let probe = LifecycleProbe::attach(&session);
    let pixels = [63u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    block_on_ready(session.start()).unwrap();
    fake.set_defer_starts(true);

    let mut cancelled_switch = Box::pin(session.switch_device("fake-front"));
    assert!(matches!(
        cancelled_switch.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    let mut pause_on_cancel = std::pin::pin!(session.pause());
    assert!(matches!(
        pause_on_cancel.as_mut().poll(&mut cx),
        Poll::Pending
    ));

    drop(cancelled_switch);
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(
        match pause_on_cancel.as_mut().poll(&mut cx) {
            Poll::Ready(Err(err)) => err.code(),
            other => panic!("expected cancelled switch waiter to fail, got {other:?}"),
        },
        EIO
    );
    assert!(fake.complete_next_start());
    assert!(fake.active_captures().is_empty());

    fake.set_defer_starts(false);
    let front_probe = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    block_on_ready(front_probe.start()).unwrap();
    block_on_ready(front_probe.stop()).unwrap();
    block_on_ready(front_probe.close());

    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);

    fake.set_defer_starts(true);
    let mut unplug_switch = std::pin::pin!(session.switch_device("usb-cam"));
    assert!(matches!(
        unplug_switch.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    let mut pause_on_unplug = std::pin::pin!(session.pause());
    assert!(matches!(
        pause_on_unplug.as_mut().poll(&mut cx),
        Poll::Pending
    ));

    assert!(fake.unplug_device("usb-cam"));
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(
        probe.errors.borrow().last().copied(),
        Some(CameraErrorKind::DeviceNotFound)
    );
    let pause_unplug_err = match pause_on_unplug.as_mut().poll(&mut cx) {
        Poll::Ready(Err(err)) => err,
        other => panic!("expected unplugged switch waiter to fail with ENOENT, got {other:?}"),
    };
    assert_eq!(pause_unplug_err.code(), ENOENT);

    assert!(fake.complete_next_start());
    assert!(matches!(
        unplug_switch.as_mut().poll(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert!(fake.active_captures().is_empty());

    fake.set_defer_starts(false);
    fake.plug_device(usb_device);
    block_on_ready(session.switch_device("usb-cam")).unwrap();
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("usb-cam")
    );
    assert_eq!(fake.push_frame("usb-cam", &frame), 1);

    block_on_ready(session.close());
}

#[test]
fn same_device_reconfigure_and_switch_while_paused_keep_capture_warm_and_preserve_config() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
    let hd = CameraFormat::new(1280, 720, 15.0, 60.0);
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(fhd)
            .with_fps(24.0),
    );
    let probe = LifecycleProbe::attach(&session);
    let pixels = [71u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(session.format(), Some(fhd));
    assert_eq!(fake.active_captures()[0].fps, 24.0);

    block_on_ready(session.pause()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("fake-back")
                .with_format(hd)
                .with_fps(60.0)
                .with_stabilization(StabilizationMode::Standard),
        ),
    )
    .unwrap();
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(session.format(), Some(hd));
    assert_eq!(session.stabilization(), StabilizationMode::Standard);
    let active = fake.active_captures();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].device_id, "fake-back");
    assert_eq!(active[0].format, hd);
    assert_eq!(active[0].fps, 60.0);
    assert!(active[0].paused);
    assert_eq!(active[0].stabilization, StabilizationMode::Standard);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    block_on_ready(session.switch_device("fake-back")).unwrap();
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(session.format(), Some(hd));
    assert_eq!(fake.active_captures()[0].fps, 60.0);

    block_on_ready(
        session.configure(
            CameraSessionConfig::new()
                .with_device_id("fake-front")
                .with_stabilization(StabilizationMode::Standard),
        ),
    )
    .unwrap();
    assert_eq!(fake.capture_start_count(), 2);
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert_eq!(session.stabilization(), StabilizationMode::Off);
    let replaced = fake.active_captures();
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].device_id, "fake-front");
    assert!(replaced[0].paused);
    assert_eq!(fake.push_frame("fake-front", &frame), 0);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(probe.delivered(), 0);

    block_on_ready(session.resume()).unwrap();
    assert_eq!(fake.capture_start_count(), 2);
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(probe.delivered(), 1);

    block_on_ready(session.close());
}

#[test]
fn overlapping_switches_discard_late_completion_in_both_orders_and_block_stale_frames() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let usb_format = CameraFormat::new(640, 480, 15.0, 30.0);
    fake.plug_device(
        CameraDevice::new("usb-cam", "USB Cam", CameraFacing::External, Lens::External)
            .with_formats(vec![usb_format]),
    );
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let probe = LifecycleProbe::attach(&session);
    let pixels = [73u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    block_on_ready(session.start()).unwrap();
    fake.set_defer_starts(true);

    let mut slow_front = Box::pin(session.switch_device("fake-front"));
    assert!(matches!(slow_front.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(fake.pending_start_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);

    fake.set_defer_starts(false);
    block_on_ready(session.switch_device("usb-cam")).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("usb-cam")
    );
    assert_eq!(fake.push_frame("usb-cam", &frame), 1);
    assert_eq!(probe.delivered(), 1);

    assert!(fake.complete_next_start());
    assert_eq!(fake.push_frame("fake-front", &frame), 0);
    assert_eq!(fake.push_frame("fake-back", &frame), 0);
    assert_eq!(
        match slow_front.as_mut().poll(&mut cx) {
            Poll::Ready(Err(err)) => err.code(),
            other => panic!("expected superseded front switch error, got {other:?}"),
        },
        EIO
    );
    drop(slow_front);

    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("usb-cam")
    );
    assert_eq!(fake.active_captures().len(), 1);
    assert_eq!(fake.active_captures()[0].device_id, "usb-cam");
    assert_eq!(fake.push_frame("usb-cam", &frame), 1);
    assert_eq!(probe.delivered(), 2);

    block_on_ready(session.pause()).unwrap();
    fake.set_defer_starts(true);
    let mut paused_switch = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(
        paused_switch.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    let mut resume_fut = std::pin::pin!(session.resume());
    assert!(matches!(resume_fut.as_mut().poll(&mut cx), Poll::Pending));
    let mut pause_again = std::pin::pin!(session.pause());
    assert!(matches!(pause_again.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(
        match resume_fut.as_mut().poll(&mut cx) {
            Poll::Ready(Err(err)) => err.code(),
            other => panic!("expected superseded resume error, got {other:?}"),
        },
        EIO
    );

    assert!(fake.complete_next_start());
    assert!(matches!(
        paused_switch.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(matches!(
        pause_again.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert!(fake.active_captures()[0].paused);
    assert_eq!(fake.push_frame("fake-front", &frame), 0);
    assert_eq!(fake.push_frame("usb-cam", &frame), 0);
    assert_eq!(probe.delivered(), 2);

    block_on_ready(session.close());
}

#[test]
fn switch_and_configure_ebusy_and_enoent_errors_preserve_active_capture_and_allow_retry() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    let competitor = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    let probe = LifecycleProbe::attach(&session);
    let pixels = [79u8; 16];
    let frame = tiny_bgra_frame(&pixels);

    block_on_ready(session.start()).unwrap();
    block_on_ready(competitor.start()).unwrap();
    assert_eq!(fake.capture_start_count(), 2);

    let busy_switch = block_on_ready(session.switch_device("fake-front")).unwrap_err();
    assert_eq!(busy_switch.kind(), CameraErrorKind::Busy);
    assert_eq!(busy_switch.code(), EBUSY);

    let busy_config =
        block_on_ready(session.configure(CameraSessionConfig::new().with_device_id("fake-front")))
            .unwrap_err();
    assert_eq!(busy_config.kind(), CameraErrorKind::Busy);
    assert_eq!(busy_config.code(), EBUSY);

    let missing_switch = block_on_ready(session.switch_device("usb-cam")).unwrap_err();
    assert_eq!(missing_switch.kind(), CameraErrorKind::DeviceNotFound);
    assert_eq!(missing_switch.code(), ENOENT);

    let missing_config =
        block_on_ready(session.configure(CameraSessionConfig::new().with_device_id("usb-cam")))
            .unwrap_err();
    assert_eq!(missing_config.kind(), CameraErrorKind::DeviceNotFound);
    assert_eq!(missing_config.code(), ENOENT);

    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-back")
    );
    assert_eq!(fake.capture_start_count(), 2);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(probe.delivered(), 1);

    block_on_ready(session.pause()).unwrap();
    assert_eq!(
        block_on_ready(session.switch_device("fake-front"))
            .unwrap_err()
            .code(),
        EBUSY
    );
    assert_eq!(
        block_on_ready(session.configure(CameraSessionConfig::new().with_device_id("usb-cam")))
            .unwrap_err()
            .code(),
        ENOENT
    );
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-back")
    );

    block_on_ready(competitor.stop()).unwrap();
    block_on_ready(session.configure(CameraSessionConfig::new().with_device_id("fake-front")))
        .unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert!(fake.active_captures()[0].paused);

    fake.plug_device(
        CameraDevice::new("usb-cam", "USB Cam", CameraFacing::External, Lens::External)
            .with_formats(vec![CameraFormat::new(640, 480, 15.0, 30.0)]),
    );
    block_on_ready(session.switch_device("usb-cam")).unwrap();
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("usb-cam")
    );

    block_on_ready(session.resume()).unwrap();
    assert_eq!(fake.push_frame("usb-cam", &frame), 1);
    assert_eq!(probe.delivered(), 2);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    fake.set_defer_starts(true);
    let mut busy_backend_switch = std::pin::pin!(session.switch_device("fake-front"));
    assert!(matches!(
        busy_backend_switch.as_mut().poll(&mut cx),
        Poll::Pending
    ));
    let mut waiting_pause = std::pin::pin!(session.pause());
    assert!(matches!(
        waiting_pause.as_mut().poll(&mut cx),
        Poll::Pending
    ));

    fake.set_start_error(Some(CameraError::new(
        CameraErrorKind::Busy,
        "external process holds front camera",
    )));
    assert!(fake.complete_next_start());
    assert_eq!(
        match busy_backend_switch.as_mut().poll(&mut cx) {
            Poll::Ready(Err(err)) => err.code(),
            other => panic!("expected backend EBUSY on switch, got {other:?}"),
        },
        EBUSY
    );
    assert_eq!(
        match waiting_pause.as_mut().poll(&mut cx) {
            Poll::Ready(Err(err)) => err.code(),
            other => panic!("expected backend EBUSY on waiting pause, got {other:?}"),
        },
        EBUSY
    );
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(
        probe.errors.borrow().last().copied(),
        Some(CameraErrorKind::Busy)
    );
    assert!(fake.active_captures().is_empty());

    fake.set_start_error(None);
    fake.set_defer_starts(false);
    block_on_ready(session.switch_device("fake-front")).unwrap();
    block_on_ready(session.start()).unwrap();
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(
        session.device().as_ref().map(|d| d.id.as_str()),
        Some("fake-front")
    );
    assert_eq!(fake.push_frame("fake-front", &frame), 1);
    assert_eq!(probe.delivered(), 3);

    block_on_ready(competitor.close());
    block_on_ready(session.close());
}

#[component]
fn InterruptedConfigureProbe() -> impl IntoElement {
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_pause_in_background(false),
    );
    let summary = signal(SharedString::from("Idle:none"));
    let s_state = session.clone();
    let _state_sub = stored(Some(session.on_state(move |ev| {
        let dev = s_state.device().map_or("none".to_owned(), |d| d.id);
        summary.set(SharedString::from(format!("{:?}:{dev}", ev.state)));
    })));
    let start_s = session.clone();
    let switch_bg_pause = session.clone();
    let config_back_bg = session.clone();
    let _keep = stored(session);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let start_s = start_s.clone();
            let switch_bg_pause = switch_bg_pause.clone();
            let config_back_bg = config_back_bg.clone();
            view()
                .flex_1()
                .child(text(move || format!("bgcfg:{}", summary.get())))
                .child(
                    view()
                        .test_id("start")
                        .on_press(move || {
                            let s = start_s.clone();
                            spawn(async move {
                                let _ = s.start().await;
                            });
                        })
                        .child(text("Start")),
                )
                .child(
                    view()
                        .test_id("switch-front-bg-pause")
                        .on_press(move || {
                            let s = switch_bg_pause.clone();
                            spawn(async move {
                                let _ = s
                                    .configure(
                                        CameraSessionConfig::new()
                                            .with_device_id("fake-front")
                                            .with_pause_in_background(true),
                                    )
                                    .await;
                            });
                        })
                        .child(text("SwitchFrontBgPause")),
                )
                .child(
                    view()
                        .test_id("config-back-while-bg")
                        .on_press(move || {
                            let s = config_back_bg.clone();
                            spawn(async move {
                                let _ = s
                                    .configure(
                                        CameraSessionConfig::new()
                                            .with_device_id("fake-back")
                                            .with_format(CameraFormat::new(1280, 720, 15.0, 60.0))
                                            .with_pause_in_background(true),
                                    )
                                    .await;
                            });
                        })
                        .child(text("ConfigBackWhileBg")),
                )
        })
}

#[test]
fn configure_during_system_and_background_interruption_applies_format_and_device_on_recovery()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    {
        let _guard = fake.enter();
        let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
        let hd = CameraFormat::new(1280, 720, 15.0, 60.0);
        let session = CameraSession::new(
            CameraSessionConfig::new()
                .with_device_id("fake-back")
                .with_format(fhd),
        );
        let probe = LifecycleProbe::attach(&session);
        let pixels = [83u8; 16];
        let frame = tiny_bgra_frame(&pixels);

        block_on_ready(session.start()).unwrap();
        fake.inject_interruption(InterruptionReason::System);
        assert_eq!(session.state(), CameraSessionState::Interrupted);

        block_on_ready(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("fake-back")
                    .with_format(hd),
            ),
        )
        .unwrap();
        assert_eq!(session.state(), CameraSessionState::Interrupted);

        fake.end_interruption(InterruptionReason::System);
        assert_eq!(session.state(), CameraSessionState::Running);
        assert_eq!(session.format(), Some(hd));
        assert_eq!(fake.active_captures()[0].format, hd);
        assert_eq!(fake.push_frame("fake-back", &frame), 1);
        assert_eq!(probe.delivered(), 1);

        block_on_ready(session.pause()).unwrap();
        fake.inject_interruption(InterruptionReason::System);
        block_on_ready(session.configure(CameraSessionConfig::new().with_device_id("fake-front")))
            .unwrap();
        fake.end_interruption(InterruptionReason::System);

        assert_eq!(session.state(), CameraSessionState::Paused);
        assert_eq!(
            session.device().as_ref().map(|d| d.id.as_str()),
            Some("fake-front")
        );
        assert!(fake.active_captures()[0].paused);
        assert_eq!(fake.push_frame("fake-front", &frame), 0);
        assert_eq!(fake.push_frame("fake-back", &frame), 0);

        block_on_ready(session.resume()).unwrap();
        assert_eq!(fake.push_frame("fake-front", &frame), 1);
        assert_eq!(probe.delivered(), 2);

        block_on_ready(session.close());
    }

    fake.reset();
    fake.set_authorization(Authorization::Granted);
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<InterruptedConfigureProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:bgcfg:Idle:none")?;
    app.press("id:start")?;
    app.wait_for("text:bgcfg:Running:fake-back")?;
    assert_eq!(fake.capture_start_count(), 1);

    app.set_environment("bg", |env| env.lifecycle = Lifecycle::Background)?;
    app.press("id:switch-front-bg-pause")?;
    app.wait_for("text:bgcfg:Interrupted:fake-front")?;
    assert_eq!(fake.capture_start_count(), 1);
    assert!(fake.active_captures().is_empty());

    app.press("id:config-back-while-bg")?;
    assert!(fake.active_captures().is_empty());

    app.set_environment("fg", |env| env.lifecycle = Lifecycle::Active)?;
    app.wait_for("text:bgcfg:Running:fake-back")?;
    assert_eq!(fake.capture_start_count(), 2);
    assert_eq!(
        fake.active_captures()[0].format,
        CameraFormat::new(1280, 720, 15.0, 60.0)
    );

    Ok(())
}
