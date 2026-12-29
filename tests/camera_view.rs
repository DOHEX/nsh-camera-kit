use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use nsh_camera_kit::{
    Authorization, CameraFacing, CameraFormat, CameraSession, CameraSessionConfig,
    CameraSessionState, CameraViewFit, CameraViewMirror, FAKE_NAME, FakeAttachedPreview,
    FakeCamera, Frame, InterruptionReason, PixelFormat, Plane, Rotation, ViewRect,
    ViewfinderGeometry, camera_view,
};
use nsh_core::JsonValue;
use nsh_core::platform::{Idiom, Os};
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
fn fake_camera_tracks_capture_start_count_preview_rotation_and_attached_previews() {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let _guard = fake.enter();

    assert_eq!(fake.capture_start_count(), 0);
    assert_eq!(fake.preview_rotation(), Rotation::Upright);
    assert_eq!(fake.attached_previews(), Vec::<FakeAttachedPreview>::new());

    fake.set_preview_rotation(Rotation::Clockwise90);
    assert_eq!(fake.preview_rotation(), Rotation::Clockwise90);

    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));
    block_on_ready(session.start()).unwrap();
    assert_eq!(fake.capture_start_count(), 1);
    assert!(fake.attached_previews().is_empty());

    block_on_ready(session.stop()).unwrap();
    fake.reset();
    assert_eq!(fake.capture_start_count(), 0);
    assert_eq!(fake.preview_rotation(), Rotation::Upright);
}

#[component]
fn FakePreviewHookProbe() -> impl IntoElement {
    nsh_core::element::desktop::window()
        .id("main")
        .content(|| view().child(text("ready")))
}

#[test]
fn registered_fake_exposes_preview_inspection_and_rotation_methods() -> Result<(), String> {
    let mut app = Headless::start(EngineConfig {
        ui_sets: vec![nsh_camera_kit::registry()],
        ..EngineConfig::new(Root::of::<FakePreviewHookProbe>())
    })
    .map_err(|error| error.to_string())?;
    app.wait_for("text:ready")?;

    assert_eq!(
        app.call_fake(FAKE_NAME, "captureStartCount", &[])?,
        JsonValue::from(0)
    );
    assert_eq!(
        app.call_fake(FAKE_NAME, "attachedPreviews", &[])?,
        JsonValue::Array(Vec::new())
    );
    app.call_fake(
        FAKE_NAME,
        "setPreviewRotation",
        &[JsonValue::from("clockwise270")],
    )?;
    assert!(
        app.call_fake(
            FAKE_NAME,
            "setPreviewRotation",
            &[JsonValue::from("invalid")]
        )
        .is_err()
    );
    Ok(())
}

fn format_geometry(geo: Option<ViewfinderGeometry>) -> String {
    match geo {
        None => "none".to_owned(),
        Some(g) => format!(
            "{}x{}|{}x{}|{:?}|{:?}|{}|{:.2},{:.2},{:.2},{:.2}",
            g.view_width,
            g.view_height,
            g.frame_width,
            g.frame_height,
            g.rotation,
            g.fit,
            g.mirrored,
            g.content_rect.x,
            g.content_rect.y,
            g.content_rect.width,
            g.content_rect.height,
        ),
    }
}

#[derive(Clone, PartialEq, Props)]
struct InteractiveViewProbeProps {
    session: Prop<CameraSession>,
}

