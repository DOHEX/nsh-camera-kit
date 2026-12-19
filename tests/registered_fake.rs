use nsh_camera_kit::{
    Authorization, Camera, CameraDevice, CameraFacing, CameraFormat, CameraSession,
    CameraSessionConfig, FAKE_NAME, FakeCamera, Lens,
};
use nsh_core::JsonValue;
use nsh_core::element::to_json;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;

#[component]
fn RegisteredFakeProbe() -> impl IntoElement {
    let available = signal(SharedString::from("pending"));
    let device_ids = signal(SharedString::from("pending"));
    let auth = signal(SharedString::from("pending"));

    spawn(async move {
        let is_available = Camera::available().await;
        available.set(SharedString::from(format!("{is_available}")));
        let devices = Camera::devices().await;
        device_ids.set(SharedString::from(
            devices
                .iter()
                .map(|device| device.id.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ));
        let status = Camera::authorization().await;
        auth.set(SharedString::from(format!("{status:?}")));
    });

    let _sub = stored(Some(Camera::on_devices_change(move |devices| {
        device_ids.set(SharedString::from(
            devices
                .iter()
                .map(|device| device.id.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ));
    })));

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "available:{};devices:{};auth:{}",
                        available.get(),
                        device_ids.get(),
                        auth.get()
                    )
                }))
                .child(
                    view()
                        .test_id("refresh")
                        .on_press(move || {
                            spawn(async move {
                                available.set(SharedString::from(format!(
                                    "{}",
                                    Camera::available().await
                                )));
                                auth.set(SharedString::from(format!(
                                    "{:?}",
                                    Camera::authorization().await
                                )));
                            });
                        })
                        .child(text("Refresh")),
                )
                .child(
                    view()
                        .test_id("request")
                        .on_press(move || {
                            spawn(async move {
                                auth.set(SharedString::from(format!(
                                    "{:?}",
                                    Camera::request_authorization().await
                                )));
                            });
                        })
                        .child(text("Request")),
                )
        })
}

#[test]
fn registered_nsh_fake_drives_camera_through_headless_call_fake() -> Result<(), String> {
    assert_eq!(FAKE_NAME, "nsh-camera-kit/camera");

    let mut app = Headless::start(EngineConfig {
        ui_sets: vec![nsh_camera_kit::registry()],
        ..EngineConfig::new(Root::of::<RegisteredFakeProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:available:true;devices:fake-back,fake-front;auth:NotDetermined")?;

    let webcam = CameraDevice::new(
        "usb-9",
        "Studio Cam",
        CameraFacing::External,
        Lens::External,
    )
    .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)]);
    let webcam_json = to_json(&webcam).map_err(|error| error.to_string())?;

    app.call_fake(FAKE_NAME, "plugDevice", &[webcam_json])?;
    app.wait_for("text:available:true;devices:fake-back,fake-front,usb-9;auth:NotDetermined")?;

    let removed = app.call_fake(FAKE_NAME, "unplugDevice", &[JsonValue::from("usb-9")])?;
    assert_eq!(removed, JsonValue::Bool(true));
    app.wait_for("text:available:true;devices:fake-back,fake-front;auth:NotDetermined")?;

    let missing = app.call_fake(FAKE_NAME, "unplugDevice", &[JsonValue::from("no-such")])?;
    assert_eq!(missing, JsonValue::Bool(false));

    app.call_fake(
        FAKE_NAME,
        "setRequestAuthorizationOutcome",
        &[JsonValue::from("denied")],
    )?;
    assert_eq!(
        app.call_fake(FAKE_NAME, "authorizationRequestCount", &[])?,
        JsonValue::from(0)
    );

    app.press("id:request")?;
    app.wait_for("text:available:true;devices:fake-back,fake-front;auth:Denied")?;
    assert_eq!(
        app.call_fake(FAKE_NAME, "authorizationRequestCount", &[])?,
        JsonValue::from(1)
    );

    app.call_fake(FAKE_NAME, "setAvailable", &[JsonValue::Bool(false)])?;
    app.call_fake(
        FAKE_NAME,
        "setAuthorization",
        &[JsonValue::from("undeclared")],
    )?;
    app.press("id:refresh")?;
    app.wait_for("text:available:false;devices:fake-back,fake-front;auth:Undeclared")?;

    app.call_fake(FAKE_NAME, "setDevices", &[JsonValue::Array(Vec::new())])?;
    app.wait_for("text:available:false;devices:;auth:Undeclared")?;

    app.call_fake(FAKE_NAME, "reset", &[])?;
    app.wait_for("text:available:false;devices:fake-back,fake-front;auth:Undeclared")?;
    app.press("id:refresh")?;
    app.wait_for("text:available:true;devices:fake-back,fake-front;auth:NotDetermined")?;
    assert_eq!(
        app.call_fake(FAKE_NAME, "authorizationRequestCount", &[])?,
        JsonValue::from(0)
    );

    let post_reset_webcam = CameraDevice::new(
        "usb-after-reset",
        "After Reset Cam",
        CameraFacing::External,
        Lens::External,
    );
    app.call_fake(
        FAKE_NAME,
        "plugDevice",
        &[to_json(&post_reset_webcam).map_err(|error| error.to_string())?],
    )?;
    app.wait_for(
        "text:available:true;devices:fake-back,fake-front,usb-after-reset;auth:NotDetermined",
    )?;

    assert!(app.call_fake(FAKE_NAME, "unknownMethod", &[]).is_err());

    drop(app);

    let typed = FakeCamera::empty();
    typed.set_authorization(Authorization::Restricted);
    let _guard = typed.install();
    let mut second = Headless::start(EngineConfig::new(Root::of::<RegisteredFakeProbe>()))
        .map_err(|error| error.to_string())?;
    second.wait_for("text:available:true;devices:;auth:Restricted")?;
    Ok(())
}

