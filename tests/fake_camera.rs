use std::cell::RefCell;
use std::rc::Rc;

use nsh_camera_kit::{
    Authorization, Camera, CameraDevice, CameraFacing, CameraFormat, ExposureBiasRange, FakeCamera,
    Lens,
};
use nsh_core::platform::{Idiom, Os};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Environment, Points, Root, Size};
use nsh_testing::Headless;

#[component]
fn DiscoveryProbe() -> impl IntoElement {
    let summary = signal(SharedString::from("loading"));
    spawn(async move {
        let available = Camera::available().await;
        let devices = Camera::devices().await;
        let formatted: Vec<String> = devices
            .iter()
            .map(|device| {
                let ev = device
                    .exposure_bias_range
                    .map(|range| format!("{}..{}", range.min, range.max))
                    .unwrap_or_else(|| "none".to_owned());
                let switch = device
                    .optical_zoom_switch_factors
                    .iter()
                    .map(|factor| format!("{factor}"))
                    .collect::<Vec<_>>()
                    .join("+");
                let formats = device
                    .formats
                    .iter()
                    .map(|fmt| format!("{}x{}@{}-{}", fmt.width, fmt.height, fmt.min_fps, fmt.max_fps))
                    .collect::<Vec<_>>()
                    .join(";");
                format!(
                    "{}|{}|{:?}|{:?}|default={}|torch={}/{}|zoom={}..{}[{}]|focus={}|exp={}|ev={}|stab={}|fmt={}",
                    device.id,
                    device.label,
                    device.facing,
                    device.lens,
                    device.is_default,
                    device.has_torch,
                    device.supports_torch_level,
                    device.min_zoom,
                    device.max_zoom,
                    switch,
                    device.supports_focus_point,
                    device.supports_exposure_point,
                    ev,
                    device.supports_stabilization,
                    formats,
                )
            })
            .collect();
        summary.set(SharedString::from(format!(
            "available:{available};count:{};devices:{}",
            devices.len(),
            formatted.join(",")
        )));
    });
    nsh_core::element::desktop::window()
        .id("main")
        .content(move || view().flex_1().child(text(summary)))
}

#[test]
fn fake_camera_exposes_availability_and_full_device_metadata_in_headless() -> Result<(), String> {
    let fake = FakeCamera::empty();
    fake.set_devices(vec![
        CameraDevice::new(
            "rear-tri",
            "Back Triple Camera",
            CameraFacing::Back,
            Lens::MultiCam,
        )
        .with_default(true)
        .with_torch(true)
        .with_torch_level(true)
        .with_zoom_range(0.5, 15.0)
        .with_optical_zoom_switch_factors(vec![1.0, 3.0])
        .with_focus_point(true)
        .with_exposure_point(true)
        .with_exposure_bias_range(Some(ExposureBiasRange::new(-8.0, 8.0)))
        .with_stabilization(true)
        .with_formats(vec![
            CameraFormat::new(1920, 1080, 1.0, 60.0),
            CameraFormat::new(3840, 2160, 1.0, 30.0),
        ]),
        CameraDevice::new(
            "usb-1",
            "Desk Webcam",
            CameraFacing::External,
            Lens::External,
        )
        .with_zoom_range(1.0, 1.0)
        .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
    ]);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<DiscoveryProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for(
        "text:available:true;count:2;devices:\
         rear-tri|Back Triple Camera|Back|MultiCam|default=true|torch=true/true|zoom=0.5..15[1+3]|focus=true|exp=true|ev=-8..8|stab=true|fmt=1920x1080@1-60;3840x2160@1-30,\
         usb-1|Desk Webcam|External|External|default=false|torch=false/false|zoom=1..1[]|focus=false|exp=false|ev=none|stab=false|fmt=1280x720@15-30",
    )?;
    Ok(())
}