#[component]
fn InteractiveViewProbe(props: InteractiveViewProbeProps) -> impl IntoElement {
    let session = props.session.get_untracked();
    let fit = signal(CameraViewFit::Cover);
    let mirrored = signal(CameraViewMirror::Auto);
    let box_size = signal((400.0_f32, 300.0_f32));
    let last_geo = signal(None::<ViewfinderGeometry>);
    let geo_count = signal(0_u32);
    let overlay_taps = signal(0_u32);

    let start_session = session.clone();
    let config_session = session.clone();
    let switch_session = session.clone();

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let view_session = session.clone();
            let start_session = start_session.clone();
            let config_session = config_session.clone();
            let switch_session = switch_session.clone();
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "geo:{};count:{};taps:{}",
                        format_geometry(last_geo.get()),
                        geo_count.get(),
                        overlay_taps.get(),
                    )
                }))
                .child(
                    camera_view()
                        .session(view_session)
                        .fit(fit)
                        .mirrored(mirrored)
                        .accessibility_label("Live camera viewfinder")
                        .on_geometry_change(move |geometry: &ViewfinderGeometry| {
                            last_geo.set(Some(*geometry));
                            geo_count.update(|count| *count += 1);
                        })
                        .w(move || px(box_size.get().0))
                        .h(move || px(box_size.get().1))
                        .child(
                            view()
                                .test_id("overlay-btn")
                                .on_press(move || overlay_taps.update(|taps| *taps += 1))
                                .child(text("Shutter")),
                        ),
                )
                .child(
                    view()
                        .test_id("start-btn")
                        .on_press(move || {
                            let s = start_session.clone();
                            spawn(async move {
                                let _ = s.start().await;
                            });
                        })
                        .child(text("Start")),
                )
                .child(
                    view()
                        .test_id("contain-btn")
                        .on_press(move || fit.set(CameraViewFit::Contain))
                        .child(text("Contain")),
                )
                .child(
                    view()
                        .test_id("mirror-on-btn")
                        .on_press(move || mirrored.set(CameraViewMirror::On))
                        .child(text("MirrorOn")),
                )
                .child(
                    view()
                        .test_id("mirror-off-btn")
                        .on_press(move || mirrored.set(CameraViewMirror::Off))
                        .child(text("MirrorOff")),
                )
                .child(
                    view()
                        .test_id("mirror-auto-btn")
                        .on_press(move || mirrored.set(CameraViewMirror::Auto))
                        .child(text("MirrorAuto")),
                )
                .child(
                    view()
                        .test_id("resize-btn")
                        .on_press(move || box_size.set((300.0, 600.0)))
                        .child(text("Resize")),
                )
                .child(
                    view()
                        .test_id("reconfigure-btn")
                        .on_press(move || {
                            let s = config_session.clone();
                            spawn(async move {
                                let _ = s
                                    .configure(
                                        CameraSessionConfig::new()
                                            .with_device_id("fake-back")
                                            .with_format(CameraFormat::new(1280, 720, 15.0, 60.0)),
                                    )
                                    .await;
                            });
                        })
                        .child(text("Reconfigure")),
                )
                .child(
                    view()
                        .test_id("switch-front-btn")
                        .on_press(move || {
                            let s = switch_session.clone();
                            spawn(async move {
                                let _ = s.switch_device("fake-front").await;
                            });
                        })
                        .child(text("SwitchFront")),
                )
        })
}

#[test]
fn camera_view_attaches_emits_geometry_updates_and_preserves_interactive_overlay_children()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0)),
    );

    let passed = session.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<InteractiveViewProbe>(move || {
            InteractiveViewProbeProps {
                session: Prop::from(passed.clone()),
            }
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:geo:none;count:0;taps:0")?;
    assert_eq!(session.state(), CameraSessionState::Idle);
    assert_eq!(fake.capture_start_count(), 0);
    assert!(fake.attached_previews().is_empty());

    app.press("id:overlay-btn")?;
    app.wait_for("text:geo:none;count:0;taps:1")?;
    assert_eq!(
        app.screen().matches("label:Live camera viewfinder"),
        Ok(true)
    );

    app.press("id:start-btn")?;
    let expected_cover = ViewfinderGeometry::new(
        400.0,
        300.0,
        1920,
        1080,
        Rotation::Upright,
        CameraViewFit::Cover,
        false,
    )
    .unwrap();
    assert_eq!(
        expected_cover.content_rect,
        ViewRect::new(-66.66666666666669, 0.0, 533.3333333333334, 300.0)
    );
    app.wait_for(
        "text:geo:400x300|1920x1080|Upright|Cover|false|-66.67,0.00,533.33,300.00;count:1;taps:1",
    )?;
    assert_eq!(fake.capture_start_count(), 1);
    let attached = fake.attached_previews();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].device_id, "fake-back");
    assert_eq!(attached[0].fit, CameraViewFit::Cover);
    assert!(!attached[0].mirrored);
    assert!(attached[0].active);

    app.press("id:contain-btn")?;
    app.wait_for(
        "text:geo:400x300|1920x1080|Upright|Contain|false|0.00,37.50,400.00,225.00;count:2;taps:1",
    )?;
    assert_eq!(fake.attached_previews()[0].fit, CameraViewFit::Contain);

    app.press("id:mirror-on-btn")?;
    app.wait_for(
        "text:geo:400x300|1920x1080|Upright|Contain|true|0.00,37.50,400.00,225.00;count:3;taps:1",
    )?;
    assert!(fake.attached_previews()[0].mirrored);

    app.press("id:mirror-off-btn")?;
    app.wait_for(
        "text:geo:400x300|1920x1080|Upright|Contain|false|0.00,37.50,400.00,225.00;count:4;taps:1",
    )?;

    app.press("id:mirror-auto-btn")?;
    app.press("id:resize-btn")?;
    app.wait_for(
        "text:geo:300x600|1920x1080|Upright|Contain|false|0.00,215.62,300.00,168.75;count:5;taps:1",
    )?;

    app.press("id:reconfigure-btn")?;
    app.wait_for(
        "text:geo:300x600|1280x720|Upright|Contain|false|0.00,215.62,300.00,168.75;count:6;taps:1",
    )?;

    fake.set_preview_rotation(Rotation::Clockwise90);
    app.wait_for("text:geo:300x600|1280x720|Clockwise90|Contain|false|0.00,33.33,300.00,533.33;count:7;taps:1")?;

    app.press("id:switch-front-btn")?;
    app.wait_for("text:geo:300x600|1280x720|Clockwise90|Contain|true|0.00,33.33,300.00,533.33;count:8;taps:1")?;
    let switched = fake.attached_previews();
    assert_eq!(switched.len(), 1);
    assert_eq!(switched[0].device_id, "fake-front");
    assert!(switched[0].mirrored);

    app.press("id:overlay-btn")?;
    app.wait_for("text:geo:300x600|1280x720|Clockwise90|Contain|true|0.00,33.33,300.00,533.33;count:8;taps:2")?;
    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct HandoffProbeProps {
    session: Prop<CameraSession>,
}

