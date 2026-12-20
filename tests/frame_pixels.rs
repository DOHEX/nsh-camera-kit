use std::time::Duration;

use nsh_camera_kit::{
    CameraError, CameraErrorKind, ColorRange, EINVAL, Frame, FrameRect, PixelFormat,
    PixelFormatKind, Plane, Rotation,
};
use proptest::prelude::*;

const PADDING_BYTE: u8 = 0xEE;

#[derive(Debug, Clone)]
struct Picture {
    width: usize,
    height: usize,
    luma: Vec<u8>,
    cb: Vec<u8>,
    cr: Vec<u8>,
}

impl Picture {
    fn chroma_width(&self) -> usize {
        self.width.div_ceil(2)
    }

    fn chroma_height(&self) -> usize {
        self.height.div_ceil(2)
    }

    fn luma_at(&self, x: usize, y: usize) -> u8 {
        self.luma[y * self.width + x]
    }

    fn chroma_at(&self, cx: usize, cy: usize) -> (u8, u8) {
        let index = cy * self.chroma_width() + cx;
        (self.cb[index], self.cr[index])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    PlanarYuv420,
    SemiPlanarYuv420,
    Nv12,
    Yuy2,
    Bgra,
}

#[derive(Debug, Clone)]
struct OwnedPlane {
    data: Vec<u8>,
    row_stride: usize,
    pixel_stride: usize,
}

impl OwnedPlane {
    fn build(
        columns: usize,
        rows: usize,
        column_step: usize,
        sample_bytes: usize,
        padding: usize,
        sample: impl Fn(usize, usize) -> Vec<u8>,
    ) -> Self {
        let row_stride = (columns - 1) * column_step + sample_bytes + padding;
        let len = (rows - 1) * row_stride + (columns - 1) * column_step + sample_bytes;
        let mut data = vec![PADDING_BYTE; len];
        for row in 0..rows {
            for column in 0..columns {
                let start = row * row_stride + column * column_step;
                let bytes = sample(column, row);
                data[start..start + bytes.len()].copy_from_slice(&bytes);
            }
        }
        Self {
            data,
            row_stride,
            pixel_stride: column_step,
        }
    }

    fn plane(&self) -> Plane<'_> {
        Plane::new(&self.data, self.row_stride, self.pixel_stride)
    }

    fn plane_from(&self, offset: usize) -> Plane<'_> {
        Plane::new(&self.data[offset..], self.row_stride, self.pixel_stride)
    }
}

#[derive(Debug, Clone)]
struct Encoded {
    width: u32,
    height: u32,
    layout: Layout,
    planes: Vec<OwnedPlane>,
}

impl Encoded {
    fn yuv(picture: &Picture, layout: Layout, padding: &[usize]) -> Self {
        let (w, h) = (picture.width, picture.height);
        let (cw, ch) = (picture.chroma_width(), picture.chroma_height());
        let luma = || OwnedPlane::build(w, h, 1, 1, padding[0], |x, y| vec![picture.luma_at(x, y)]);
        let interleaved = || {
            OwnedPlane::build(cw, ch, 2, 2, padding[1], |cx, cy| {
                let (cb, cr) = picture.chroma_at(cx, cy);
                vec![cb, cr]
            })
        };
        let planes = match layout {
            Layout::PlanarYuv420 => vec![
                luma(),
                OwnedPlane::build(cw, ch, 1, 1, padding[1], |cx, cy| {
                    vec![picture.chroma_at(cx, cy).0]
                }),
                OwnedPlane::build(cw, ch, 1, 1, padding[2], |cx, cy| {
                    vec![picture.chroma_at(cx, cy).1]
                }),
            ],
            Layout::SemiPlanarYuv420 | Layout::Nv12 => vec![luma(), interleaved()],
            Layout::Yuy2 => {
                let packed = OwnedPlane::build(cw, h, 4, 4, padding[0], |pair, y| {
                    let (cb, cr) = picture.chroma_at(pair, y / 2);
                    let second = if 2 * pair + 1 < w {
                        picture.luma_at(2 * pair + 1, y)
                    } else {
                        PADDING_BYTE
                    };
                    vec![picture.luma_at(2 * pair, y), cb, second, cr]
                });
                vec![OwnedPlane {
                    pixel_stride: 2,
                    ..packed
                }]
            }
            Layout::Bgra => panic!("Bgra frames are encoded from BGRA pixels"),
        };
        Self {
            width: w as u32,
            height: h as u32,
            layout,
            planes,
        }
    }

