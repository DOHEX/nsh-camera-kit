use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use nsh_camera_kit::{
    Authorization, CameraDevice, CameraError, CameraErrorEvent, CameraErrorKind, CameraFacing,
    CameraFormat, CameraInterruptedEvent, CameraSession, CameraSessionConfig, CameraSessionState,
    CameraStateEvent, EACCES, EBUSY, ENOENT, ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,
    ERR_PERMISSION_UNDECLARED, ExposureMode, FakeCamera, FocusMode, InterruptionReason, Lens,
    Resolution, TorchMode,
};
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
    let mut start_fut = Box::pin(session.start());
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

    let mut second_start = Box::pin(session.start());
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

    let mut start_fut = Box::pin(session.start());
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