#[component]
fn HandoffProbe(props: HandoffProbeProps) -> impl IntoElement {
    let session = props.session.get_untracked();
    let show_a = signal(false);
    let show_b = signal(false);
    let geo_a = signal(0_u32);
    let geo_b = signal(0_u32);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let session_a = session.clone();
            let session_b = session.clone();
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "views:{}:{}|geo:{}:{}",
                        show_a.get(),
                        show_b.get(),
                        geo_a.get(),
                        geo_b.get()
                    )
                }))
                .child(when(show_a, move || {
                    camera_view()
                        .session(session_a.clone())
                        .fit(CameraViewFit::Cover)
                        .w(px(200.0))
                        .h(px(200.0))
                        .on_geometry_change(move |_: &ViewfinderGeometry| {
                            geo_a.update(|n| *n += 1);
                        })
                        .child(text("ViewA"))
                }))
                .child(when(show_b, move || {
                    camera_view()
                        .session(session_b.clone())
                        .fit(CameraViewFit::Contain)
                        .w(px(300.0))
                        .h(px(200.0))
                        .on_geometry_change(move |_: &ViewfinderGeometry| {
                            geo_b.update(|n| *n += 1);
                        })
                        .child(text("ViewB"))
                }))
                .child(
                    view()
                        .test_id("toggle-a")
                        .on_press(move || show_a.update(|v| *v = !*v))
                        .child(text("ToggleA")),
                )
                .child(
                    view()
                        .test_id("toggle-b")
                        .on_press(move || show_b.update(|v| *v = !*v))
                        .child(text("ToggleB")),
                )
        })
}

#[test]
fn mounting_unmounting_and_overlapping_camera_views_hand_off_without_restarting_session()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let session = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-back"));

    let frame_count = Arc::new(AtomicUsize::new(0));
    let frame_counter = frame_count.clone();
    let _frame_sub = session.on_frame(move |_| {
        frame_counter.fetch_add(1, Ordering::Relaxed);
    });

    {
        let _guard = fake.enter();
        block_on_ready(session.start()).map_err(|err| err.to_string())?;
    }
    assert_eq!(fake.capture_start_count(), 1);
    assert!(fake.attached_previews().is_empty());

    let y = vec![128_u8; 4];
    let u = vec![128_u8; 1];
    let v = vec![128_u8; 1];
    let frame = Frame::new(
        2,
        2,
        PixelFormat::Yuv420 {
            y: Plane::new(&y, 2, 1),
            u: Plane::new(&u, 1, 1),
            v: Plane::new(&v, 1, 1),
        },
    )
    .unwrap();
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(frame_count.load(Ordering::Relaxed), 1);

    let passed = session.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<HandoffProbe>(move || HandoffProbeProps {
            session: Prop::from(passed.clone()),
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:views:false:false|geo:0:0")?;
    assert_eq!(fake.capture_start_count(), 1);

    app.press("id:toggle-a")?;
    app.wait_for("text:views:true:false|geo:1:0")?;
    let step1 = fake.attached_previews();
    assert_eq!(step1.len(), 1);
    let id_a = step1[0].view_id;
    assert_eq!(step1[0].fit, CameraViewFit::Cover);
    assert!(step1[0].active);
    assert_eq!(fake.capture_start_count(), 1);

    app.press("id:toggle-b")?;
    app.wait_for("text:views:true:true|geo:1:1")?;
    let step2 = fake.attached_previews();
    assert_eq!(step2.len(), 2);
    assert_eq!(step2[0].view_id, id_a);
    assert!(!step2[0].active);
    let id_b = step2[1].view_id;
    assert_ne!(id_a, id_b);
    assert_eq!(step2[1].fit, CameraViewFit::Contain);
    assert!(step2[1].active);
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(session.state(), CameraSessionState::Running);

    app.press("id:toggle-b")?;
    app.wait_for("text:views:true:false|geo:1:1")?;
    let step3 = fake.attached_previews();
    assert_eq!(step3.len(), 1);
    assert_eq!(step3[0].view_id, id_a);
    assert!(step3[0].active);
    assert_eq!(fake.capture_start_count(), 1);

    app.press("id:toggle-b")?;
    app.wait_for("text:views:true:true|geo:1:2")?;
    app.press("id:toggle-a")?;
    app.wait_for("text:views:false:true|geo:1:2")?;
    let step4 = fake.attached_previews();
    assert_eq!(step4.len(), 1);
    assert_eq!(step4[0].fit, CameraViewFit::Contain);
    assert!(step4[0].active);
    assert_eq!(fake.capture_start_count(), 1);

    app.press("id:toggle-b")?;
    app.wait_for("text:views:false:false|geo:1:2")?;
    assert!(fake.attached_previews().is_empty());
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(frame_count.load(Ordering::Relaxed), 2);
    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct UnsupportedViewProbeProps {
    session: Prop<CameraSession>,
}

#[component]
fn UnsupportedViewProbe(props: UnsupportedViewProbeProps) -> impl IntoElement {
    let session = props.session.get_untracked();
    let taps = signal(0_u32);
    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            camera_view()
                .session(session.clone())
                .accessibility_label("Unsupported camera container")
                .flex_1()
                .child(
                    view()
                        .test_id("overlay-btn")
                        .on_press(move || taps.update(|n| *n += 1))
                        .child(text(move || format!("overlay:{}", taps.get()))),
                )
        })
}

