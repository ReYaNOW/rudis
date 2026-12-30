//! Offscreen EGL renderer and PNG capture harness for Rudis.
//!
//! Wraps [`HeadlessGl`], [`rudis_gl::GlExecutor`], [`rudis_draw::DrawList`],
//! and [`rudis_text`] so any `DrawList` can be rasterized at an arbitrary
//! `(width, height)` into RGBA8 pixels and written to PNG without a windowing
//! system.

pub mod egl;

pub use egl::HeadlessGl;

use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase};
use rudis_draw::{DrawList, Executor, TextureIds};
use rudis_gl::GlExecutor;
use rudis_proto::ServerInfoDto;
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{AuthTab, UiApp, Viewport};
use std::path::Path;

struct ContextPair {
    // Field order: `exec` has no Drop; `gl` releases the EGL context cleanly.
    exec: GlExecutor,
    gl: HeadlessGl,
}

/// Offscreen renderer backed by surfaceless Mesa EGL and [`GlExecutor`].
pub struct HeadlessRenderer {
    inner: Option<ContextPair>,
}

impl HeadlessRenderer {
    /// Creates an offscreen renderer for a `width`x`height` pixel target.
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        let gl = HeadlessGl::new(width, height)?;
        let exec = gl.executor()?;
        Ok(Self {
            inner: Some(ContextPair { exec, gl }),
        })
    }

    /// Current render target size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        self.inner.as_ref().map_or((0, 0), |pair| pair.gl.size())
    }

    /// `GL_VERSION` string of the active headless context.
    pub fn gl_version(&self) -> &str {
        self.inner
            .as_ref()
            .map_or("", |pair| pair.exec.gl_version())
    }

    /// Whether the active headless context is OpenGL ES (`true`) or Desktop GL (`false`).
    pub fn is_embedded(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|pair| pair.exec.is_embedded())
    }

    /// Recreates the EGL pbuffer and GL executor at a new `(width, height)`.
    ///
    /// Callers reusing a [`TextSystem`] across a resize must call
    /// [`TextSystem::reset_atlas`] so glyphs and icons re-upload into the new
    /// GL context.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        // Drop the old context before creating the new one so `Drop`'s
        // `eglMakeCurrent(null)` does not unbind the replacement context.
        self.inner = None;
        let gl = HeadlessGl::new(width, height)?;
        let exec = gl.executor()?;
        self.inner = Some(ContextPair { exec, gl });
        Ok(())
    }

    /// Executes `list` into the offscreen target and reads back top-left origin
    /// RGBA8 pixels (`width * height * 4` bytes).
    ///
    /// Returns an error if `list.viewport()` does not match [`Self::size`].
    pub fn render(&mut self, list: &DrawList) -> Result<Vec<u8>, String> {
        let (w, h) = list.viewport();
        if w == 0 || h == 0 {
            return Err("DrawList viewport must be non-zero".into());
        }
        let Some(pair) = self.inner.as_mut() else {
            return Err("headless renderer has no active GL context".into());
        };
        let (rw, rh) = pair.gl.size();
        if (w, h) != (rw, rh) {
            return Err(format!(
                "DrawList viewport {w}x{h} does not match renderer size {rw}x{rh}; call resize() first"
            ));
        }
        pair.exec.execute(list);
        Ok(pair.exec.read_rgba(w, h))
    }

    /// Executes `list`, reads back RGBA8 pixels, and writes them to `path` as PNG.
    pub fn render_to_png(&mut self, list: &DrawList, path: &Path) -> Result<Vec<u8>, String> {
        let rgba = self.render(list)?;
        let (w, h) = self.size();
        write_png(path, w, h, &rgba)?;
        Ok(rgba)
    }
}

/// Writes an RGBA8 frame (top row first) as PNG, creating parent directories.
pub fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "PNG image dimensions overflow".to_string())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(format!(
            "invalid RGBA buffer length {} for {width}x{height} image",
            rgba.len()
        ));
    }
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    Ok(())
}

/// Records the Stage 0 Rudis welcome card into `list` via `rudis-ui`.
pub fn build_welcome_card(
    width: u32,
    height: u32,
    scale: f32,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    list: &mut DrawList,
) {
    rudis_ui::draw_welcome_card(width, height, scale, ts, icons, list);
}

