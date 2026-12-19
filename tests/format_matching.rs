use nsh_camera_kit::{
    CameraDevice, CameraErrorKind, CameraFacing, CameraFormat, CameraSessionConfig, ENOENT,
    ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_UNSUPPORTED, Lens, Resolution, select_camera_format,
};
use proptest::prelude::*;

fn sample_devices() -> Vec<CameraDevice> {
    vec![
        CameraDevice::new("rear-wide", "Rear Wide", CameraFacing::Back, Lens::Wide)
            .with_default(false)
            .with_formats(vec![
                CameraFormat::new(1920, 1080, 15.0, 30.0),
                CameraFormat::new(1280, 720, 15.0, 60.0),
            ]),
        CameraDevice::new(
            "rear-multi",
            "Rear MultiCam",
            CameraFacing::Back,
            Lens::MultiCam,
        )
        .with_default(true)
        .with_formats(vec![
            CameraFormat::new(3840, 2160, 1.0, 30.0),
            CameraFormat::new(1920, 1080, 1.0, 60.0),
        ]),
        CameraDevice::new(
            "rear-tele",
            "Rear Telephoto",
            CameraFacing::Back,
            Lens::Telephoto,
        )
        .with_formats(vec![CameraFormat::new(1920, 1080, 15.0, 30.0)]),
        CameraDevice::new("front-wide", "Front Wide", CameraFacing::Front, Lens::Wide)
            .with_formats(vec![CameraFormat::new(1280, 720, 15.0, 30.0)]),
    ]
}

#[test]
fn explicit_device_id_missing_returns_enoent_and_empty_devices_returns_unavailable() {
    let devices = sample_devices();
    let missing = CameraSessionConfig::new().with_device_id("does-not-exist");
    let err = select_camera_format(&devices, &missing).unwrap_err();
    assert_eq!(err.kind(), CameraErrorKind::DeviceNotFound);
    assert_eq!(err.code(), ENOENT);

    let err_empty = select_camera_format(&[], &CameraSessionConfig::new()).unwrap_err();
    assert_eq!(err_empty.kind(), CameraErrorKind::Unavailable);
    assert_eq!(err_empty.code(), ERR_FEATURE_UNAVAILABLE_ON_PLATFORM);

    let err_explicit_empty = select_camera_format(&[], &missing).unwrap_err();
    assert_eq!(err_explicit_empty.kind(), CameraErrorKind::DeviceNotFound);
    assert_eq!(err_explicit_empty.code(), ENOENT);
}

#[test]
fn constraint_matching_resolves_facing_lens_resolution_and_fps() {
    let devices = sample_devices();

    let default_pick = select_camera_format(&devices, &CameraSessionConfig::new()).unwrap();
    assert_eq!(default_pick.device.id, "rear-multi");
    assert_eq!(
        default_pick.format,
        CameraFormat::new(3840, 2160, 1.0, 30.0)
    );
    assert_eq!(default_pick.fps, 30.0);

    let front_pick = select_camera_format(
        &devices,
        &CameraSessionConfig::new().with_facing(CameraFacing::Front),
    )
    .unwrap();
    assert_eq!(front_pick.device.id, "front-wide");
    assert_eq!(front_pick.format, CameraFormat::new(1280, 720, 15.0, 30.0));

    let tele_pick = select_camera_format(
        &devices,
        &CameraSessionConfig::new()
            .with_facing(CameraFacing::Back)
            .with_lens(Lens::Telephoto),
    )
    .unwrap();
    assert_eq!(tele_pick.device.id, "rear-tele");

    let high_fps_720 = select_camera_format(
        &devices,
        &CameraSessionConfig::new()
            .with_device_id("rear-wide")
            .with_target_resolution(Resolution::new(1280, 720))
            .with_target_fps(60.0),
    )
    .unwrap();
    assert_eq!(high_fps_720.device.id, "rear-wide");
    assert_eq!(
        high_fps_720.format,
        CameraFormat::new(1280, 720, 15.0, 60.0)
    );
    assert_eq!(high_fps_720.fps, 60.0);

    let clamped_fps = select_camera_format(
        &devices,
        &CameraSessionConfig::new()
            .with_device_id("front-wide")
            .with_target_fps(120.0),
    )
    .unwrap();
    assert_eq!(clamped_fps.fps, 30.0);
}