#[test]
fn camera_view_renders_empty_container_with_overlay_children_on_unsupported_targets()
-> Result<(), String> {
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
        let fake = FakeCamera::new();
        fake.set_authorization(Authorization::Granted);
        let session = CameraSession::new(CameraSessionConfig::new());
        let passed = session.clone();
        let mut app = Headless::start(EngineConfig {
            environment,
            context: fake.engine_context(),
            ..EngineConfig::new(Root::new::<UnsupportedViewProbe>(move || {
                UnsupportedViewProbeProps {
                    session: Prop::from(passed.clone()),
                }
            }))
        })
        .map_err(|error| error.to_string())?;

        app.wait_for("text:overlay:0")?;
        app.press("id:overlay-btn")?;
        app.wait_for("text:overlay:1")?;
        assert!(fake.attached_previews().is_empty());
        assert_eq!(session.state(), CameraSessionState::Idle);
    }

    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct SessionSwapProbeProps {
    first: Prop<CameraSession>,
    second: Prop<CameraSession>,
}

#[component]
fn SessionSwapProbe(props: SessionSwapProbeProps) -> impl IntoElement {
    let first = props.first.get_untracked();
    let second = props.second.get_untracked();
    let use_second = signal(false);
    let last_geo = signal(None::<ViewfinderGeometry>);
    let geo_count = signal(0_u32);

    let active_first = first.clone();
    let active_second = second.clone();

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let active_first = active_first.clone();
            let active_second = active_second.clone();
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "swap:{};count:{}",
                        format_geometry(last_geo.get()),
                        geo_count.get()
                    )
                }))
                .child(
                    camera_view()
                        .session(move || {
                            if use_second.get() {
                                active_second.clone()
                            } else {
                                active_first.clone()
                            }
                        })
                        .w(px(320.0))
                        .h(px(240.0))
                        .on_geometry_change(move |geometry: &ViewfinderGeometry| {
                            last_geo.set(Some(*geometry));
                            geo_count.update(|count| *count += 1);
                        }),
                )
                .child(
                    view()
                        .test_id("swap-btn")
                        .on_press(move || use_second.update(|v| *v = !*v))
                        .child(text("Swap")),
                )
        })
}

#[test]
fn swapping_session_prop_reattaches_preview_without_stopping_either_session() -> Result<(), String>
{
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let back = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0)),
    );
    let front = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-front")
            .with_format(CameraFormat::new(1280, 720, 15.0, 30.0)),
    );
    {
        let _guard = fake.enter();
        block_on_ready(back.start()).map_err(|err| err.to_string())?;
        block_on_ready(front.start()).map_err(|err| err.to_string())?;
    }
    assert_eq!(fake.capture_start_count(), 2);

    let pass_first = back.clone();
    let pass_second = front.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<SessionSwapProbe>(move || {
            SessionSwapProbeProps {
                first: Prop::from(pass_first.clone()),
                second: Prop::from(pass_second.clone()),
            }
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for(
        "text:swap:320x240|1920x1080|Upright|Cover|false|-53.33,0.00,426.67,240.00;count:1",
    )?;
    let before = fake.attached_previews();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].device_id, "fake-back");
    assert!(!before[0].mirrored);

    app.press("id:swap-btn")?;
    app.wait_for(
        "text:swap:320x240|1280x720|Upright|Cover|true|-53.33,0.00,426.67,240.00;count:2",
    )?;
    let after = fake.attached_previews();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].device_id, "fake-front");
    assert!(after[0].mirrored);
    assert_eq!(back.state(), CameraSessionState::Running);
    assert_eq!(front.state(), CameraSessionState::Running);
    assert_eq!(fake.capture_start_count(), 2);

    {
        let _guard = fake.enter();
        block_on_ready(front.stop()).map_err(|err| err.to_string())?;
        block_on_ready(front.start()).map_err(|err| err.to_string())?;
    }
    app.wait_for(
        "text:swap:320x240|1280x720|Upright|Cover|true|-53.33,0.00,426.67,240.00;count:3",
    )?;
    Ok(())
}