    fn bgra(width: usize, height: usize, pixels: &[[u8; 4]], padding: usize) -> Self {
        Self {
            width: width as u32,
            height: height as u32,
            layout: Layout::Bgra,
            planes: vec![OwnedPlane::build(width, height, 4, 4, padding, |x, y| {
                pixels[y * width + x].to_vec()
            })],
        }
    }

    fn frame(&self) -> Result<Frame<'_>, CameraError> {
        let planes = &self.planes;
        let pixels = match self.layout {
            Layout::PlanarYuv420 => PixelFormat::Yuv420 {
                y: planes[0].plane(),
                u: planes[1].plane(),
                v: planes[2].plane(),
            },
            Layout::SemiPlanarYuv420 => PixelFormat::Yuv420 {
                y: planes[0].plane(),
                u: planes[1].plane(),
                v: planes[1].plane_from(1),
            },
            Layout::Nv12 => PixelFormat::Nv12 {
                y: planes[0].plane(),
                uv: planes[1].plane(),
            },
            Layout::Yuy2 => PixelFormat::Yuy2(planes[0].plane()),
            Layout::Bgra => PixelFormat::Bgra(planes[0].plane()),
        };
        Frame::new(self.width, self.height, pixels)
    }

    fn truncated(&self, plane_index: usize) -> Self {
        let mut truncated = self.clone();
        truncated.planes[plane_index].data.pop();
        truncated
    }
}

fn arb_picture() -> impl Strategy<Value = Picture> {
    (1usize..=12, 1usize..=12).prop_flat_map(|(width, height)| {
        let chroma = width.div_ceil(2) * height.div_ceil(2);
        (
            prop::collection::vec(any::<u8>(), width * height),
            prop::collection::vec(any::<u8>(), chroma),
            prop::collection::vec(any::<u8>(), chroma),
        )
            .prop_map(move |(luma, cb, cr)| Picture {
                width,
                height,
                luma,
                cb,
                cr,
            })
    })
}

fn arb_crop(width: usize, height: usize) -> impl Strategy<Value = FrameRect> {
    (0..width, 0..height).prop_flat_map(move |(x, y)| {
        (0..=width - x, 0..=height - y).prop_map(move |(crop_width, crop_height)| {
            FrameRect::new(x as u32, y as u32, crop_width as u32, crop_height as u32)
        })
    })
}

fn arb_picture_with_crop() -> impl Strategy<Value = (Picture, FrameRect)> {
    arb_picture().prop_flat_map(|picture| {
        let crop = arb_crop(picture.width, picture.height);
        (Just(picture), crop)
    })
}

const SENTINEL: u8 = 0xA5;
const SENTINEL_TAIL: usize = 3;

fn arb_yuv_layout() -> impl Strategy<Value = Layout> {
    prop_oneof![
        Just(Layout::PlanarYuv420),
        Just(Layout::SemiPlanarYuv420),
        Just(Layout::Nv12),
        Just(Layout::Yuy2),
    ]
}

fn arb_padding() -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0usize..=6, 3)
}

fn arb_bgra() -> impl Strategy<Value = (usize, usize, Vec<[u8; 4]>)> {
    (1usize..=12, 1usize..=12).prop_flat_map(|(width, height)| {
        (
            Just(width),
            Just(height),
            prop::collection::vec(prop::array::uniform4(any::<u8>()), width * height),
        )
    })
}

fn assert_invalid(result: Result<Frame<'_>, CameraError>) {
    let error = result.expect_err("frame should be rejected");
    assert_eq!(error.kind(), CameraErrorKind::InvalidArgument);
    assert_eq!(error.code(), EINVAL);
}

