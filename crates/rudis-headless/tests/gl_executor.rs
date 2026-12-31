//! Direct `rudis_gl::GlExecutor` integration tests under surfaceless software Mesa EGL:
//! - Shader compilation and GLES context metadata / init phases
//! - RGBA texture upload, same-size `tex_sub_image_2d` hot path, dimension reallocation, and eviction
//! - Graceful drop of oversized textures exceeding `GL_MAX_TEXTURE_SIZE`
//! - Scissor clipping with top-left -> bottom-left Y-flip, clip restoration, and premultiplied alpha blending

#![cfg(target_os = "linux")]

use rudis_draw::{Color, DrawCmd, DrawList, Executor, Rect, TextureId};
use rudis_gl::GlExecutor;
use rudis_headless::egl::HeadlessGl;

fn solid_rgba_bytes(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let pixel_count = (w as usize) * (h as usize);
    let mut bytes = Vec::with_capacity(pixel_count * 4);
    for _ in 0..pixel_count {
        bytes.extend_from_slice(&rgba);
    }
    bytes
}

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * width + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

#[test]
fn gl_executor_compiles_shaders_and_reports_gles_metadata() {
    let gl = HeadlessGl::new(128, 128).expect("create HeadlessGl 128x128");
    let exec: GlExecutor = gl.executor().expect("build GlExecutor on Mesa EGL");

    assert!(
        !exec.gl_version().is_empty(),
        "GL_VERSION string must be non-empty"
    );
    assert!(
        exec.is_embedded(),
        "HeadlessGl surfaceless EGL context must report OpenGL ES (is_embedded == true)"
    );
    let phase_names: Vec<&str> = exec.init_phases().iter().map(|(name, _)| *name).collect();
    assert_eq!(phase_names, ["fns", "program", "vao", "atlas"]);
}

#[test]
fn gl_executor_texture_upload_subimage_resize_and_eviction() {
    const W: u32 = 128;
    const H: u32 = 128;

    let gl = HeadlessGl::new(W, H).expect("create HeadlessGl");
    let mut exec = gl.executor().expect("build GlExecutor");
    let mut list = DrawList::new();

    let bg = Color {
        r: 10.0 / 255.0,
        g: 20.0 / 255.0,
        b: 30.0 / 255.0,
        a: 1.0,
    };
    let tex = TextureId(1);
    let quad_rect = Rect::new(16.0, 16.0, 64.0, 64.0);
    let uv = [0.0, 0.0, 1.0, 1.0];

    // 1. Initial upload: 8x8 red texture.
    list.begin(W, H, 1.0, Some(bg));
    list.upload_texture(tex, 8, 8, &solid_rgba_bytes(8, 8, [255, 0, 0, 255]));
    list.image(quad_rect, tex, uv, 0.0, 1.0);
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(pixel_at(&frame, W, 48, 48), [255, 0, 0, 255]);
    assert_eq!(pixel_at(&frame, W, 4, 4), [10, 20, 30, 255]);

    // 2. Same-size 8x8 update (`tex_sub_image_2d` hot path): green texture.
    list.begin(W, H, 1.0, Some(bg));
    list.upload_texture(tex, 8, 8, &solid_rgba_bytes(8, 8, [0, 255, 0, 255]));
    list.image(quad_rect, tex, uv, 0.0, 1.0);
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(pixel_at(&frame, W, 48, 48), [0, 255, 0, 255]);

    // 3. Dimension change reallocation: 16x16 blue texture.
    list.begin(W, H, 1.0, Some(bg));
    list.upload_texture(tex, 16, 16, &solid_rgba_bytes(16, 16, [0, 0, 255, 255]));
    list.image(quad_rect, tex, uv, 0.0, 1.0);
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(pixel_at(&frame, W, 48, 48), [0, 0, 255, 255]);

    // 4. Eviction via `DrawCmd::FreeTexture`: falls back to 1x1 transparent texture,
    //    leaving the dark background untouched.
    list.begin(W, H, 1.0, Some(bg));
    list.free_texture(tex);
    list.image(quad_rect, tex, uv, 0.0, 1.0);
    assert!(list.cmds().contains(&DrawCmd::FreeTexture(tex)));
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(pixel_at(&frame, W, 48, 48), [10, 20, 30, 255]);
}