#[test]
fn switch_during_system_interruption_updates_preview_geometry_on_recovery() -> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0)),
    );
    let unused = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    {
        let _guard = fake.enter();
        block_on_ready(session.start()).map_err(|err| err.to_string())?;
    }

    let pass_first = session.clone();
    let pass_second = unused;
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<SessionSwapProbe>(move || {
            SessionSwapProbeProps {
                first: Prop::from(pass_first.clone()),
                second: Prop::from(pass_second.clone()),
            }
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for(
        "text:swap:320x240|1920x1080|Upright|Cover|false|-53.33,0.00,426.67,240.00;count:1",
    )?;

    fake.inject_interruption(nsh_camera_kit::InterruptionReason::System);
    {
        let _guard = fake.enter();
        block_on_ready(session.switch_device("fake-front")).map_err(|err| err.to_string())?;
    }
    fake.end_interruption(nsh_camera_kit::InterruptionReason::System);

    app.wait_for(
        "text:swap:320x240|1280x720|Upright|Cover|true|-53.33,0.00,426.67,240.00;count:2",
    )?;
    let attached = fake.attached_previews();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].device_id, "fake-front");
    assert!(attached[0].mirrored);
    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct OverlapControlProbeProps {
    session: Prop<CameraSession>,
}

#[component]
fn OverlapControlProbe(props: OverlapControlProbeProps) -> impl IntoElement {
    let session = props.session.get_untracked();
    let show_a = signal(true);
    let show_b = signal(false);
    let fit_a = signal(CameraViewFit::Cover);
    let mirror_a = signal(CameraViewMirror::Auto);
    let fit_b = signal(CameraViewFit::Contain);
    let mirror_b = signal(CameraViewMirror::On);
    let geo_a = signal(None::<ViewfinderGeometry>);
    let geo_b = signal(None::<ViewfinderGeometry>);
    let count_a = signal(0_u32);
    let count_b = signal(0_u32);
    let taps_a = signal(0_u32);
    let taps_b = signal(0_u32);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let session_a = session.clone();
            let session_b = session.clone();
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "a:{}:{}|b:{}:{}|taps:{}:{}",
                        count_a.get(),
                        geo_a
                            .get()
                            .map_or("none".to_owned(), |g| format!("{:?}:{}", g.fit, g.mirrored)),
                        count_b.get(),
                        geo_b
                            .get()
                            .map_or("none".to_owned(), |g| format!("{:?}:{}", g.fit, g.mirrored)),
                        taps_a.get(),
                        taps_b.get(),
                    )
                }))
                .child(when(show_a, move || {
                    camera_view()
                        .session(session_a.clone())
                        .fit(fit_a)
                        .mirrored(mirror_a)
                        .w(px(200.0))
                        .h(px(200.0))
                        .on_geometry_change(move |geometry: &ViewfinderGeometry| {
                            geo_a.set(Some(*geometry));
                            count_a.update(|n| *n += 1);
                        })
                        .child(
                            view()
                                .test_id("tap-a")
                                .on_press(move || taps_a.update(|n| *n += 1))
                                .child(text("TapA")),
                        )
                }))
                .child(when(show_b, move || {
                    camera_view()
                        .session(session_b.clone())
                        .fit(fit_b)
                        .mirrored(mirror_b)
                        .w(px(300.0))
                        .h(px(200.0))
                        .on_geometry_change(move |geometry: &ViewfinderGeometry| {
                            geo_b.set(Some(*geometry));
                            count_b.update(|n| *n += 1);
                        })
                        .child(
                            view()
                                .test_id("tap-b")
                                .on_press(move || taps_b.update(|n| *n += 1))
                                .child(text("TapB")),
                        )
                }))
                .child(
                    view()
                        .test_id("toggle-a")
                        .on_press(move || show_a.update(|v| *v = !*v))
                        .child(text("ToggleA")),
                )
                .child(
                    view()
                        .test_id("toggle-b")
                        .on_press(move || show_b.update(|v| *v = !*v))
                        .child(text("ToggleB")),
                )
                .child(
                    view()
                        .test_id("fit-a-contain")
                        .on_press(move || fit_a.set(CameraViewFit::Contain))
                        .child(text("FitAContain")),
                )
                .child(
                    view()
                        .test_id("mirror-a-on")
                        .on_press(move || mirror_a.set(CameraViewMirror::On))
                        .child(text("MirrorAOn")),
                )
                .child(
                    view()
                        .test_id("fit-b-cover")
                        .on_press(move || fit_b.set(CameraViewFit::Cover))
                        .child(text("FitBCover")),
                )
                .child(
                    view()
                        .test_id("mirror-b-off")
                        .on_press(move || mirror_b.set(CameraViewMirror::Off))
                        .child(text("MirrorBOff")),
                )
        })
}