#[test]
fn unsupported_surfaces_remain_unavailable_even_when_fake_camera_is_attached() -> Result<(), String>
{
    let fake = FakeCamera::new();
    let unsupported = [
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

    for environment in unsupported {
        let mut app = Headless::start(EngineConfig {
            environment,
            context: fake.engine_context(),
            ..EngineConfig::new(Root::of::<DiscoveryProbe>())
        })
        .map_err(|error| error.to_string())?;
        app.wait_for("text:available:false;count:0;devices:")?;
    }

    Ok(())
}

#[component]
fn HotplugProbe() -> impl IntoElement {
    let ids = signal(SharedString::from("init"));
    let updates = signal(0_u32);
    let refreshed = signal(SharedString::from("none"));

    spawn(async move {
        let initial = Camera::devices().await;
        let joined = initial
            .iter()
            .map(|device| format!("{}({})", device.id, device.label))
            .collect::<Vec<_>>()
            .join(",");
        ids.set(SharedString::from(joined));
    });

    let subscription = stored(Some(Camera::on_devices_change(move |devices| {
        let joined = devices
            .iter()
            .map(|device| format!("{}({})", device.id, device.label))
            .collect::<Vec<_>>()
            .join(",");
        ids.set(SharedString::from(joined));
        updates.update(|count| *count += 1);
    })));

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            view()
                .flex_1()
                .child(text(move || {
                    format!("updates:{};ids:{}", updates.get(), ids.get())
                }))
                .child(text(move || format!("refreshed:{}", refreshed.get())))
                .child(
                    view()
                        .test_id("unsubscribe")
                        .on_press(move || {
                            subscription.with(|slot| {
                                if let Some(sub) = slot.take() {
                                    sub.unsubscribe();
                                }
                            });
                        })
                        .child(text("Unsubscribe")),
                )
                .child(
                    view()
                        .test_id("refresh")
                        .on_press(move || {
                            spawn(async move {
                                let latest = Camera::devices().await;
                                let joined = latest
                                    .iter()
                                    .map(|device| device.id.as_str())
                                    .collect::<Vec<_>>()
                                    .join(",");
                                refreshed.set(SharedString::from(joined));
                            });
                        })
                        .child(text("Refresh")),
                )
        })
}

#[test]
fn hotplug_plug_unplug_and_unsubscribe_updates_rust_component_in_headless() -> Result<(), String> {
    let fake = FakeCamera::empty();
    fake.set_devices(vec![
        CameraDevice::new("built-in", "Built-in Wide", CameraFacing::Front, Lens::Wide)
            .with_default(true),
    ]);

    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<HotplugProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:updates:0;ids:built-in(Built-in Wide)")?;

    fake.plug_device(CameraDevice::new(
        "usb-1",
        "USB Cam",
        CameraFacing::External,
        Lens::External,
    ));
    app.wait_for("text:updates:1;ids:built-in(Built-in Wide),usb-1(USB Cam)")?;

    fake.plug_device(CameraDevice::new(
        "usb-1",
        "USB Cam Pro",
        CameraFacing::External,
        Lens::External,
    ));
    app.wait_for("text:updates:2;ids:built-in(Built-in Wide),usb-1(USB Cam Pro)")?;

    assert!(!fake.unplug_device("missing-id"));
    assert!(fake.unplug_device("usb-1"));
    app.wait_for("text:updates:3;ids:built-in(Built-in Wide)")?;

    app.press("id:unsubscribe")?;
    fake.plug_device(CameraDevice::new(
        "usb-2",
        "Second USB Cam",
        CameraFacing::External,
        Lens::External,
    ));
    app.press("id:refresh")?;
    app.wait_for("text:refreshed:built-in,usb-2")?;
    assert!(app.screen().shows("updates:3;ids:built-in(Built-in Wide)"));
    Ok(())
}

#[test]
fn hotplug_subscription_works_outside_engine_and_stops_on_unsubscribe() {
    let fake = FakeCamera::empty();
    let _guard = fake.enter();

    let seen: Rc<RefCell<Vec<Vec<String>>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    let subscription = Camera::on_devices_change(move |devices| {
        sink.borrow_mut()
            .push(devices.into_iter().map(|device| device.id).collect());
    });

    fake.plug_device(CameraDevice::new(
        "cam-1",
        "Cam 1",
        CameraFacing::External,
        Lens::External,
    ));
    assert_eq!(seen.borrow().as_slice(), &[vec!["cam-1".to_owned()]]);

    subscription.unsubscribe();
    fake.plug_device(CameraDevice::new(
        "cam-2",
        "Cam 2",
        CameraFacing::External,
        Lens::External,
    ));
    assert_eq!(seen.borrow().len(), 1);
}