#[test]
fn explicit_format_and_fps_bypass_constraint_heuristics_and_reject_unsupported() {
    let devices = sample_devices();
    let exact = CameraFormat::new(1920, 1080, 1.0, 60.0);

    let resolved = select_camera_format(
        &devices,
        &CameraSessionConfig::new()
            .with_device_id("rear-multi")
            .with_target_resolution(Resolution::new(3840, 2160))
            .with_target_fps(30.0)
            .with_format(exact)
            .with_fps(24.0),
    )
    .unwrap();
    assert_eq!(resolved.device.id, "rear-multi");
    assert_eq!(resolved.format, exact);
    assert_eq!(resolved.fps, 24.0);

    let unsupported_format = select_camera_format(
        &devices,
        &CameraSessionConfig::new()
            .with_device_id("front-wide")
            .with_format(exact),
    )
    .unwrap_err();
    assert_eq!(unsupported_format.kind(), CameraErrorKind::Unsupported);
    assert_eq!(unsupported_format.code(), ERR_UNSUPPORTED);

    let resolved_without_id = select_camera_format(
        &devices,
        &CameraSessionConfig::new()
            .with_format(CameraFormat::new(1280, 720, 15.0, 60.0))
            .with_fps(48.0),
    )
    .unwrap();
    assert_eq!(resolved_without_id.device.id, "rear-wide");
    assert_eq!(
        resolved_without_id.format,
        CameraFormat::new(1280, 720, 15.0, 60.0)
    );
    assert_eq!(resolved_without_id.fps, 48.0);

    let unsupported_fps = select_camera_format(
        &devices,
        &CameraSessionConfig::new()
            .with_device_id("rear-multi")
            .with_format(exact)
            .with_fps(120.0),
    )
    .unwrap_err();
    assert_eq!(unsupported_fps.kind(), CameraErrorKind::Unsupported);
    assert_eq!(unsupported_fps.code(), ERR_UNSUPPORTED);
}

fn arb_facing() -> impl Strategy<Value = CameraFacing> {
    prop_oneof![
        Just(CameraFacing::Back),
        Just(CameraFacing::Front),
        Just(CameraFacing::External),
        Just(CameraFacing::Unknown),
    ]
}

fn arb_lens() -> impl Strategy<Value = Lens> {
    prop_oneof![
        Just(Lens::UltraWide),
        Just(Lens::Wide),
        Just(Lens::Telephoto),
        Just(Lens::MultiCam),
        Just(Lens::External),
        Just(Lens::Unknown),
    ]
}

fn arb_format() -> impl Strategy<Value = CameraFormat> {
    (
        prop_oneof![
            Just(320u32),
            Just(640),
            Just(1280),
            Just(1920),
            Just(3840),
            160u32..4096
        ],
        prop_oneof![
            Just(240u32),
            Just(480),
            Just(720),
            Just(1080),
            Just(2160),
            120u32..2160
        ],
        1u32..=60,
        0u32..=180,
    )
        .prop_map(|(w, h, min_i, extra)| {
            CameraFormat::new(w, h, f64::from(min_i), f64::from(min_i + extra))
        })
}

fn arb_device(index: usize) -> impl Strategy<Value = CameraDevice> {
    (
        arb_facing(),
        arb_lens(),
        any::<bool>(),
        prop::collection::vec(arb_format(), 1..=6),
    )
        .prop_map(move |(facing, lens, is_default, formats)| {
            CameraDevice::new(
                format!("dev-{index}"),
                format!("Camera {index}"),
                facing,
                lens,
            )
            .with_default(is_default)
            .with_formats(formats)
        })
}

fn arb_devices() -> impl Strategy<Value = Vec<CameraDevice>> {
    (1usize..=5).prop_flat_map(|count| {
        let strategies: Vec<_> = (0..count).map(arb_device).collect();
        strategies
    })
}