fn test_frame() -> Frame<'static> {
    static Y: [u8; 4] = [128; 4];
    static U: [u8; 1] = [128; 1];
    static V: [u8; 1] = [128; 1];
    Frame::new(
        2,
        2,
        PixelFormat::Yuv420 {
            y: Plane::new(&Y, 2, 1),
            u: Plane::new(&U, 1, 1),
            v: Plane::new(&V, 1, 1),
        },
    )
    .unwrap()
}

#[test]
fn overlapping_views_update_fit_and_mirror_independently_while_detached_views_stay_silent()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0)),
    );
    let frame_count = Arc::new(AtomicUsize::new(0));
    let frame_counter = frame_count.clone();
    let _frame_sub = session.on_frame(move |_| {
        frame_counter.fetch_add(1, Ordering::Relaxed);
    });
    {
        let _guard = fake.enter();
        block_on_ready(session.start()).map_err(|err| err.to_string())?;
    }
    let frame = test_frame();

    let passed = session.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<OverlapControlProbe>(move || {
            OverlapControlProbeProps {
                session: Prop::from(passed.clone()),
            }
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:a:1:Cover:false|b:0:none|taps:0:0")?;
    app.press("id:toggle-b")?;
    app.wait_for("text:a:1:Cover:false|b:1:Contain:true|taps:0:0")?;
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(frame_count.load(Ordering::Relaxed), 1);

    app.press("id:fit-a-contain")?;
    app.wait_for("text:a:2:Contain:false|b:1:Contain:true|taps:0:0")?;
    app.press("id:mirror-a-on")?;
    app.wait_for("text:a:3:Contain:true|b:1:Contain:true|taps:0:0")?;
    app.press("id:fit-b-cover")?;
    app.wait_for("text:a:3:Contain:true|b:2:Cover:true|taps:0:0")?;
    app.press("id:mirror-b-off")?;
    app.wait_for("text:a:3:Contain:true|b:3:Cover:false|taps:0:0")?;
    app.press("id:tap-a")?;
    app.press("id:tap-b")?;
    app.wait_for("text:a:3:Contain:true|b:3:Cover:false|taps:1:1")?;
    assert_eq!(fake.capture_start_count(), 1);

    let previews = fake.attached_previews();
    assert_eq!(previews.len(), 2);
    assert_eq!(previews[0].fit, CameraViewFit::Contain);
    assert!(previews[0].mirrored);
    assert!(!previews[0].active);
    assert_eq!(previews[1].fit, CameraViewFit::Cover);
    assert!(!previews[1].mirrored);
    assert!(previews[1].active);

    app.press("id:toggle-a")?;
    app.wait_for("text:a:3:Contain:true|b:3:Cover:false|taps:1:1")?;
    assert_eq!(fake.attached_previews().len(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(frame_count.load(Ordering::Relaxed), 2);

    fake.set_preview_rotation(Rotation::Clockwise90);
    app.wait_for("text:a:3:Contain:true|b:4:Cover:false|taps:1:1")?;

    {
        let _guard = fake.enter();
        block_on_ready(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("fake-back")
                    .with_format(CameraFormat::new(1280, 720, 15.0, 60.0)),
            ),
        )
        .map_err(|err| err.to_string())?;
    }
    app.wait_for("text:a:3:Contain:true|b:5:Cover:false|taps:1:1")?;

    app.press("id:toggle-b")?;
    assert!(fake.attached_previews().is_empty());
    assert_eq!(session.state(), CameraSessionState::Running);
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(fake.push_frame("fake-back", &frame), 1);
    assert_eq!(frame_count.load(Ordering::Relaxed), 3);

    fake.set_preview_rotation(Rotation::Clockwise180);
    assert_eq!(fake.capture_start_count(), 1);
    app.wait_for("text:a:3:Contain:true|b:5:Cover:false|taps:1:1")?;
    Ok(())
}

#[test]
fn equivalent_snapshot_updates_deduplicate_and_hotplug_facing_change_updates_mirroring()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0))
            .with_fps(30.0),
    );
    {
        let _guard = fake.enter();
        block_on_ready(session.start()).map_err(|err| err.to_string())?;
    }

    let passed = session.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<InteractiveViewProbe>(move || {
            InteractiveViewProbeProps {
                session: Prop::from(passed.clone()),
            }
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for(
        "text:geo:400x300|1920x1080|Upright|Cover|false|-66.67,0.00,533.33,300.00;count:1;taps:0",
    )?;
    assert_eq!(fake.capture_start_count(), 1);

    fake.set_preview_rotation(Rotation::Upright);
    {
        let _guard = fake.enter();
        block_on_ready(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("fake-back")
                    .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0))
                    .with_fps(24.0),
            ),
        )
        .map_err(|err| err.to_string())?;
    }
    let mut renamed = fake
        .devices()
        .into_iter()
        .find(|device| device.id == "fake-back")
        .unwrap();
    renamed.label = "Renamed Rear Camera".to_owned();
    renamed.max_zoom = 8.0;
    fake.plug_device(renamed.clone());

    fake.set_preview_rotation(Rotation::Clockwise90);
    app.wait_for(
        "text:geo:400x300|1920x1080|Clockwise90|Cover|false|0.00,-205.56,400.00,711.11;count:2;taps:0",
    )?;

    renamed.facing = CameraFacing::Front;
    fake.plug_device(renamed);
    app.wait_for(
        "text:geo:400x300|1920x1080|Clockwise90|Cover|true|0.00,-205.56,400.00,711.11;count:3;taps:0",
    )?;
    assert_eq!(fake.capture_start_count(), 1);
    assert!(fake.attached_previews()[0].mirrored);
    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct RebindProbeProps {
    first: Prop<CameraSession>,
    second: Prop<CameraSession>,
}