/// Renders a [`UiApp`] scene offscreen at `(width, height, scale)` and writes
/// the resulting RGBA8 image to `path` as PNG.
pub fn render_ui_scene_png(
    path: &Path,
    width: u32,
    height: u32,
    scale: f32,
    app: &mut UiApp,
) -> Result<Vec<u8>, String> {
    let mut renderer = HeadlessRenderer::new(width, height)?;
    let mut ts = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    );
    let mut icons = IconRasterizer::new(scale);
    let mut list = DrawList::new();
    app.render(
        &mut list,
        &mut ts,
        &mut icons,
        Viewport::new(width, height, scale),
    );
    renderer.render_to_png(&list, path)
}

/// Builds the Guest login (`Гость`) scene matching `02-auth-login.png`.
pub fn scene_auth_guest() -> UiApp {
    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://chat.wexy-dev.ru".to_string(),
        server_info: Some(ServerInfoDto {
            server_name: "Домашний сервер".to_string(),
            require_invite_code: true,
            allow_guest_join: true,
            max_attachment_bytes: 100 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    });
    let auth = app.auth_screen_mut();
    auth.set_tab(AuthTab::Guest);
    auth.server_url.set_value("https://chat.wexy-dev.ru");
    auth.invite_code.set_value("RUDIS-2026-HOME");
    auth.display_name.set_value("Макс");
    auth.display_name.set_focused(true);
    app
}

/// Builds the Login (`Войти`) scene matching `02-auth-login.png`.
pub fn scene_auth_login() -> UiApp {
    let mut app = UiApp::new();
    app.apply_snapshot(AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        server_url: "https://chat.wexy-dev.ru".to_string(),
        server_info: Some(ServerInfoDto {
            server_name: "Домашний сервер".to_string(),
            require_invite_code: false,
            allow_guest_join: true,
            max_attachment_bytes: 100 * 1024 * 1024,
            proto_version: 1,
        }),
        ..AppStateSnapshot::default()
    });
    let auth = app.auth_screen_mut();
    auth.set_tab(AuthTab::Login);
    auth.server_url.set_value("https://chat.wexy-dev.ru");
    auth.username.set_value("reyan");
    auth.username.set_focused(false);
    auth.password.set_value("super-secret-pw");
    auth.password.set_focused(true);
    app
}

/// Builds the Auth error + keyring warning scene.
pub fn scene_auth_error() -> UiApp {
    let mut app = scene_auth_login();
    let mut snap = app.snapshot().clone();
    snap.auth_error = Some(
        "Неверный логин или пароль. Проверьте введённые данные и повторите попытку.".to_string(),
    );
    snap.secret_store_warning = Some(
        "Системное хранилище секретов недоступно — сессия не сохранится после перезапуска"
            .to_string(),
    );
    app.apply_snapshot(snap);
    app
}

/// Renders the Stage 0 welcome card offscreen and returns RGBA8 pixels.
pub fn render_welcome_card(width: u32, height: u32, scale: f32) -> Result<Vec<u8>, String> {
    let mut renderer = HeadlessRenderer::new(width, height)?;
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(scale);
    let mut list = DrawList::new();
    build_welcome_card(width, height, scale, &mut ts, &mut icons, &mut list);
    renderer.render(&list)
}