#[test]
fn frame_accepts_planes_whose_last_row_ends_at_its_last_sample_and_rejects_shorter_ones() {
    let y = [0u8; 8 * 2 + 5];
    let uv = [0u8; 8 + 6];

    let frame = Frame::new(
        5,
        3,
        PixelFormat::Yuv420 {
            y: Plane::new(&y, 8, 1),
            u: Plane::new(&uv, 8, 2),
            v: Plane::new(&uv[1..], 8, 2),
        },
    )
    .unwrap()
    .with_color_range(ColorRange::Full)
    .with_rotation(Rotation::Clockwise90)
    .with_timestamp(Duration::from_millis(33));

    assert_eq!(frame.width(), 5);
    assert_eq!(frame.height(), 3);
    assert_eq!(frame.pixels().kind(), PixelFormatKind::Yuv420);
    assert_eq!(frame.color_range(), ColorRange::Full);
    assert_eq!(frame.rotation(), Rotation::Clockwise90);
    assert_eq!(frame.timestamp(), Duration::from_millis(33));

    assert_invalid(Frame::new(
        5,
        3,
        PixelFormat::Yuv420 {
            y: Plane::new(&y, 8, 1),
            u: Plane::new(&uv, 8, 2),
            v: Plane::new(&uv[2..], 8, 2),
        },
    ));
    assert_invalid(Frame::new(
        5,
        3,
        PixelFormat::Nv12 {
            y: Plane::new(&y[1..], 8, 1),
            uv: Plane::new(&uv, 8, 2),
        },
    ));
}

#[test]
fn frame_defaults_to_limited_range_upright_and_zero_timestamp() {
    let bgra = [0u8; 4];
    let frame = Frame::new(1, 1, PixelFormat::Bgra(Plane::new(&bgra, 4, 4))).unwrap();
    assert_eq!(frame.color_range(), ColorRange::Limited);
    assert_eq!(frame.rotation(), Rotation::Upright);
    assert_eq!(frame.timestamp(), Duration::ZERO);
    assert_eq!(frame.pixels().kind(), PixelFormatKind::Bgra);
}

#[test]
fn frame_rejects_empty_sizes_overlapping_rows_and_wrong_pixel_strides() {
    let bytes = [0u8; 256];

    assert_invalid(Frame::new(
        0,
        2,
        PixelFormat::Bgra(Plane::new(&bytes, 8, 4)),
    ));
    assert_invalid(Frame::new(
        2,
        0,
        PixelFormat::Bgra(Plane::new(&bytes, 8, 4)),
    ));
    assert_invalid(Frame::new(
        2,
        2,
        PixelFormat::Bgra(Plane::new(&bytes, 7, 4)),
    ));
    assert_invalid(Frame::new(
        2,
        2,
        PixelFormat::Bgra(Plane::new(&bytes, 8, 3)),
    ));
    assert_invalid(Frame::new(
        4,
        2,
        PixelFormat::Nv12 {
            y: Plane::new(&bytes, 4, 1),
            uv: Plane::new(&bytes, 4, 1),
        },
    ));
    assert_invalid(Frame::new(
        4,
        2,
        PixelFormat::Yuv420 {
            y: Plane::new(&bytes, 4, 0),
            u: Plane::new(&bytes, 2, 1),
            v: Plane::new(&bytes, 2, 1),
        },
    ));
    assert_invalid(Frame::new(
        4,
        2,
        PixelFormat::Yuy2(Plane::new(&bytes, 8, 1)),
    ));
    assert_invalid(Frame::new(
        4,
        2,
        PixelFormat::Yuy2(Plane::new(&bytes, 8, 4)),
    ));
    assert_invalid(Frame::new(
        3,
        2,
        PixelFormat::Yuy2(Plane::new(&bytes, 7, 2)),
    ));

    assert!(Frame::new(3, 2, PixelFormat::Yuy2(Plane::new(&bytes[..16], 8, 2))).is_ok());
    assert_invalid(Frame::new(
        3,
        2,
        PixelFormat::Yuy2(Plane::new(&bytes[..15], 8, 2)),
    ));
    assert_invalid(Frame::new(
        u32::MAX,
        u32::MAX,
        PixelFormat::Bgra(Plane::new(&bytes, usize::MAX, 4)),
    ));
}

