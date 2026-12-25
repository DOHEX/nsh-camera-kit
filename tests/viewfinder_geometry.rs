use nsh_camera_kit::{
    CameraErrorKind, CameraFacing, CameraViewFit, CameraViewMirror, EINVAL, FramePoint, FrameRect,
    NormalizedPoint, Rotation, ViewPoint, ViewRect, ViewfinderGeometry,
};
use proptest::prelude::*;

const EPS: f64 = 1e-6;

fn approx_eq(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol
}

fn rotation_strategy() -> impl Strategy<Value = Rotation> {
    prop_oneof![
        Just(Rotation::Upright),
        Just(Rotation::Clockwise90),
        Just(Rotation::Clockwise180),
        Just(Rotation::Clockwise270),
    ]
}

fn fit_strategy() -> impl Strategy<Value = CameraViewFit> {
    prop_oneof![Just(CameraViewFit::Cover), Just(CameraViewFit::Contain)]
}

#[test]
fn geometry_rejects_non_positive_or_non_finite_dimensions() {
    for (vw, vh, fw, fh) in [
        (0.0, 100.0, 640, 480),
        (100.0, 0.0, 640, 480),
        (-10.0, 100.0, 640, 480),
        (f64::NAN, 100.0, 640, 480),
        (100.0, f64::INFINITY, 640, 480),
        (100.0, 100.0, 0, 480),
        (100.0, 100.0, 640, 0),
    ] {
        let error = ViewfinderGeometry::new(
            vw,
            vh,
            fw,
            fh,
            Rotation::Upright,
            CameraViewFit::Cover,
            false,
        )
        .unwrap_err();
        assert_eq!(error.kind(), CameraErrorKind::InvalidArgument);
        assert_eq!(error.code(), EINVAL);
    }
}

#[test]
fn mirror_policy_resolves_auto_on_and_off() {
    assert!(CameraViewMirror::Auto.resolve(Some(CameraFacing::Front)));
    assert!(!CameraViewMirror::Auto.resolve(Some(CameraFacing::Back)));
    assert!(!CameraViewMirror::Auto.resolve(Some(CameraFacing::External)));
    assert!(!CameraViewMirror::Auto.resolve(Some(CameraFacing::Unknown)));
    assert!(!CameraViewMirror::Auto.resolve(None));

    assert!(CameraViewMirror::On.resolve(Some(CameraFacing::Back)));
    assert!(CameraViewMirror::On.resolve(None));

    assert!(!CameraViewMirror::Off.resolve(Some(CameraFacing::Front)));
    assert!(!CameraViewMirror::Off.resolve(None));
}

#[test]
fn contain_landscape_frame_in_square_view_computes_exact_letterbox_and_corners() {
    let geo = ViewfinderGeometry::new(
        400.0,
        400.0,
        1920,
        1080,
        Rotation::Upright,
        CameraViewFit::Contain,
        false,
    )
    .unwrap();

    assert_eq!(geo.upright_frame_size(), (1920, 1080));
    assert_eq!(geo.content_rect, ViewRect::new(0.0, 87.5, 400.0, 225.0));

    let top_left = geo
        .normalized_to_view(NormalizedPoint::new(0.0, 0.0))
        .unwrap();
    assert!(approx_eq(top_left.x, 0.0, EPS));
    assert!(approx_eq(top_left.y, 87.5, EPS));

    let bottom_right = geo
        .normalized_to_view(NormalizedPoint::new(1.0, 1.0))
        .unwrap();
    assert!(approx_eq(bottom_right.x, 400.0, EPS));
    assert!(approx_eq(bottom_right.y, 312.5, EPS));

    let center = geo.view_to_frame(ViewPoint::new(200.0, 200.0)).unwrap();
    assert!(approx_eq(center.x, 960.0, EPS));
    assert!(approx_eq(center.y, 540.0, EPS));

    let in_letterbox = geo.view_to_normalized(ViewPoint::new(200.0, 10.0)).unwrap();
    assert!(in_letterbox.y < 0.0);
    assert!(!geo.contains_view_point(ViewPoint::new(200.0, 10.0)));
    assert!(geo.contains_view_point(ViewPoint::new(200.0, 200.0)));

    let clamped = geo
        .view_to_normalized_clamped(ViewPoint::new(200.0, 10.0))
        .unwrap();
    assert!(approx_eq(clamped.x, 0.5, EPS));
    assert!(approx_eq(clamped.y, 0.0, EPS));
}