#[component]
fn AuthorizationProbe() -> impl IntoElement {
    let status = signal(SharedString::from("init"));
    let requested = signal(SharedString::from("none"));
    let reads = signal(0_u32);
    let requests = signal(0_u32);

    spawn(async move {
        let initial = Camera::authorization().await;
        status.set(SharedString::from(format!("{initial:?}")));
        reads.update(|count| *count += 1);
    });

    nsh_core::element::desktop::window()
        .id("main")
        .content(move || {
            view()
                .flex_1()
                .child(text(move || {
                    format!(
                        "auth:{};reads:{};requested:{};requests:{}",
                        status.get(),
                        reads.get(),
                        requested.get(),
                        requests.get()
                    )
                }))
                .child(
                    view()
                        .test_id("read-auth")
                        .on_press(move || {
                            spawn(async move {
                                let current = Camera::authorization().await;
                                status.set(SharedString::from(format!("{current:?}")));
                                reads.update(|count| *count += 1);
                            });
                        })
                        .child(text("Read Auth")),
                )
                .child(
                    view()
                        .test_id("request-auth")
                        .on_press(move || {
                            spawn(async move {
                                let next = Camera::request_authorization().await;
                                requested.set(SharedString::from(format!("{next:?}")));
                                status.set(SharedString::from(format!("{next:?}")));
                                requests.update(|count| *count += 1);
                            });
                        })
                        .child(text("Request Auth")),
                )
        })
}

#[test]
fn authorization_is_side_effect_free_on_read_and_transitions_explicitly_in_headless()
-> Result<(), String> {
    let fake = FakeCamera::new();
    let mut app = Headless::start(EngineConfig {
        context: fake.engine_context(),
        ..EngineConfig::new(Root::of::<AuthorizationProbe>())
    })
    .map_err(|error| error.to_string())?;

    app.wait_for("text:auth:NotDetermined;reads:1;requested:none;requests:0")?;
    app.press("id:read-auth")?;
    app.wait_for("text:auth:NotDetermined;reads:2;requested:none;requests:0")?;
    assert_eq!(fake.authorization(), Authorization::NotDetermined);
    assert_eq!(fake.authorization_request_count(), 0);

    app.press("id:request-auth")?;
    app.wait_for("text:auth:Granted;reads:2;requested:Granted;requests:1")?;
    assert_eq!(fake.authorization(), Authorization::Granted);
    assert_eq!(fake.authorization_request_count(), 1);

    let transitions = [
        Authorization::Denied,
        Authorization::Restricted,
        Authorization::Undeclared,
        Authorization::Unavailable,
        Authorization::Granted,
    ];
    for (index, outcome) in transitions.into_iter().enumerate() {
        fake.set_authorization(Authorization::NotDetermined);
        fake.set_request_authorization_outcome(outcome);
        app.press("id:request-auth")?;
        let expected_requests = index + 2;
        app.wait_for(&format!(
            "text:auth:{outcome:?};reads:2;requested:{outcome:?};requests:{expected_requests}"
        ))?;
        assert_eq!(fake.authorization(), outcome);
    }

    let mut last_requested = Authorization::Granted;
    fake.set_request_authorization_outcome(Authorization::Granted);
    for (index, terminal) in [
        Authorization::Granted,
        Authorization::Denied,
        Authorization::Restricted,
        Authorization::Undeclared,
        Authorization::Unavailable,
    ]
    .into_iter()
    .enumerate()
    {
        fake.set_authorization(terminal);
        app.press("id:read-auth")?;
        let expected_reads = index + 3;
        let current_requests = index + 6;
        app.wait_for(&format!(
            "text:auth:{terminal:?};reads:{expected_reads};requested:{last_requested:?};requests:{current_requests}"
        ))?;

        app.press("id:request-auth")?;
        let expected_requests = index + 7;
        app.wait_for(&format!(
            "text:auth:{terminal:?};reads:{expected_reads};requested:{terminal:?};requests:{expected_requests}"
        ))?;
        assert_eq!(fake.authorization(), terminal);
        last_requested = terminal;
    }

    Ok(())
}

#[test]
fn authorization_is_unavailable_on_unsupported_surfaces_even_with_fake_camera() -> Result<(), String>
{
    let fake = FakeCamera::new();
    fake.set_authorization(Authorization::Granted);

    let unsupported = [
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

    for environment in unsupported {
        let mut app = Headless::start(EngineConfig {
            environment,
            context: fake.engine_context(),
            ..EngineConfig::new(Root::of::<AuthorizationProbe>())
        })
        .map_err(|error| error.to_string())?;
        app.wait_for("text:auth:Unavailable;reads:1;requested:none;requests:0")?;
        app.press("id:request-auth")?;
        app.wait_for("text:auth:Unavailable;reads:1;requested:Unavailable;requests:1")?;
    }
    assert_eq!(fake.authorization_request_count(), 0);
    Ok(())
}