#[test]
fn bgra_crop_luma_uses_bt601_weights_for_primary_colors() {
    let pixels = [
        [0, 0, 255, 255],
        [0, 255, 0, 255],
        [255, 0, 0, 255],
        [255, 255, 255, 0],
        [0, 0, 0, 255],
    ];
    let encoded = Encoded::bgra(5, 1, &pixels, 2);
    let frame = encoded.frame().unwrap();
    let mut luma = [0u8; 5];
    frame
        .crop_luma_into(FrameRect::new(0, 0, 5, 1), &mut luma)
        .unwrap();
    assert_eq!(luma, [76, 150, 29, 255, 0]);
}

fn solid_picture(width: usize, height: usize, (y, cb, cr): (u8, u8, u8)) -> Picture {
    let chroma = width.div_ceil(2) * height.div_ceil(2);
    Picture {
        width,
        height,
        luma: vec![y; width * height],
        cb: vec![cb; chroma],
        cr: vec![cr; chroma],
    }
}

fn rgba_of(encoded: &Encoded, color_range: ColorRange) -> Vec<u8> {
    let frame = encoded.frame().unwrap().with_color_range(color_range);
    let mut rgba = vec![SENTINEL; frame.width() as usize * frame.height() as usize * 4];
    frame.rgba_into(&mut rgba).unwrap();
    rgba
}

#[test]
fn rgba_into_converts_reference_bt601_colors_in_both_ranges_and_every_yuv_layout() {
    let anchors = [
        (ColorRange::Full, (0, 128, 128), [0, 0, 0]),
        (ColorRange::Full, (255, 128, 128), [255, 255, 255]),
        (ColorRange::Full, (76, 85, 255), [254, 0, 0]),
        (ColorRange::Limited, (16, 128, 128), [0, 0, 0]),
        (ColorRange::Limited, (235, 128, 128), [255, 255, 255]),
        (ColorRange::Limited, (126, 128, 128), [128, 128, 128]),
        (ColorRange::Limited, (81, 90, 240), [254, 0, 0]),
    ];
    for (color_range, yuv, [red, green, blue]) in anchors {
        let picture = solid_picture(3, 3, yuv);
        for layout in [
            Layout::PlanarYuv420,
            Layout::SemiPlanarYuv420,
            Layout::Nv12,
            Layout::Yuy2,
        ] {
            let rgba = rgba_of(&Encoded::yuv(&picture, layout, &[1, 2, 3]), color_range);
            for pixel in rgba.as_chunks::<4>().0 {
                assert_eq!(
                    *pixel,
                    [red, green, blue, 255],
                    "{yuv:?} in {color_range:?} as {layout:?}"
                );
            }
        }
    }
}

#[test]
fn rgba_into_rejects_short_buffers_untouched() {
    let picture = solid_picture(2, 2, (100, 128, 128));
    let encoded = Encoded::yuv(&picture, Layout::Nv12, &[0, 0, 0]);
    let frame = encoded.frame().unwrap();
    let mut short = [SENTINEL; 15];
    let error = frame.rgba_into(&mut short).unwrap_err();
    assert_eq!(error.code(), EINVAL);
    assert_eq!(short, [SENTINEL; 15]);

    let mut roomy = [SENTINEL; 16 + SENTINEL_TAIL];
    frame.rgba_into(&mut roomy).unwrap();
    assert_eq!(roomy[16..], [SENTINEL; SENTINEL_TAIL]);
}

fn arb_color_range() -> impl Strategy<Value = ColorRange> {
    prop_oneof![Just(ColorRange::Limited), Just(ColorRange::Full)]
}

fn arb_mostly_neutral_chroma_picture() -> impl Strategy<Value = Picture> {
    (1usize..=12, 1usize..=12).prop_flat_map(|(width, height)| {
        let chroma = width.div_ceil(2) * height.div_ceil(2);
        prop::collection::vec(prop_oneof![Just(128u8), any::<u8>()], chroma).prop_map(move |cr| {
            Picture {
                width,
                height,
                luma: vec![128; width * height],
                cb: vec![128; cr.len()],
                cr,
            }
        })
    })
}