#[test]
fn cover_portrait_view_with_clockwise90_frame_and_mirroring_matches_worked_examples() {
    let unmirrored = ViewfinderGeometry::new(
        300.0,
        600.0,
        1920,
        1080,
        Rotation::Clockwise90,
        CameraViewFit::Cover,
        false,
    )
    .unwrap();

    assert_eq!(unmirrored.upright_frame_size(), (1080, 1920));
    assert_eq!(
        unmirrored.content_rect,
        ViewRect::new(-18.75, 0.0, 337.5, 600.0)
    );

    let top_left_frame = unmirrored.view_to_frame(ViewPoint::new(0.0, 0.0)).unwrap();
    assert!(approx_eq(top_left_frame.x, 0.0, EPS));
    assert!(approx_eq(top_left_frame.y, 1020.0, EPS));
    assert!(unmirrored.contains_view_point(ViewPoint::new(0.0, 0.0)));
    assert!(unmirrored.contains_view_point(ViewPoint::new(300.0, 600.0)));
    assert!(!unmirrored.contains_view_point(ViewPoint::new(-5.0, 100.0)));
    assert!(!unmirrored.contains_view_point(ViewPoint::new(305.0, 100.0)));

    let mirrored = ViewfinderGeometry::new(
        300.0,
        600.0,
        1920,
        1080,
        Rotation::Clockwise90,
        CameraViewFit::Cover,
        true,
    )
    .unwrap();

    let mirrored_top_left = mirrored.view_to_frame(ViewPoint::new(0.0, 0.0)).unwrap();
    assert!(approx_eq(mirrored_top_left.x, 0.0, EPS));
    assert!(approx_eq(mirrored_top_left.y, 60.0, EPS));
}

#[test]
fn all_four_rotations_map_frame_origin_to_expected_upright_corner() {
    let cases = [
        (Rotation::Upright, 0.0, 0.0),
        (Rotation::Clockwise90, 100.0, 0.0),
        (Rotation::Clockwise180, 100.0, 100.0),
        (Rotation::Clockwise270, 0.0, 100.0),
    ];
    for (rotation, expected_x, expected_y) in cases {
        let geo = ViewfinderGeometry::new(
            100.0,
            100.0,
            200,
            200,
            rotation,
            CameraViewFit::Contain,
            false,
        )
        .unwrap();
        let projected = geo.frame_to_view(FramePoint::new(0.0, 0.0)).unwrap();
        assert!(
            approx_eq(projected.x, expected_x, EPS) && approx_eq(projected.y, expected_y, EPS),
            "rotation {rotation:?}: expected ({expected_x}, {expected_y}), got {projected:?}"
        );
    }
}

#[test]
fn frame_rect_to_view_projects_rotated_and_mirrored_bounding_box() {
    let geo = ViewfinderGeometry::new(
        100.0,
        200.0,
        400,
        200,
        Rotation::Clockwise90,
        CameraViewFit::Contain,
        false,
    )
    .unwrap();

    let mapped = geo
        .frame_rect_to_view(FrameRect::new(0, 0, 200, 100))
        .unwrap();
    assert!(approx_eq(mapped.x, 50.0, EPS));
    assert!(approx_eq(mapped.y, 0.0, EPS));
    assert!(approx_eq(mapped.width, 50.0, EPS));
    assert!(approx_eq(mapped.height, 100.0, EPS));

    let mirrored = ViewfinderGeometry::new(
        100.0,
        200.0,
        400,
        200,
        Rotation::Clockwise90,
        CameraViewFit::Contain,
        true,
    )
    .unwrap();
    let mirrored_mapped = mirrored
        .frame_rect_to_view(FrameRect::new(0, 0, 200, 100))
        .unwrap();
    assert!(approx_eq(mirrored_mapped.x, 0.0, EPS));
    assert!(approx_eq(mirrored_mapped.y, 0.0, EPS));
    assert!(approx_eq(mirrored_mapped.width, 50.0, EPS));
    assert!(approx_eq(mirrored_mapped.height, 100.0, EPS));
}

#[test]
fn view_rect_to_frame_projects_clamps_and_rejects_empty_or_outside_rects() {
    let contain = ViewfinderGeometry::new(
        100.0,
        200.0,
        400,
        200,
        Rotation::Clockwise90,
        CameraViewFit::Contain,
        false,
    )
    .unwrap();

    assert_eq!(
        contain.view_rect_to_frame(ViewRect::new(50.0, 0.0, 50.0, 100.0)),
        Some(FrameRect::new(0, 0, 200, 100))
    );

    let mirrored = ViewfinderGeometry::new(
        100.0,
        200.0,
        400,
        200,
        Rotation::Clockwise90,
        CameraViewFit::Contain,
        true,
    )
    .unwrap();
    assert_eq!(
        mirrored.view_rect_to_frame(ViewRect::new(0.0, 0.0, 50.0, 100.0)),
        Some(FrameRect::new(0, 0, 200, 100))
    );

    let letterboxed = ViewfinderGeometry::new(
        400.0,
        400.0,
        1920,
        1080,
        Rotation::Upright,
        CameraViewFit::Contain,
        false,
    )
    .unwrap();
    assert_eq!(
        letterboxed.view_rect_to_frame(ViewRect::new(0.0, 0.0, 400.0, 50.0)),
        None
    );
    assert_eq!(
        letterboxed.view_rect_to_frame(ViewRect::new(-100.0, 0.0, 600.0, 400.0)),
        Some(FrameRect::new(0, 0, 1920, 1080))
    );
    assert_eq!(
        letterboxed.view_rect_to_frame(ViewRect::new(10.0, 100.0, 0.0, 50.0)),
        None
    );
    assert_eq!(
        letterboxed.view_rect_to_frame(ViewRect::new(f64::NAN, 100.0, 50.0, 50.0)),
        None
    );
}