#[component]
fn RegisteredFakeSessionProbe() -> impl IntoElement {
    let session = CameraSession::new(CameraSessionConfig::new());
    let status = signal(SharedString::from("Idle"));
    let last_err = signal(SharedString::from("none"));
    let last_int = signal(SharedString::from("none"));

    let _s = stored(Some(session.on_state(move |ev| {
        status.set(SharedString::from(format!("{:?}", ev.state)));
    })));
    let _e = stored(Some(session.on_error(move |ev| {
        last_err.set(SharedString::from(format!("{}:{}", ev.code, ev.message)));
    })));
    let _i = stored(Some(session.on_interrupted(move |ev| {
        last_int.set(SharedString::from(format!(
            "{}:{:?}",
            ev.interrupted, ev.reason
        )));
    })));

    let start_session = session.clone();
    let stop_session = session.clone();
    let _keep = stored(session);

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            let start_session = start_session.clone();
            let stop_session = stop_session.clone();
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "s:{};e:{};i:{}",
                        status.get(),
                        last_err.get(),
                        last_int.get()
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
fn registered_nsh_fake_supports_session_errors_deferral_interruptions_and_inspection()
-> Result<(), String> {
    let mut app = Headless::start(EngineConfig {
        ui_sets: vec![nsh_camera_kit::registry()],
        ..EngineConfig::new(Root::of::<RegisteredFakeSessionProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:s:Idle;e:none;i:none")?;
    app.call_fake(FAKE_NAME, "setAuthorization", &[JsonValue::from("granted")])?;
    app.call_fake(
        FAKE_NAME,
        "setStartError",
        &[JsonValue::Object(
            [
                ("kind".to_owned(), JsonValue::from("io")),
                ("message".to_owned(), JsonValue::from("driver fault")),
            ]
            .into_iter()
            .collect(),
        )],
    )?;
    app.press("id:start")?;
    app.wait_for("text:s:Idle;e:EIO:driver fault;i:none")?;
    assert_eq!(
        app.call_fake(FAKE_NAME, "activeCaptures", &[])?,
        JsonValue::Array(Vec::new())
    );

    app.call_fake(FAKE_NAME, "setStartError", &[JsonValue::Null])?;
    app.call_fake(FAKE_NAME, "setDeferStarts", &[JsonValue::Bool(true)])?;
    app.press("id:start")?;
    app.wait_for("text:s:Starting;e:EIO:driver fault;i:none")?;
    assert_eq!(
        app.call_fake(FAKE_NAME, "pendingStartCount", &[])?,
        JsonValue::from(1)
    );
    assert_eq!(
        app.call_fake(FAKE_NAME, "completeNextStart", &[])?,
        JsonValue::Bool(true)
    );
    app.wait_for("text:s:Running;e:EIO:driver fault;i:none")?;
    let active = app.call_fake(FAKE_NAME, "activeCaptures", &[])?;
    assert_eq!(active.as_array().map(Vec::len), Some(1));

    app.call_fake(
        FAKE_NAME,
        "injectInterruption",
        &[JsonValue::from("system")],
    )?;
    app.wait_for("text:s:Interrupted;e:EIO:driver fault;i:true:System")?;
    app.call_fake(FAKE_NAME, "endInterruption", &[JsonValue::from("system")])?;
    app.wait_for("text:s:Running;e:EIO:driver fault;i:false:System")?;

    app.call_fake(
        FAKE_NAME,
        "injectSessionError",
        &[
            JsonValue::from("fake-back"),
            JsonValue::Object(
                [
                    ("kind".to_owned(), JsonValue::from("io")),
                    ("message".to_owned(), JsonValue::from("pipeline crashed")),
                ]
                .into_iter()
                .collect(),
            ),
        ],
    )?;
    app.wait_for("text:s:Idle;e:EIO:pipeline crashed;i:false:System")?;
    assert_eq!(
        app.call_fake(FAKE_NAME, "activeCaptures", &[])?,
        JsonValue::Array(Vec::new())
    );

    Ok(())
}