/// Renders the Stage 0 welcome card offscreen and writes it to `path` as PNG.
pub fn write_welcome_card_png(
    path: &Path,
    width: u32,
    height: u32,
    scale: f32,
) -> Result<Vec<u8>, String> {
    let rgba = render_welcome_card(width, height, scale)?;
    write_png(path, width, height, &rgba)?;
    Ok(rgba)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rudis_draw::{Rect, TextureId, palette};
    use std::collections::HashSet;

    #[test]
    fn smoke_render_png() {
        let path = std::env::temp_dir().join("rudis-stage0-smoke.png");
        let (w, h, scale) = (960, 540, 2.0);
        let rgba = write_welcome_card_png(&path, w, h, scale).expect("render welcome card PNG");
        assert_eq!(rgba.len(), (w * h * 4) as usize);

        // Pixels must be non-black and non-uniform (bg, surface, accent, text, icons).
        let mut distinct = HashSet::new();
        let mut bright_pixels = 0usize;
        for px in rgba.chunks_exact(4) {
            if distinct.len() < 32 {
                distinct.insert([px[0], px[1], px[2]]);
            }
            if px[0] > 180 || px[1] > 180 || px[2] > 180 {
                bright_pixels += 1;
            }
        }
        assert!(
            distinct.len() >= 8,
            "expected rich multi-colour render, found only {} distinct RGB values",
            distinct.len()
        );
        assert!(
            bright_pixels > 500,
            "expected bright text/icon pixels, found {bright_pixels}"
        );

        // Verify the file on disk is a valid RGBA8 PNG matching the rendered buffer.
        let file = std::fs::File::open(&path).expect("open written PNG");
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = decoder.read_info().expect("decode PNG header");
        let info = reader.info();
        assert_eq!(info.width, w);
        assert_eq!(info.height, h);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        let mut decoded = vec![0u8; reader.output_buffer_size().expect("png output buffer size")];
        let out = reader.next_frame(&mut decoded).expect("decode PNG frame");
        assert_eq!(&decoded[..out.buffer_size()], rgba.as_slice());
    }

    #[test]
    fn solid_and_rounded_rect_pixels() {
        let (w, h) = (64, 64);
        let mut renderer = HeadlessRenderer::new(w, h).expect("HeadlessRenderer");
        assert_eq!(renderer.size(), (w, h));
        assert!(
            renderer.gl_version().contains("OpenGL ES 3"),
            "expected GLES 3 context, got {}",
            renderer.gl_version()
        );
        assert!(renderer.is_embedded());

        let mut list = DrawList::new();
        list.begin(w, h, 1.0, Some(palette::BG));
        list.rounded_rect(Rect::new(8.0, 8.0, 48.0, 48.0), [12.0; 4], palette::ACCENT);
        let rgba = renderer.render(&list).expect("render");
        let px = |x: u32, y: u32| -> [u8; 4] {
            let i = ((y * w + x) * 4) as usize;
            [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
        };
        let near = |a: [u8; 4], b: [u8; 4]| (0..4).all(|i| (a[i] as i32 - b[i] as i32).abs() <= 1);
        assert!(near(px(32, 32), palette::ACCENT.to_rgba8()));
        assert!(near(px(2, 2), palette::BG.to_rgba8()));
        // Corner of the rounded rect is background due to 12px radius.
        assert!(near(px(8, 8), palette::BG.to_rgba8()));
    }

    #[test]
    fn texture_sub_image_update_same_size() {
        let (w, h) = (32, 32);
        let mut renderer = HeadlessRenderer::new(w, h).expect("HeadlessRenderer");
        let tex = TextureId(7);
        let rect = Rect::new(0.0, 0.0, w as f32, h as f32);
        let uv = [0.0, 0.0, 1.0, 1.0];
        let near = |a: [u8; 4], b: [u8; 4]| (0..4).all(|i| (a[i] as i32 - b[i] as i32).abs() <= 2);

        // Initial upload (tex_image_2d): 4x4 solid red.
        let red_pixels = [255u8, 0, 0, 255].repeat(4 * 4);
        let mut list = DrawList::new();
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &red_pixels);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba1 = renderer.render(&list).expect("render initial texture");
        let i = ((16 * w + 16) * 4) as usize;
        assert!(
            near(
                [rgba1[i], rgba1[i + 1], rgba1[i + 2], rgba1[i + 3]],
                [255, 0, 0, 255]
            ),
            "expected red pixel, got {:?}",
            &rgba1[i..i + 4]
        );

        // Same-size update (tex_sub_image_2d hot path): 4x4 solid green.
        let green_pixels = [0u8, 255, 0, 255].repeat(4 * 4);
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &green_pixels);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba2 = renderer.render(&list).expect("render updated texture");
        assert!(
            near(
                [rgba2[i], rgba2[i + 1], rgba2[i + 2], rgba2[i + 3]],
                [0, 255, 0, 255]
            ),
            "expected green pixel after sub-image update, got {:?}",
            &rgba2[i..i + 4]
        );
    }

    #[test]
    fn texture_reallocate_on_resize() {
        let (w, h) = (32, 32);
        let mut renderer = HeadlessRenderer::new(w, h).expect("HeadlessRenderer");
        let tex = TextureId(9);
        let rect = Rect::new(0.0, 0.0, w as f32, h as f32);
        let uv = [0.0, 0.0, 1.0, 1.0];
        let px = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
            let i = ((y * w + x) * 4) as usize;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        let near = |a: [u8; 4], b: [u8; 4]| (0..4).all(|i| (a[i] as i32 - b[i] as i32).abs() <= 2);

        // Initial 2x2 solid red texture.
        let red_2x2 = [255u8, 0, 0, 255].repeat(2 * 2);
        let mut list = DrawList::new();
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 2, 2, &red_2x2);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba1 = renderer.render(&list).expect("render 2x2 texture");
        assert!(near(px(&rgba1, 16, 16), [255, 0, 0, 255]));

        // Resize to 4x4: left half blue, right half yellow.
        let mut split_4x4 = Vec::with_capacity(4 * 4 * 4);
        for _y in 0..4 {
            for x in 0..4 {
                if x < 2 {
                    split_4x4.extend_from_slice(&[0, 0, 255, 255]);
                } else {
                    split_4x4.extend_from_slice(&[255, 255, 0, 255]);
                }
            }
        }
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &split_4x4);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba2 = renderer.render(&list).expect("render resized 4x4 texture");
        assert!(
            near(px(&rgba2, 4, 16), [0, 0, 255, 255]),
            "expected blue on left half after resize, got {:?}",
            px(&rgba2, 4, 16)
        );
        assert!(
            near(px(&rgba2, 28, 16), [255, 255, 0, 255]),
            "expected yellow on right half after resize, got {:?}",
            px(&rgba2, 28, 16)
        );

        // Follow-up same-size 4x4 update (proves cached dimensions updated to 4x4).
        let cyan_4x4 = [0u8, 255, 255, 255].repeat(4 * 4);
        list.begin(w, h, 1.0, Some(palette::BG));
        list.upload_texture(tex, 4, 4, &cyan_4x4);
        list.image(rect, tex, uv, 0.0, 1.0);
        let rgba3 = renderer
            .render(&list)
            .expect("render post-resize sub-image update");
        assert!(near(px(&rgba3, 4, 16), [0, 255, 255, 255]));
        assert!(near(px(&rgba3, 28, 16), [0, 255, 255, 255]));
    }

    #[test]
    fn headless_render_auth_scenes_qhd() {
        let out_dir = std::env::temp_dir().join("rudis-task15-scenes");
        let (w, h, scale) = (2560, 1440, 1.333f32);
        let scenes: [(&str, UiApp); 3] = [
            ("auth-guest.png", scene_auth_guest()),
            ("auth-login.png", scene_auth_login()),
            ("auth-error.png", scene_auth_error()),
        ];

        let mut rendered_buffers = Vec::with_capacity(scenes.len());
        for (filename, mut app) in scenes {
            let path = out_dir.join(filename);
            let rgba = render_ui_scene_png(&path, w, h, scale, &mut app)
                .unwrap_or_else(|e| panic!("render {filename}: {e}"));
            assert_eq!(rgba.len(), (w * h * 4) as usize);

            let meta = std::fs::metadata(&path).expect("PNG file metadata");
            assert!(
                meta.len() > 10_000,
                "{filename} unexpectedly small: {}",
                meta.len()
            );

            let file = std::fs::File::open(&path).expect("open rendered PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let reader = decoder.read_info().expect("decode PNG header");
            let info = reader.info();
            assert_eq!(info.width, w, "{filename} width");
            assert_eq!(info.height, h, "{filename} height");
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(info.bit_depth, png::BitDepth::Eight);

            rendered_buffers.push(rgba);
        }

        // Each auth scene must produce visibly distinct pixels.
        assert_ne!(rendered_buffers[0], rendered_buffers[1]);
        assert_ne!(rendered_buffers[1], rendered_buffers[2]);
        assert_ne!(rendered_buffers[0], rendered_buffers[2]);
    }
}
