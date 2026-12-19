use nsh_camera_kit::{
    Authorization, Camera, CameraDevice, CameraFacing, CameraFormat, FAKE_NAME, FakeCamera, Lens,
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