proptest! {
    #[test]
    fn constraint_matcher_always_selects_real_format_with_clamped_fps_and_is_permutation_invariant(
        devices in arb_devices(),
        facing in prop::option::of(arb_facing()),
        lens in prop::option::of(arb_lens()),
        target_res in prop::option::of((160u32..4096, 120u32..2160).prop_map(|(w, h)| Resolution::new(w, h))),
        target_fps in prop::option::of(1u32..=240),
    ) {
        let mut config = CameraSessionConfig::new();
        if let Some(facing) = facing {
            config = config.with_facing(facing);
        }
        if let Some(lens) = lens {
            config = config.with_lens(lens);
        }
        if let Some(res) = target_res {
            config = config.with_target_resolution(res);
        }
        if let Some(fps) = target_fps {
            config = config.with_target_fps(f64::from(fps));
        }

        let resolved = select_camera_format(&devices, &config).unwrap();
        prop_assert!(devices.contains(&resolved.device));
        prop_assert!(resolved.device.formats.contains(&resolved.format));
        prop_assert!(resolved.fps >= resolved.format.min_fps);
        prop_assert!(resolved.fps <= resolved.format.max_fps);

        if let Some(wanted_facing) = facing
            && devices
                .iter()
                .any(|d| !d.formats.is_empty() && d.facing == wanted_facing)
        {
            prop_assert_eq!(resolved.device.facing, wanted_facing);
        }
        if let Some(wanted_lens) = lens {
            let matching_both = devices.iter().any(|d| {
                !d.formats.is_empty()
                    && d.lens == wanted_lens
                    && facing.is_none_or(|f| d.facing == f)
            });
            if matching_both {
                prop_assert_eq!(resolved.device.lens, wanted_lens);
            }
        }

        let mut reversed = devices.clone();
        reversed.reverse();
        for device in &mut reversed {
            device.formats.reverse();
        }
        let resolved_reversed = select_camera_format(&reversed, &config).unwrap();
        prop_assert_eq!(resolved.device.id, resolved_reversed.device.id);
        prop_assert_eq!(resolved.format, resolved_reversed.format);
        prop_assert_eq!(resolved.fps.to_bits(), resolved_reversed.fps.to_bits());
    }

    #[test]
    fn exact_resolution_and_fps_match_always_wins_on_device(
        formats in prop::collection::vec(arb_format(), 1..=8),
        pick_idx in any::<prop::sample::Index>(),
        fps_frac in 0.0f64..=1.0,
    ) {
        let chosen = formats[pick_idx.index(formats.len())];
        let target_fps = chosen.min_fps + (chosen.max_fps - chosen.min_fps) * fps_frac;
        let device = CameraDevice::new("cam-0", "Cam", CameraFacing::Back, Lens::Wide)
            .with_formats(formats);
        let config = CameraSessionConfig::new()
            .with_device_id("cam-0")
            .with_target_resolution(Resolution::new(chosen.width, chosen.height))
            .with_target_fps(target_fps);

        let resolved = select_camera_format(&[device], &config).unwrap();
        prop_assert_eq!(resolved.format.width, chosen.width);
        prop_assert_eq!(resolved.format.height, chosen.height);
        prop_assert!(resolved.format.min_fps <= target_fps && target_fps <= resolved.format.max_fps);
        prop_assert_eq!(resolved.fps.to_bits(), target_fps.to_bits());
    }

    #[test]
    fn explicit_format_and_fps_always_bypass_conflicting_constraints(
        formats in prop::collection::vec(arb_format(), 1..=8),
        pick_idx in any::<prop::sample::Index>(),
        fps_frac in 0.0f64..=1.0,
        noise_w in 160u32..4096,
        noise_h in 120u32..2160,
        noise_fps in 1u32..=240,
    ) {
        let explicit = formats[pick_idx.index(formats.len())];
        let explicit_fps = explicit.min_fps + (explicit.max_fps - explicit.min_fps) * fps_frac;
        let device = CameraDevice::new("cam-0", "Cam", CameraFacing::Back, Lens::Wide)
            .with_formats(formats);
        let config = CameraSessionConfig::new()
            .with_device_id("cam-0")
            .with_target_resolution(Resolution::new(noise_w, noise_h))
            .with_target_fps(f64::from(noise_fps))
            .with_format(explicit)
            .with_fps(explicit_fps);

        let resolved = select_camera_format(&[device], &config).unwrap();
        prop_assert_eq!(resolved.format, explicit);
        prop_assert_eq!(resolved.fps.to_bits(), explicit_fps.to_bits());
    }
}