#[component]
fn RebindProbe(props: RebindProbeProps) -> impl IntoElement {
    let first = props.first.get_untracked();
    let second = props.second.get_untracked();
    let use_second = signal(false);
    let last_geo = signal(None::<ViewfinderGeometry>);
    let geo_count = signal(0_u32);
    let overlay_taps = signal(0_u32);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let first = first.clone();
            let second = second.clone();
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "rebind:{};count:{};taps:{}",
                        format_geometry(last_geo.get()),
                        geo_count.get(),
                        overlay_taps.get(),
                    )
                }))
                .child(
                    camera_view()
                        .session(move || {
                            if use_second.get() {
                                second.clone()
                            } else {
                                first.clone()
                            }
                        })
                        .w(px(320.0))
                        .h(px(240.0))
                        .on_geometry_change(move |geometry: &ViewfinderGeometry| {
                            last_geo.set(Some(*geometry));
                            geo_count.update(|count| *count += 1);
                        })
                        .child(
                            view()
                                .test_id("overlay-btn")
                                .on_press(move || overlay_taps.update(|n| *n += 1))
                                .child(text("Overlay")),
                        ),
                )
                .child(
                    view()
                        .test_id("swap-btn")
                        .on_press(move || use_second.update(|v| *v = !*v))
                        .child(text("Swap")),
                )
        })
}

#[test]
fn rebinding_camera_view_stops_updates_from_old_session_and_keeps_overlay_interactive()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let back = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0)),
    );
    let front = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-front")
            .with_format(CameraFormat::new(1280, 720, 15.0, 30.0)),
    );
    {
        let _guard = fake.enter();
        block_on_ready(back.start()).map_err(|err| err.to_string())?;
        block_on_ready(front.start()).map_err(|err| err.to_string())?;
    }

    let pass_first = back.clone();
    let pass_second = front.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<RebindProbe>(move || RebindProbeProps {
            first: Prop::from(pass_first.clone()),
            second: Prop::from(pass_second.clone()),
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for(
        "text:rebind:320x240|1920x1080|Upright|Cover|false|-53.33,0.00,426.67,240.00;count:1;taps:0",
    )?;
    app.press("id:overlay-btn")?;
    app.wait_for(
        "text:rebind:320x240|1920x1080|Upright|Cover|false|-53.33,0.00,426.67,240.00;count:1;taps:1",
    )?;

    app.press("id:swap-btn")?;
    app.wait_for(
        "text:rebind:320x240|1280x720|Upright|Cover|true|-53.33,0.00,426.67,240.00;count:2;taps:1",
    )?;

    {
        let _guard = fake.enter();
        block_on_ready(
            back.configure(
                CameraSessionConfig::new()
                    .with_device_id("fake-back")
                    .with_format(CameraFormat::new(1280, 720, 15.0, 60.0)),
            ),
        )
        .map_err(|err| err.to_string())?;
        block_on_ready(back.stop()).map_err(|err| err.to_string())?;
    }

    fake.set_preview_rotation(Rotation::Clockwise90);
    app.wait_for(
        "text:rebind:320x240|1280x720|Clockwise90|Cover|true|0.00,-164.44,320.00,568.89;count:3;taps:1",
    )?;
    app.press("id:overlay-btn")?;
    app.wait_for(
        "text:rebind:320x240|1280x720|Clockwise90|Cover|true|0.00,-164.44,320.00,568.89;count:3;taps:2",
    )?;
    assert_eq!(fake.attached_previews().len(), 1);
    assert_eq!(fake.attached_previews()[0].device_id, "fake-front");
    Ok(())
}

#[test]
fn interruption_recovery_and_session_close_respect_mounted_and_detached_views() -> Result<(), String>
{
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(CameraFormat::new(1920, 1080, 15.0, 30.0)),
    );
    {
        let _guard = fake.enter();
        block_on_ready(session.start()).map_err(|err| err.to_string())?;
    }

    let passed = session.clone();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<OverlapControlProbe>(move || {
            OverlapControlProbeProps {
                session: Prop::from(passed.clone()),
            }
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:a:1:Cover:false|b:0:none|taps:0:0")?;
    app.press("id:toggle-b")?;
    app.wait_for("text:a:1:Cover:false|b:1:Contain:true|taps:0:0")?;

    fake.inject_interruption(InterruptionReason::System);
    app.press("id:toggle-a")?;
    {
        let _guard = fake.enter();
        block_on_ready(session.switch_device("fake-front")).map_err(|err| err.to_string())?;
    }
    fake.end_interruption(InterruptionReason::System);

    app.wait_for("text:a:1:Cover:false|b:2:Contain:true|taps:0:0")?;
    let attached = fake.attached_previews();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].device_id, "fake-front");
    assert!(attached[0].active);

    app.press("id:tap-b")?;
    app.wait_for("text:a:1:Cover:false|b:2:Contain:true|taps:0:1")?;

    {
        let _guard = fake.enter();
        block_on_ready(session.close());
    }
    assert_eq!(session.state(), CameraSessionState::Closed);
    app.press("id:tap-b")?;
    app.wait_for("text:a:1:Cover:false|b:2:Contain:true|taps:0:2")?;
    assert!(fake.attached_previews().is_empty());
    Ok(())
}