fn arb_gray_bgra_with_crop() -> impl Strategy<Value = (usize, usize, Vec<[u8; 4]>, FrameRect)> {
    (1usize..=12, 1usize..=12).prop_flat_map(|(width, height)| {
        (
            Just(width),
            Just(height),
            prop::collection::vec(
                (any::<u8>(), any::<u8>()).prop_map(|(gray, alpha)| [gray, gray, gray, alpha]),
                width * height,
            ),
            arb_crop(width, height),
        )
    })
}

proptest! {
    #[test]
    fn bgra_crop_luma_of_gray_pixels_is_their_gray_level(
        (width, height, pixels, crop) in arb_gray_bgra_with_crop(),
        padding in 0usize..=6,
    ) {
        let encoded = Encoded::bgra(width, height, &pixels, padding);
        let frame = encoded.frame().unwrap();
        let (crop_width, crop_height) = (crop.width as usize, crop.height as usize);
        let mut dst = vec![SENTINEL; crop_width * crop_height + SENTINEL_TAIL];
        frame.crop_luma_into(crop, &mut dst).unwrap();
        for row in 0..crop_height {
            for column in 0..crop_width {
                let source = pixels[(crop.y as usize + row) * width + crop.x as usize + column];
                prop_assert_eq!(dst[row * crop_width + column], source[0]);
            }
        }
        prop_assert!(dst[crop_width * crop_height..].iter().all(|&byte| byte == SENTINEL));
    }

    #[test]
    fn rgba_into_is_identical_across_yuv_layouts_and_paddings(
        picture in arb_picture(),
        layout in arb_yuv_layout(),
        padding in arb_padding(),
        color_range in arb_color_range(),
    ) {
        let reference = rgba_of(&Encoded::yuv(&picture, Layout::PlanarYuv420, &[0, 0, 0]), color_range);
        let candidate = rgba_of(&Encoded::yuv(&picture, layout, &padding), color_range);
        prop_assert_eq!(candidate, reference);
    }

    #[test]
    fn rgba_into_applies_each_chroma_sample_to_its_two_by_two_block(
        picture in arb_mostly_neutral_chroma_picture(),
        layout in arb_yuv_layout(),
        padding in arb_padding(),
    ) {
        let rgba = rgba_of(&Encoded::yuv(&picture, layout, &padding), ColorRange::Full);
        for y in 0..picture.height {
            for x in 0..picture.width {
                let pixel = &rgba[(y * picture.width + x) * 4..][..4];
                let neutral = picture.chroma_at(x / 2, y / 2).1 == 128;
                prop_assert_eq!(pixel == [128, 128, 128, 255], neutral);
                let block_origin = &rgba[((y / 2 * 2) * picture.width + x / 2 * 2) * 4..][..4];
                prop_assert_eq!(pixel, block_origin);
            }
        }
    }

    #[test]
    fn full_range_rgba_of_neutral_chroma_repeats_the_luma(
        picture in arb_picture(),
        layout in arb_yuv_layout(),
        padding in arb_padding(),
    ) {
        let neutral = Picture {
            cb: vec![128; picture.cb.len()],
            cr: vec![128; picture.cr.len()],
            ..picture
        };
        let rgba = rgba_of(&Encoded::yuv(&neutral, layout, &padding), ColorRange::Full);
        for (pixel, &luma) in rgba.as_chunks::<4>().0.iter().zip(&neutral.luma) {
            prop_assert_eq!(*pixel, [luma, luma, luma, 255]);
        }
    }

    #[test]
    fn bgra_rgba_into_reorders_channels_and_keeps_alpha(
        (width, height, pixels) in arb_bgra(),
        padding in 0usize..=6,
        color_range in arb_color_range(),
    ) {
        let rgba = rgba_of(&Encoded::bgra(width, height, &pixels, padding), color_range);
        for (pixel, [blue, green, red, alpha]) in rgba.as_chunks::<4>().0.iter().zip(pixels) {
            prop_assert_eq!(*pixel, [red, green, blue, alpha]);
        }
    }

    #[test]
    fn every_yuv_layout_accepts_exact_planes_and_rejects_any_plane_one_byte_short(
        picture in arb_picture(),
        layout in arb_yuv_layout(),
        padding in arb_padding(),
    ) {
        let encoded = Encoded::yuv(&picture, layout, &padding);
        let frame = encoded.frame().unwrap();
        let expected_kind = match layout {
            Layout::Nv12 => PixelFormatKind::Nv12,
            Layout::Yuy2 => PixelFormatKind::Yuy2,
            _ => PixelFormatKind::Yuv420,
        };
        prop_assert_eq!(frame.pixels().kind(), expected_kind);
        for plane_index in 0..encoded.planes.len() {
            let error = encoded.truncated(plane_index).frame().unwrap_err();
            prop_assert_eq!(error.code(), EINVAL);
        }
    }

    #[test]
    fn luma_plane_borrows_the_source_luma_bytes_without_copying(
        picture in arb_picture(),
        layout in arb_yuv_layout(),
        padding in arb_padding(),
    ) {
        let encoded = Encoded::yuv(&picture, layout, &padding);
        let frame = encoded.frame().unwrap();
        let luma = frame.luma_plane().unwrap();
        prop_assert_eq!(luma.data().as_ptr(), encoded.planes[0].data.as_ptr());
        for y in 0..picture.height {
            for x in 0..picture.width {
                let sample = luma.data()[y * luma.row_stride() + x * luma.pixel_stride()];
                prop_assert_eq!(sample, picture.luma_at(x, y));
            }
        }
    }

    #[test]
    fn crop_luma_into_packs_the_cropped_luma_rows_into_the_caller_buffer(
        (picture, crop) in arb_picture_with_crop(),
        layout in arb_yuv_layout(),
        padding in arb_padding(),
    ) {
        let encoded = Encoded::yuv(&picture, layout, &padding);
        let frame = encoded.frame().unwrap();
        let (crop_width, crop_height) = (crop.width as usize, crop.height as usize);
        let mut dst = vec![SENTINEL; crop_width * crop_height + SENTINEL_TAIL];
        frame.crop_luma_into(crop, &mut dst).unwrap();
        for row in 0..crop_height {
            for column in 0..crop_width {
                prop_assert_eq!(
                    dst[row * crop_width + column],
                    picture.luma_at(crop.x as usize + column, crop.y as usize + row)
                );
            }
        }
        prop_assert!(dst[crop_width * crop_height..].iter().all(|&byte| byte == SENTINEL));
    }

    #[test]
    fn crop_luma_into_rejects_crops_outside_the_frame_and_short_buffers_untouched(
        picture in arb_picture(),
        layout in arb_yuv_layout(),
        overshoot in 1u32..=4,
    ) {
        let encoded = Encoded::yuv(&picture, layout, &[0, 0, 0]);
        let frame = encoded.frame().unwrap();
        let (width, height) = (frame.width(), frame.height());
        let mut dst = vec![SENTINEL; (width as usize + 4) * (height as usize + 4)];

        for outside in [
            FrameRect::new(0, 0, width + overshoot, 1),
            FrameRect::new(0, 0, 1, height + overshoot),
            FrameRect::new(width - 1 + overshoot, 0, 1, 1),
            FrameRect::new(0, height - 1 + overshoot, 1, 1),
            FrameRect::new(u32::MAX, u32::MAX, 2, 2),
        ] {
            prop_assert_eq!(frame.crop_luma_into(outside, &mut dst).unwrap_err().code(), EINVAL);
        }

        let full = FrameRect::new(0, 0, width, height);
        let mut short = vec![SENTINEL; (width * height) as usize - 1];
        prop_assert_eq!(frame.crop_luma_into(full, &mut short).unwrap_err().code(), EINVAL);
        prop_assert!(dst.iter().chain(short.iter()).all(|&byte| byte == SENTINEL));
    }

    #[test]
    fn bgra_accepts_exact_plane_and_rejects_it_one_byte_short(
        (width, height, pixels) in arb_bgra(),
        padding in 0usize..=6,
    ) {
        let encoded = Encoded::bgra(width, height, &pixels, padding);
        let frame = encoded.frame().unwrap();
        prop_assert!(frame.luma_plane().is_none());
        prop_assert_eq!(encoded.truncated(0).frame().unwrap_err().code(), EINVAL);
    }
}
