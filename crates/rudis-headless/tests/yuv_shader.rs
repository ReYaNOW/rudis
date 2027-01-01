//! Direct GPU YUV/I420 shader integration tests under surfaceless software Mesa EGL:
//! - BT.601 and BT.709 limited/full color conversion accuracy (±4/255)
//! - Odd-dimension I420 textures (`17x13`) with horizontal mirror (`uv = [1, 0, 0, 1]`)
//! - 90°/270° rotation combined with mirror via `[v0, v1] -> [v1, v0]`
//! - Texture eviction (`FreeTexture`) fallback without green artifact and same-id reupload

#![cfg(target_os = "linux")]

use rudis_draw::{Color, DrawList, Executor, Rect, TextureId, YuvColorSpace, YuvImageParams};
use rudis_headless::egl::HeadlessGl;
use std::f32::consts::FRAC_PI_2;

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * width + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

fn rgb_to_yuv_pixel(rgb: [u8; 3], cs: YuvColorSpace) -> [u8; 3] {
    let r = rgb[0] as f32 / 255.0;
    let g = rgb[1] as f32 / 255.0;
    let b = rgb[2] as f32 / 255.0;
    let (kr, kb) = match cs {
        YuvColorSpace::Bt601Limited | YuvColorSpace::Bt601Full => (0.299_f32, 0.114_f32),
        YuvColorSpace::Bt709Limited | YuvColorSpace::Bt709Full => (0.2126_f32, 0.0722_f32),
    };
    let kg = 1.0 - kr - kb;
    let y = kr * r + kg * g + kb * b;
    let cb = (b - y) / (2.0 * (1.0 - kb));
    let cr = (r - y) / (2.0 * (1.0 - kr));
    let (y_u8, u_u8, v_u8) = match cs {
        YuvColorSpace::Bt601Limited | YuvColorSpace::Bt709Limited => (
            (16.0 + 219.0 * y).round().clamp(0.0, 255.0) as u8,
            (128.0 + 224.0 * cb).round().clamp(0.0, 255.0) as u8,
            (128.0 + 224.0 * cr).round().clamp(0.0, 255.0) as u8,
        ),
        YuvColorSpace::Bt601Full | YuvColorSpace::Bt709Full => (
            (255.0 * y).round().clamp(0.0, 255.0) as u8,
            (128.0 + 255.0 * cb).round().clamp(0.0, 255.0) as u8,
            (128.0 + 255.0 * cr).round().clamp(0.0, 255.0) as u8,
        ),
    };
    [y_u8, u_u8, v_u8]
}

fn solid_i420(w: u32, h: u32, rgb: [u8; 3], cs: YuvColorSpace) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let [yv, uv, vv] = rgb_to_yuv_pixel(rgb, cs);
    let cw = w.div_ceil(2) as usize;
    let ch = h.div_ceil(2) as usize;
    (
        vec![yv; (w as usize) * (h as usize)],
        vec![uv; cw * ch],
        vec![vv; cw * ch],
    )
}

fn assert_rgb_near(actual: [u8; 4], expected: [u8; 3], tol: u8, label: &str) {
    for c in 0..3 {
        let diff = actual[c].abs_diff(expected[c]);
        assert!(
            diff <= tol,
            "{label}: channel {c} actual={} expected={} (diff={diff}, tol={tol}), full={actual:?}",
            actual[c],
            expected[c]
        );
    }
    assert_eq!(actual[3], 255, "{label}: alpha must be 255");
}

#[test]
fn test_headless_yuv_bt601_and_bt709_colors() {
    const W: u32 = 128;
    const H: u32 = 128;

    let gl = HeadlessGl::new(W, H).expect("create HeadlessGl");
    let mut exec = gl.executor().expect("build GlExecutor");
    let mut list = DrawList::new();
    let tex = TextureId(10);
    let rect = Rect::new(16.0, 16.0, 96.0, 96.0);

    let cases: [(&str, [u8; 3]); 5] = [
        ("red", [255, 0, 0]),
        ("green", [0, 255, 0]),
        ("blue", [0, 0, 255]),
        ("white", [255, 255, 255]),
        ("black", [0, 0, 0]),
    ];

    for cs in [
        YuvColorSpace::Bt601Limited,
        YuvColorSpace::Bt709Limited,
        YuvColorSpace::Bt601Full,
        YuvColorSpace::Bt709Full,
    ] {
        for (name, rgb) in cases {
            let (y, u, v) = solid_i420(16, 16, rgb, cs);
            list.begin(W, H, 1.0, Some(Color::hex(0x202020)));
            list.upload_yuv_i420(tex, 16, 16, &y, &u, &v);
            list.yuv_image(
                rect,
                tex,
                YuvImageParams {
                    uv: [0.0, 0.0, 1.0, 1.0],
                    radius: 0.0,
                    alpha: 1.0,
                    color_space: cs,
                    angle_rad: 0.0,
                },
            );
            exec.execute(&list);
            let frame = exec.read_rgba(W, H);
            let center = pixel_at(&frame, W, 64, 64);
            assert_rgb_near(center, rgb, 4, &format!("{cs:?}/{name}"));
        }
    }
}