#[test]
fn paused_in_place_reconfigure_and_device_switch_update_viewfinder_geometry_without_extra_restarts()
-> Result<(), String> {
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);
    let fhd = CameraFormat::new(1920, 1080, 15.0, 30.0);
    let hd = CameraFormat::new(1280, 720, 15.0, 60.0);
    let session = CameraSession::new(
        CameraSessionConfig::new()
            .with_device_id("fake-back")
            .with_format(fhd),
    );
    let unused = CameraSession::new(CameraSessionConfig::new().with_device_id("fake-front"));
    {
        let _guard = fake.enter();
        block_on_ready(session.start()).map_err(|err| err.to_string())?;
        block_on_ready(session.pause()).map_err(|err| err.to_string())?;
    }
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(session.state(), CameraSessionState::Paused);

    let pass_first = session.clone();
    let pass_second = unused;
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::new::<SessionSwapProbe>(move || {
            SessionSwapProbeProps {
                first: Prop::from(pass_first.clone()),
                second: Prop::from(pass_second.clone()),
            }
        }))
    })
    .map_err(|error| error.to_string())?;

    app.wait_for(
        "text:swap:320x240|1920x1080|Upright|Cover|false|-53.33,0.00,426.67,240.00;count:1",
    )?;

    {
        let _guard = fake.enter();
        block_on_ready(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("fake-back")
                    .with_format(hd),
            ),
        )
        .map_err(|err| err.to_string())?;
    }
    app.wait_for(
        "text:swap:320x240|1280x720|Upright|Cover|false|-53.33,0.00,426.67,240.00;count:2",
    )?;
    assert_eq!(fake.capture_start_count(), 1);
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);

    {
        let _guard = fake.enter();
        block_on_ready(session.configure(CameraSessionConfig::new().with_device_id("fake-front")))
            .map_err(|err| err.to_string())?;
    }
    app.wait_for(
        "text:swap:320x240|1280x720|Upright|Cover|true|-53.33,0.00,426.67,240.00;count:3",
    )?;
    assert_eq!(fake.capture_start_count(), 2);
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert!(fake.attached_previews()[0].mirrored);

    fake.inject_interruption(InterruptionReason::System);
    {
        let _guard = fake.enter();
        block_on_ready(
            session.configure(
                CameraSessionConfig::new()
                    .with_device_id("fake-back")
                    .with_format(fhd),
            ),
        )
        .map_err(|err| err.to_string())?;
    }
    fake.end_interruption(InterruptionReason::System);

    app.wait_for(
        "text:swap:320x240|1920x1080|Upright|Cover|false|-53.33,0.00,426.67,240.00;count:4",
    )?;
    assert_eq!(session.state(), CameraSessionState::Paused);
    assert!(fake.active_captures()[0].paused);
    assert!(!fake.attached_previews()[0].mirrored);

    {
        let _guard = fake.enter();
        block_on_ready(session.close());
    }
    Ok(())
}