#[test]
fn projection_rejects_non_finite_points() {
    let geo = ViewfinderGeometry::new(
        320.0,
        240.0,
        640,
        480,
        Rotation::Upright,
        CameraViewFit::Cover,
        false,
    )
    .unwrap();

    assert!(
        geo.view_to_normalized(ViewPoint::new(f64::NAN, 10.0))
            .is_none()
    );
    assert!(
        geo.normalized_to_view(NormalizedPoint::new(0.5, f64::INFINITY))
            .is_none()
    );
    assert!(
        geo.frame_to_view(FramePoint::new(f64::NEG_INFINITY, 0.0))
            .is_none()
    );
    assert!(geo.view_to_frame(ViewPoint::new(10.0, f64::NAN)).is_none());
}

proptest! {
    #[test]
    fn round_trip_precision_and_bounds_invariants(
        view_width in 10.0_f64..4000.0,
        view_height in 10.0_f64..4000.0,
        frame_width in 16_u32..4096,
        frame_height in 16_u32..4096,
        rotation in rotation_strategy(),
        fit in fit_strategy(),
        mirrored in any::<bool>(),
        u in 0.0_f64..=1.0,
        v in 0.0_f64..=1.0,
    ) {
        let geo = ViewfinderGeometry::new(
            view_width,
            view_height,
            frame_width,
            frame_height,
            rotation,
            fit,
            mirrored,
        ).unwrap();

        let norm = NormalizedPoint::new(u, v);
        let view_from_norm = geo.normalized_to_view(norm).unwrap();
        let norm_back = geo.view_to_normalized(view_from_norm).unwrap();
        prop_assert!(approx_eq(norm.x, norm_back.x, EPS));
        prop_assert!(approx_eq(norm.y, norm_back.y, EPS));

        let frame_from_norm = geo.normalized_to_frame(norm).unwrap();
        let norm_from_frame = geo.frame_to_normalized(frame_from_norm).unwrap();
        prop_assert!(approx_eq(norm.x, norm_from_frame.x, EPS));
        prop_assert!(approx_eq(norm.y, norm_from_frame.y, EPS));

        let view_from_frame = geo.frame_to_view(frame_from_norm).unwrap();
        let frame_back = geo.view_to_frame(view_from_frame).unwrap();
        prop_assert!(approx_eq(view_from_frame.x, view_from_norm.x, EPS));
        prop_assert!(approx_eq(view_from_frame.y, view_from_norm.y, EPS));
        prop_assert!(approx_eq(frame_from_norm.x, frame_back.x, 1e-3));
        prop_assert!(approx_eq(frame_from_norm.y, frame_back.y, 1e-3));

        let view_pt = ViewPoint::new(u * view_width, v * view_height);
        let norm_from_view = geo.view_to_normalized(view_pt).unwrap();
        let view_back = geo.normalized_to_view(norm_from_view).unwrap();
        prop_assert!(approx_eq(view_pt.x, view_back.x, 1e-3));
        prop_assert!(approx_eq(view_pt.y, view_back.y, 1e-3));

        let frame_from_view = geo.view_to_frame(view_pt).unwrap();
        let view_back_from_frame = geo.frame_to_view(frame_from_view).unwrap();
        prop_assert!(approx_eq(view_pt.x, view_back_from_frame.x, 1e-3));
        prop_assert!(approx_eq(view_pt.y, view_back_from_frame.y, 1e-3));

        let rect = geo.content_rect;
        prop_assert!(view_from_norm.x >= rect.x - EPS && view_from_norm.x <= rect.x + rect.width + EPS);
        prop_assert!(view_from_norm.y >= rect.y - EPS && view_from_norm.y <= rect.y + rect.height + EPS);

        match fit {
            CameraViewFit::Cover => {
                prop_assert!(rect.width + EPS >= view_width);
                prop_assert!(rect.height + EPS >= view_height);
                prop_assert!(geo.contains_view_point(view_pt));
                prop_assert!(!geo.contains_view_point(ViewPoint::new(-1.0, view_height * 0.5)));
                prop_assert!(norm_from_view.x >= -EPS && norm_from_view.x <= 1.0 + EPS);
                prop_assert!(norm_from_view.y >= -EPS && norm_from_view.y <= 1.0 + EPS);
                prop_assert!(frame_from_view.x >= -1e-3 && frame_from_view.x <= f64::from(frame_width) + 1e-3);
                prop_assert!(frame_from_view.y >= -1e-3 && frame_from_view.y <= f64::from(frame_height) + 1e-3);
            }
            CameraViewFit::Contain => {
                prop_assert!(rect.width <= view_width + EPS);
                prop_assert!(rect.height <= view_height + EPS);
                prop_assert!(geo.contains_view_point(ViewPoint::new(
                    rect.x + rect.width * 0.5,
                    rect.y + rect.height * 0.5,
                )));
                prop_assert!(view_from_norm.x >= -EPS && view_from_norm.x <= view_width + EPS);
                prop_assert!(view_from_norm.y >= -EPS && view_from_norm.y <= view_height + EPS);
            }
            _ => unreachable!(),
        }
    }
}