#[test]
fn test_headless_yuv_mirror_and_odd_dimensions() {
    const W: u32 = 128;
    const H: u32 = 128;
    const SRC_W: u32 = 17;
    const SRC_H: u32 = 13;

    let gl = HeadlessGl::new(W, H).expect("create HeadlessGl");
    let mut exec = gl.executor().expect("build GlExecutor");
    let mut list = DrawList::new();
    let tex = TextureId(20);
    let cs = YuvColorSpace::Bt601Limited;

    // 4-quadrant odd-dimension I420 frame:
    // Top-Left = Red, Top-Right = Green, Bottom-Left = Blue, Bottom-Right = White.
    let red = rgb_to_yuv_pixel([255, 0, 0], cs);
    let green = rgb_to_yuv_pixel([0, 255, 0], cs);
    let blue = rgb_to_yuv_pixel([0, 0, 255], cs);
    let white = rgb_to_yuv_pixel([255, 255, 255], cs);

    let cw = SRC_W.div_ceil(2);
    let ch = SRC_H.div_ceil(2);
    let mut y_plane = vec![0u8; (SRC_W * SRC_H) as usize];
    let mut u_plane = vec![128u8; (cw * ch) as usize];
    let mut v_plane = vec![128u8; (cw * ch) as usize];

    let pick = |x: u32, y: u32, max_x: u32, max_y: u32| -> [u8; 3] {
        match (x < max_x / 2, y < max_y / 2) {
            (true, true) => red,
            (false, true) => green,
            (true, false) => blue,
            (false, false) => white,
        }
    };
    for py in 0..SRC_H {
        for px in 0..SRC_W {
            y_plane[(py * SRC_W + px) as usize] = pick(px, py, SRC_W, SRC_H)[0];
        }
    }
    for cy in 0..ch {
        for cx in 0..cw {
            let yuv = pick(cx, cy, cw, ch);
            u_plane[(cy * cw + cx) as usize] = yuv[1];
            v_plane[(cy * cw + cx) as usize] = yuv[2];
        }
    }

    let rect = Rect::new(16.0, 16.0, 96.0, 96.0);

    // 1. Unrotated, mirrored horizontally: uv = [1.0, 0.0, 0.0, 1.0].
    // Left and right swap: TL becomes Green, TR becomes Red, BL becomes White, BR becomes Blue.
    list.begin(W, H, 1.0, Some(Color::hex(0x101010)));
    list.upload_yuv_i420(tex, SRC_W, SRC_H, &y_plane, &u_plane, &v_plane);
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [1.0, 0.0, 0.0, 1.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: 0.0,
        },
    );
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_rgb_near(pixel_at(&frame, W, 32, 32), [0, 255, 0], 6, "mirror0 TL");
    assert_rgb_near(pixel_at(&frame, W, 96, 32), [255, 0, 0], 6, "mirror0 TR");
    assert_rgb_near(
        pixel_at(&frame, W, 32, 96),
        [255, 255, 255],
        6,
        "mirror0 BL",
    );
    assert_rgb_near(pixel_at(&frame, W, 96, 96), [0, 0, 255], 6, "mirror0 BR");

    // 2. Rotated +90° (FRAC_PI_2): first without mirror, then mirrored via [v0, v1] -> [v1, v0].
    list.begin(W, H, 1.0, Some(Color::hex(0x101010)));
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: FRAC_PI_2,
        },
    );
    exec.execute(&list);
    let rot90 = exec.read_rgba(W, H);

    list.begin(W, H, 1.0, Some(Color::hex(0x101010)));
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 1.0, 1.0, 0.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: FRAC_PI_2,
        },
    );
    exec.execute(&list);
    let rot90_mirror = exec.read_rgba(W, H);

    // Left and right halves on screen must swap without flipping top/bottom.
    assert_rgb_near(
        pixel_at(&rot90_mirror, W, 32, 32),
        [
            pixel_at(&rot90, W, 96, 32)[0],
            pixel_at(&rot90, W, 96, 32)[1],
            pixel_at(&rot90, W, 96, 32)[2],
        ],
        6,
        "rot90 mirror TL == rot90 TR",
    );
    assert_rgb_near(
        pixel_at(&rot90_mirror, W, 96, 32),
        [
            pixel_at(&rot90, W, 32, 32)[0],
            pixel_at(&rot90, W, 32, 32)[1],
            pixel_at(&rot90, W, 32, 32)[2],
        ],
        6,
        "rot90 mirror TR == rot90 TL",
    );
    assert_rgb_near(
        pixel_at(&rot90_mirror, W, 32, 96),
        [
            pixel_at(&rot90, W, 96, 96)[0],
            pixel_at(&rot90, W, 96, 96)[1],
            pixel_at(&rot90, W, 96, 96)[2],
        ],
        6,
        "rot90 mirror BL == rot90 BR",
    );
    assert_rgb_near(
        pixel_at(&rot90_mirror, W, 96, 96),
        [
            pixel_at(&rot90, W, 32, 96)[0],
            pixel_at(&rot90, W, 32, 96)[1],
            pixel_at(&rot90, W, 32, 96)[2],
        ],
        6,
        "rot90 mirror BR == rot90 BL",
    );

    // 3. Rotated -90° (270°): mirror via [v0, v1] -> [v1, v0] also swaps screen left/right only.
    list.begin(W, H, 1.0, Some(Color::hex(0x101010)));
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: -FRAC_PI_2,
        },
    );
    exec.execute(&list);
    let rot270 = exec.read_rgba(W, H);

    list.begin(W, H, 1.0, Some(Color::hex(0x101010)));
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 1.0, 1.0, 0.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: -FRAC_PI_2,
        },
    );
    exec.execute(&list);
    let rot270_mirror = exec.read_rgba(W, H);

    assert_rgb_near(
        pixel_at(&rot270_mirror, W, 32, 32),
        [
            pixel_at(&rot270, W, 96, 32)[0],
            pixel_at(&rot270, W, 96, 32)[1],
            pixel_at(&rot270, W, 96, 32)[2],
        ],
        6,
        "rot270 mirror TL == rot270 TR",
    );
    assert_rgb_near(
        pixel_at(&rot270_mirror, W, 32, 96),
        [
            pixel_at(&rot270, W, 96, 96)[0],
            pixel_at(&rot270, W, 96, 96)[1],
            pixel_at(&rot270, W, 96, 96)[2],
        ],
        6,
        "rot270 mirror BL == rot270 BR",
    );
}