#[test]
fn gl_executor_drops_oversized_texture_gracefully() {
    const W: u32 = 128;
    const H: u32 = 128;
    const OVERSIZED_W: u32 = 131_072;
    const OVERSIZED_H: u32 = 1;

    let gl = HeadlessGl::new(W, H).expect("create HeadlessGl");
    let mut exec = gl.executor().expect("build GlExecutor");
    let mut list = DrawList::new();

    let bg = Color {
        r: 40.0 / 255.0,
        g: 50.0 / 255.0,
        b: 60.0 / 255.0,
        a: 1.0,
    };
    let tex = TextureId(2);
    let oversized_pixels = vec![255u8; (OVERSIZED_W * OVERSIZED_H * 4) as usize];

    list.begin(W, H, 1.0, Some(bg));
    list.upload_texture(tex, OVERSIZED_W, OVERSIZED_H, &oversized_pixels);
    list.image(
        Rect::new(16.0, 16.0, 64.0, 64.0),
        tex,
        [0.0, 0.0, 1.0, 1.0],
        0.0,
        1.0,
    );
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(
        pixel_at(&frame, W, 48, 48),
        [40, 50, 60, 255],
        "oversized texture must fall back to transparent without corrupting framebuffer"
    );

    // Subsequent ordinary solid quad must render normally on the same context.
    list.begin(W, H, 1.0, Some(bg));
    list.rect(Rect::new(24.0, 24.0, 48.0, 48.0), Color::hex(0x00CC66));
    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(pixel_at(&frame, W, 48, 48), [0, 204, 102, 255]);
    assert_eq!(pixel_at(&frame, W, 8, 8), [40, 50, 60, 255]);
}

#[test]
fn gl_executor_scissor_clip_y_flip_and_premul_alpha_blend() {
    const W: u32 = 128;
    const H: u32 = 128;

    let gl = HeadlessGl::new(W, H).expect("create HeadlessGl");
    let mut exec = gl.executor().expect("build GlExecutor");
    let mut list = DrawList::new();

    // 1. Scissor clip with Y-flip (top-left UI coords -> bottom-left GL scissor) and Clip(None) restore.
    let bg = Color {
        r: 10.0 / 255.0,
        g: 20.0 / 255.0,
        b: 30.0 / 255.0,
        a: 1.0,
    };
    list.begin(W, H, 1.0, Some(bg));
    list.push_clip(Rect::new(10.0, 10.0, 20.0, 20.0));
    list.rect(
        Rect::new(0.0, 0.0, W as f32, H as f32),
        Color::hex(0xFF0000),
    );
    list.pop_clip();
    list.rect(Rect::new(80.0, 80.0, 32.0, 32.0), Color::hex(0x00FF00));
    assert!(list.cmds().contains(&DrawCmd::Clip(None)));

    exec.execute(&list);
    let frame = exec.read_rgba(W, H);
    assert_eq!(
        pixel_at(&frame, W, 15, 20),
        [255, 0, 0, 255],
        "pixel inside top-left clip must be red"
    );
    assert_eq!(
        pixel_at(&frame, W, 15, 108),
        [10, 20, 30, 255],
        "bottom Y-symmetric pixel must remain background (verifies scissor Y-flip)"
    );
    assert_eq!(
        pixel_at(&frame, W, 50, 20),
        [10, 20, 30, 255],
        "pixel outside clip must remain background"
    );
    assert_eq!(
        pixel_at(&frame, W, 96, 96),
        [0, 255, 0, 255],
        "quad drawn after Clip(None) must render across restored full viewport"
    );

    // 2. Premultiplied alpha blending (`ONE, ONE_MINUS_SRC_ALPHA`):
    //    bg (0, 0, 200, 255) + 0.5-alpha red -> (~128, 0, ~100, 255).
    let blue_bg = Color {
        r: 0.0,
        g: 0.0,
        b: 200.0 / 255.0,
        a: 1.0,
    };
    list.begin(W, H, 1.0, Some(blue_bg));
    list.rect(
        Rect::new(16.0, 16.0, 64.0, 64.0),
        Color::hex(0xFF0000).with_alpha(0.5),
    );
    exec.execute(&list);
    let blended_frame = exec.read_rgba(W, H);
    let px = pixel_at(&blended_frame, W, 48, 48);
    assert!(
        px[0] > 100 && (i32::from(px[0]) - 128).abs() <= 4,
        "expected blended red near 128, got {px:?}"
    );
    assert_eq!(px[1], 0, "expected green == 0, got {px:?}");
    assert!(
        (i32::from(px[2]) - 100).abs() <= 4,
        "expected blended blue near 100, got {px:?}"
    );
    assert_eq!(px[3], 255, "expected opaque alpha, got {px:?}");
}