#[test]
fn test_headless_yuv_free_and_reupload_same_id() {
    const W: u32 = 128;
    const H: u32 = 128;

    let gl = HeadlessGl::new(W, H).expect("create HeadlessGl");
    let mut exec = gl.executor().expect("build GlExecutor");
    let mut list = DrawList::new();

    let bg = Color {
        r: 20.0 / 255.0,
        g: 30.0 / 255.0,
        b: 40.0 / 255.0,
        a: 1.0,
    };
    let tex = TextureId(30);
    let rect = Rect::new(16.0, 16.0, 96.0, 96.0);
    let cs = YuvColorSpace::Bt601Limited;

    // 1. Upload 8x8 red.
    let (y, u, v) = solid_i420(8, 8, [255, 0, 0], cs);
    list.begin(W, H, 1.0, Some(bg));
    list.upload_yuv_i420(tex, 8, 8, &y, &u, &v);
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: 0.0,
        },
    );
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_rgb_near(pixel_at(&frame, W, 64, 64), [255, 0, 0], 4, "initial red");

    // 2. Same-size 8x8 update (tex_sub_image_2d hot path): green.
    let (y, u, v) = solid_i420(8, 8, [0, 255, 0], cs);
    list.begin(W, H, 1.0, Some(bg));
    list.upload_yuv_i420(tex, 8, 8, &y, &u, &v);
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: 0.0,
        },
    );
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_rgb_near(
        pixel_at(&frame, W, 64, 64),
        [0, 255, 0],
        4,
        "subimage green",
    );

    // 3. Free texture and draw with freed id: must skip draw call (no green artifact).
    list.begin(W, H, 1.0, Some(bg));
    list.free_texture(tex);
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: 0.0,
        },
    );
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(
        pixel_at(&frame, W, 64, 64),
        [20, 30, 40, 255],
        "freed YUV texture must not draw fallback artifact"
    );

    // 4. Reupload same TextureId with new odd size 17x13 blue.
    let (y, u, v) = solid_i420(17, 13, [0, 0, 255], cs);
    list.begin(W, H, 1.0, Some(bg));
    list.upload_yuv_i420(tex, 17, 13, &y, &u, &v);
    list.yuv_image(
        rect,
        tex,
        YuvImageParams {
            uv: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
            alpha: 1.0,
            color_space: cs,
            angle_rad: 0.0,
        },
    );
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_rgb_near(pixel_at(&frame, W, 64, 64), [0, 0, 255], 4, "reupload blue");
}
