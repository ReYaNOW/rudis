//! Backend-neutral list of drawing commands: the only thing UI code produces.
//!
//! The UI records quads (solid, rounded, gradient, glyph, image), clip push/pop,
//! atlas uploads and texture uploads/frees; an executor (`rudis-gl` on a device,
//! `rudis-headless` in tests) replays them. Coordinates passed to the public
//! methods are in dp and multiplied by the list's `scale`, except `glyph_px*`
//! and `image_px`, which take physical pixels already aligned by the caller. Everything
//! stored is in physical pixels, top-left origin. The list is meant to be
//! reused: `begin` clears it and keeps the capacity.
//!
//! Textures are premultiplied RGBA; `rudis-gl` filters them linearly and blends
//! every quad with `ONE, ONE_MINUS_SRC_ALPHA` (quad colours are straight sRGB
//! and are premultiplied by the executor). Texture uploads and frees are
//! executor commands, applied before any quad of the list.

use crate::geometry::{Color, IRect, Rect};

/// Side of the square single-channel (R8) glyph atlas texture, in pixels.
/// 2048 is the minimum `GL_MAX_TEXTURE_SIZE` guaranteed by OpenGL ES 3.0.
pub const ATLAS_SIZE: u32 = 2048;

/// Opaque id of an RGBA texture owned by the executor. Ids are chosen by the
/// UI; reusing an id after `free_texture` is allowed.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TextureId(pub u32);

/// What the fragment stage does with a quad (`Quad::params[0]`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum QuadKind {
    /// Flat colour.
    Solid = 0,
    /// Anti-aliased rounded rectangle; per-corner radii in `Quad::params[1..5]`
    /// px, border width in `Quad::params[5]` px (0 = filled).
    Rounded = 1,
    /// Alpha mask from the glyph atlas (`uv` in normalized atlas coords) tinted
    /// with `color`; the rotation angle is `Quad::params[6]` radians.
    Glyph = 2,
    /// Linear gradient from `color` to `color2` along the direction in
    /// `Quad::params[7]` (`GradientDir`); per-corner radii as in `Rounded`.
    Gradient = 3,
    /// RGBA texture `Quad::tex`, sampled with `uv`, `radius` in `params[1]` px,
    /// alpha in `color.a`.
    Image = 4,
    /// Planar YUV 4:2:0 (I420) texture `Quad::tex` (Y/U/V R8 planes), sampled
    /// with `uv`, `radius` in `params[1]` px, rotation angle in `params[6]` rad,
    /// `YuvColorSpace` in `params[7]`, alpha in `color.a`.
    YuvI420 = 5,
}

/// Color matrix and range for `QuadKind::YuvI420` (`Quad::params[7]`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum YuvColorSpace {
    /// ITU-R BT.601 limited range (`Y: 16..235`, `U/V: 16..240`).
    Bt601Limited = 0,
    /// ITU-R BT.709 limited range (`Y: 16..235`, `U/V: 16..240`).
    Bt709Limited = 1,
    /// ITU-R BT.601 full range (`0..255`).
    Bt601Full = 2,
    /// ITU-R BT.709 full range (`0..255`).
    Bt709Full = 3,
}

/// Parameters for [`DrawList::yuv_image`].
#[derive(Debug, Clone, Copy)]
pub struct YuvImageParams {
    pub uv: [f32; 4],
    pub radius: f32,
    pub alpha: f32,
    pub color_space: YuvColorSpace,
    pub angle_rad: f32,
}

/// Axis of a linear gradient (`Quad::params[7]`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GradientDir {
    /// The "from" colour is the top edge, the "to" colour the bottom edge.
    Vertical = 0,
    /// The "from" colour is the left edge, the "to" colour the right edge.
    Horizontal = 1,
}

/// One instance record, uploaded to the GPU verbatim. Its size is not fixed by
/// the contract (the frame bench judges it).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Quad {
    /// x, y, w, h in physical pixels.
    pub rect: [f32; 4],
    /// u0, v0, u1, v1 in normalized texture coordinates (glyphs, images).
    pub uv: [f32; 4],
    /// Straight-alpha sRGB colour; the gradient's "from" colour.
    pub color: [f32; 4],
    /// Straight-alpha sRGB colour; the gradient's "to" colour (equal to
    /// `color` for the other kinds).
    pub color2: [f32; 4],
    /// `[kind, radius top-left, top-right, bottom-right, bottom-left (px),
    /// border width px, rotation angle rad, gradient direction]`.
    pub params: [f32; 8],
    /// `TextureId` for `QuadKind::Image` and `QuadKind::YuvI420`, 0 otherwise.
    pub tex: u32,
}

unsafe impl bytemuck::Zeroable for Quad {}
unsafe impl bytemuck::Pod for Quad {}

impl Quad {
    pub fn kind(&self) -> QuadKind {
        match self.params[0] as u32 {
            1 => QuadKind::Rounded,
            2 => QuadKind::Glyph,
            3 => QuadKind::Gradient,
            4 => QuadKind::Image,
            5 => QuadKind::YuvI420,
            _ => QuadKind::Solid,
        }
    }
}

/// Executor commands, in call order.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum DrawCmd {
    /// Draw `quads[start..end]` in one batch.
    Quads { start: u32, end: u32 },
    /// Set the scissor for the following batches; `None` = whole viewport.
    Clip(Option<IRect>),
    /// Upload premultiplied RGBA pixels to a texture; applied before any quad
    /// of the list, in call order.
    UploadTexture(TextureUpload),
    /// Upload planar I420 (Y/U/V R8) planes to a YUV texture; applied before
    /// any quad of the list, in call order.
    UploadYuvI420(YuvI420Upload),
    /// Free a texture (unknown ids are ignored); applied before any quad of
    /// the list, in call order.
    FreeTexture(TextureId),
}

/// "Write these pixels into this texture": `w*h*4` premultiplied RGBA bytes at
/// `DrawList::texture_pixels()[offset..]`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TextureUpload {
    pub tex: TextureId,
    pub w: u32,
    pub h: u32,
    pub offset: usize,
}

/// "Write these tightly packed I420 planes into this texture": `Y = w*h`,
/// `U = cw*ch`, `V = cw*ch` (where `cw = w.div_ceil(2)`, `ch = h.div_ceil(2)`)
/// stored consecutively at `DrawList::texture_pixels()[offset..]`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct YuvI420Upload {
    pub tex: TextureId,
    pub w: u32,
    pub h: u32,
    pub offset: usize,
}

/// "Write these pixels into the atlas region": `w*h` bytes (R8, tightly packed
/// rows) at `DrawList::upload_pixels()[offset..]`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AtlasUpload {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub offset: usize,
}

/// Replays a [`DrawList`]: uploads and frees first, then quads and clips.
///
/// The primary implementation is `rudis_gl::GlExecutor`. After a lost context
/// the shell creates a new executor from a fresh loader and drops the old one
/// without touching the dead context.
pub trait Executor {
    /// Executes one frame. Texture and atlas uploads/frees are applied before
    /// the quad and clip commands.
    fn execute(&mut self, list: &DrawList);

    /// Reads the current target as straight-alpha RGBA, top-left origin.
    fn read_rgba(&mut self, w: u32, h: u32) -> Vec<u8>;
}

/// A frame's worth of drawing commands. See the module docs.
#[derive(Debug)]
pub struct DrawList {
    scale: f32,
    viewport: (u32, u32),
    clear: Option<Color>,
    quads: Vec<Quad>,
    cmds: Vec<DrawCmd>,
    /// Active clips in px; the bottom entry is the viewport.
    clip_stack: Vec<IRect>,
    uploads: Vec<AtlasUpload>,
    upload_pixels: Vec<u8>,
    texture_pixels: Vec<u8>,
}

impl Default for DrawList {
    fn default() -> Self {
        Self::new()
    }
}

impl DrawList {
    pub fn new() -> Self {
        Self {
            scale: 1.0,
            viewport: (0, 0),
            clear: None,
            quads: Vec::new(),
            cmds: Vec::new(),
            clip_stack: Vec::new(),
            uploads: Vec::new(),
            upload_pixels: Vec::new(),
            texture_pixels: Vec::new(),
        }
    }

    /// Starts a new frame of `width`x`height` physical pixels at density
    /// `scale` (px per dp); `clear` fills the target first. Keeps capacity.
    pub fn begin(&mut self, width: u32, height: u32, scale: f32, clear: Option<Color>) {
        self.scale = scale;
        self.viewport = (width, height);
        self.clear = clear;
        self.quads.clear();
        self.cmds.clear();
        self.clip_stack.clear();
        self.clip_stack.push(IRect {
            x: 0,
            y: 0,
            w: width as i32,
            h: height as i32,
        });
        self.uploads.clear();
        self.upload_pixels.clear();
        self.texture_pixels.clear();
    }

    /// Releases excess capacity from transient frame buffers (`upload_pixels`,
    /// `texture_pixels`, `quads`, `cmds`), e.g. after a call ends.
    pub fn shrink_transient_buffers(&mut self) {
        self.upload_pixels.shrink_to_fit();
        self.texture_pixels.shrink_to_fit();
        self.quads.shrink_to_fit();
        self.cmds.shrink_to_fit();
    }

    /// Density: physical pixels per dp.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Target size in physical pixels.
    pub fn viewport(&self) -> (u32, u32) {
        self.viewport
    }

    pub fn clear_color(&self) -> Option<Color> {
        self.clear
    }

    pub fn quads(&self) -> &[Quad] {
        &self.quads
    }

    pub fn cmds(&self) -> &[DrawCmd] {
        &self.cmds
    }

    pub fn uploads(&self) -> &[AtlasUpload] {
        &self.uploads
    }

    pub fn upload_pixels(&self) -> &[u8] {
        &self.upload_pixels
    }

    /// Premultiplied RGBA bytes addressed by `DrawCmd::UploadTexture::offset`.
    pub fn texture_pixels(&self) -> &[u8] {
        &self.texture_pixels
    }

    /// Flat rectangle, dp; edges snapped to whole pixels.
    pub fn rect(&mut self, r: Rect, color: Color) {
        let px = r.scaled(self.scale).snapped();
        self.push(px, [0.0; 4], color, color, solid_params(), 0);
    }

    /// Filled rounded rectangle, dp; anti-aliased corners. Radii are in dp, in
    /// the order top-left, top-right, bottom-right, bottom-left, and are
    /// clamped to half the shorter side.
    pub fn rounded_rect(&mut self, r: Rect, radii: [f32; 4], color: Color) {
        let px = r.scaled(self.scale).snapped();
        let rad = self.px_radii(px, radii);
        let params = rounded_params(rad, 0.0);
        self.push(px, [0.0; 4], color, color, params, 0);
    }

    /// Rounded rectangle outline `width` dp thick, drawn inside `r`; at least
    /// one physical pixel. Radii as in `rounded_rect`.
    pub fn rounded_rect_border(&mut self, r: Rect, radii: [f32; 4], width: f32, color: Color) {
        let px = r.scaled(self.scale).snapped();
        let rad = self.px_radii(px, radii);
        let border = (width * self.scale).max(1.0);
        let params = rounded_params(rad, border);
        self.push(px, [0.0; 4], color, color, params, 0);
    }

    /// Linear gradient inside a rounded rectangle (radii as in `rounded_rect`).
    pub fn gradient(&mut self, r: Rect, radii: [f32; 4], from: Color, to: Color, dir: GradientDir) {
        let px = r.scaled(self.scale).snapped();
        let rad = self.px_radii(px, radii);
        let mut params = rounded_params(rad, 0.0);
        params[0] = QuadKind::Gradient as u32 as f32;
        params[7] = dir as u32 as f32;
        self.push(px, [0.0; 4], from, to, params, 0);
    }

    /// Glyph quad in physical pixels (already pixel-aligned by the text code).
    pub fn glyph_px(&mut self, rect_px: Rect, uv: [f32; 4], color: Color) {
        self.push(rect_px, uv, color, color, glyph_params(0.0), 0);
    }

    /// Glyph quad rotated by `angle_rad` around its centre; `rect_px` is the
    /// unrotated bounds in physical pixels (already pixel-aligned by the text
    /// code).
    pub fn glyph_px_rotated(&mut self, rect_px: Rect, uv: [f32; 4], color: Color, angle_rad: f32) {
        self.push(rect_px, uv, color, color, glyph_params(angle_rad), 0);
    }

    /// RGBA texture quad, dp; `uv` in normalized texture coordinates, `radius`
    /// dp (clamped to half the shorter side), `alpha` multiplies the texture.
    pub fn image(&mut self, r: Rect, tex: TextureId, uv: [f32; 4], radius: f32, alpha: f32) {
        self.image_px(r.scaled(self.scale), tex, uv, radius * self.scale, alpha);
    }

    /// RGBA texture quad rotated by `angle_rad` around its centre, dp; `uv` in
    /// normalized texture coordinates, `radius` dp (clamped to half the shorter
    /// side), `alpha` multiplies the texture.
    pub fn image_rotated(
        &mut self,
        rect: Rect,
        tex: TextureId,
        uv: [f32; 4],
        radius: f32,
        alpha: f32,
        angle_rad: f32,
    ) {
        self.push_image_px(
            rect.scaled(self.scale),
            tex,
            uv,
            radius * self.scale,
            alpha,
            angle_rad,
        );
    }

    /// RGBA texture quad in physical pixels; `uv` in normalized texture
    /// coordinates, `radius_px` in physical pixels (clamped to half the shorter
    /// side), `alpha` multiplies the texture.
    pub fn image_px(
        &mut self,
        rect_px: Rect,
        tex: TextureId,
        uv: [f32; 4],
        radius_px: f32,
        alpha: f32,
    ) {
        self.push_image_px(rect_px, tex, uv, radius_px, alpha, 0.0);
    }

    fn push_image_px(
        &mut self,
        rect_px: Rect,
        tex: TextureId,
        uv: [f32; 4],
        radius_px: f32,
        alpha: f32,
        angle_rad: f32,
    ) {
        let px = rect_px.snapped();
        let radius = radius_px.clamp(0.0, (px.w * 0.5).min(px.h * 0.5));
        let color = Color {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: alpha.clamp(0.0, 1.0),
        };
        let params = [
            QuadKind::Image as u32 as f32,
            radius,
            0.0,
            0.0,
            0.0,
            0.0,
            angle_rad,
            0.0,
        ];
        self.push(px, uv, color, color, params, tex.0);
    }

    /// Planar YUV/I420 video quad, dp; `params.uv` in normalized texture coordinates,
    /// `params.radius` dp (clamped to half the shorter side), `params.alpha` multiplies
    /// the output, `params.color_space` selects BT.601/BT.709 limited/full, and
    /// `params.angle_rad` rotates around the quad centre.
    pub fn yuv_image(&mut self, rect: Rect, tex: TextureId, params: YuvImageParams) {
        let px = rect.scaled(self.scale).snapped();
        let max_r = (px.w * 0.5).min(px.h * 0.5).max(0.0);
        let radius_px = (params.radius * self.scale).clamp(0.0, max_r);
        let color = Color {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: params.alpha.clamp(0.0, 1.0),
        };
        let quad_params = [
            QuadKind::YuvI420 as u32 as f32,
            radius_px,
            0.0,
            0.0,
            0.0,
            0.0,
            params.angle_rad,
            params.color_space as u32 as f32,
        ];
        self.push(px, params.uv, color, color, quad_params, tex.0);
    }

    /// Restricts following drawing to `r` (dp) intersected with the current clip.
    pub fn push_clip(&mut self, r: Rect) {
        let top = self.current_clip();
        let next = IRect::from_rect(&r.scaled(self.scale)).intersect(&top);
        self.clip_stack.push(next);
        self.set_clip_cmd(Some(next));
    }

    /// Restores the clip active before the matching `push_clip`.
    pub fn pop_clip(&mut self) {
        if self.clip_stack.len() > 1 {
            self.clip_stack.pop();
        }
        let clip = if self.clip_stack.len() > 1 {
            Some(self.current_clip())
        } else {
            None
        };
        self.set_clip_cmd(clip);
    }

    /// Current clip in px (the viewport when nothing is pushed).
    pub fn current_clip(&self) -> IRect {
        self.clip_stack.last().copied().unwrap_or_default()
    }

    /// Queues `pixels` (R8, `w*h`, tight rows) for atlas region (x, y, w, h).
    /// Uploads are applied by the executor before any quad of this list.
    pub fn upload_atlas_region(&mut self, x: u32, y: u32, w: u32, h: u32, pixels: &[u8]) {
        debug_assert_eq!(pixels.len(), (w * h) as usize);
        let offset = self.upload_pixels.len();
        self.upload_pixels.extend_from_slice(pixels);
        self.uploads.push(AtlasUpload { x, y, w, h, offset });
    }

    /// Queues premultiplied RGBA pixels (`w*h*4` bytes, tight rows) for
    /// texture `tex`. A zero width or height is skipped: such a texture cannot
    /// be created on GL and would sample as opaque black. A length other than
    /// `w*h*4` trips a `debug_assert` and is skipped in release. The executor
    /// applies the upload before quads.
    pub fn upload_texture(&mut self, tex: TextureId, w: u32, h: u32, rgba_premul: &[u8]) {
        if w == 0 || h == 0 {
            return;
        }
        let expected = w as usize * h as usize * 4;
        debug_assert_eq!(
            rgba_premul.len(),
            expected,
            "RGBA texture data must be w*h*4 bytes"
        );
        if rgba_premul.len() != expected {
            return;
        }
        let offset = self.texture_pixels.len();
        self.texture_pixels.extend_from_slice(rgba_premul);
        self.cmds
            .push(DrawCmd::UploadTexture(TextureUpload { tex, w, h, offset }));
    }

    /// Queues tightly packed planar I420 (Y/U/V R8) planes for texture `tex`.
    /// `Y` must be `w*h` bytes, and `U`/`V` must each be `cw*ch` bytes where
    /// `cw = w.div_ceil(2)` and `ch = h.div_ceil(2)`. Zero dimensions or
    /// mismatched plane lengths are silently skipped (no-op without panic).
    pub fn upload_yuv_i420(
        &mut self,
        tex: TextureId,
        w: u32,
        h: u32,
        y: &[u8],
        u: &[u8],
        v: &[u8],
    ) {
        if w == 0 || h == 0 {
            return;
        }
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let Some(y_len) = (w as usize).checked_mul(h as usize) else {
            return;
        };
        let Some(c_len) = (cw as usize).checked_mul(ch as usize) else {
            return;
        };
        if y.len() != y_len || u.len() != c_len || v.len() != c_len {
            return;
        }
        let Some(total) = c_len.checked_mul(2).and_then(|cc| y_len.checked_add(cc)) else {
            return;
        };
        let offset = self.texture_pixels.len();
        self.texture_pixels.reserve(total);
        self.texture_pixels.extend_from_slice(y);
        self.texture_pixels.extend_from_slice(u);
        self.texture_pixels.extend_from_slice(v);
        self.cmds
            .push(DrawCmd::UploadYuvI420(YuvI420Upload { tex, w, h, offset }));
    }

    /// Queues freeing of texture `tex`; the id may be reused afterwards.
    /// Unknown ids are ignored by the executor. Applied before quads.
    pub fn free_texture(&mut self, tex: TextureId) {
        self.cmds.push(DrawCmd::FreeTexture(tex));
    }

    fn px_radii(&self, px: Rect, radii: [f32; 4]) -> [f32; 4] {
        let max = (px.w * 0.5).min(px.h * 0.5);
        radii.map(|r| (r * self.scale).clamp(0.0, max))
    }

    fn push(
        &mut self,
        r: Rect,
        uv: [f32; 4],
        color: Color,
        color2: Color,
        params: [f32; 8],
        tex: u32,
    ) {
        if r.w <= 0.0 || r.h <= 0.0 || (color.a <= 0.0 && color2.a <= 0.0) {
            return;
        }
        // CPU cull against the active clip: invisible quads cost no GPU work.
        let c = self.current_clip();
        if r.right() <= c.x as f32
            || r.x >= (c.x + c.w) as f32
            || r.bottom() <= c.y as f32
            || r.y >= (c.y + c.h) as f32
        {
            return;
        }
        let index = self.quads.len() as u32;
        self.quads.push(Quad {
            rect: [r.x, r.y, r.w, r.h],
            uv,
            color: [color.r, color.g, color.b, color.a],
            color2: [color2.r, color2.g, color2.b, color2.a],
            params,
            tex,
        });
        match self.cmds.last_mut() {
            Some(DrawCmd::Quads { end, .. }) if *end == index => *end = index + 1,
            _ => self.cmds.push(DrawCmd::Quads {
                start: index,
                end: index + 1,
            }),
        }
    }

    fn set_clip_cmd(&mut self, clip: Option<IRect>) {
        match self.cmds.last_mut() {
            // Consecutive clip changes with nothing drawn between collapse.
            Some(DrawCmd::Clip(prev)) => *prev = clip,
            _ => self.cmds.push(DrawCmd::Clip(clip)),
        }
    }
}

fn solid_params() -> [f32; 8] {
    [
        QuadKind::Solid as u32 as f32,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
    ]
}

/// `[Rounded, radii 4, border, angle 0, gradient dir 0]`.
fn rounded_params(radii: [f32; 4], border: f32) -> [f32; 8] {
    [
        QuadKind::Rounded as u32 as f32,
        radii[0],
        radii[1],
        radii[2],
        radii[3],
        border,
        0.0,
        0.0,
    ]
}

/// `[Glyph, 0, 0, 0, 0, 0, angle, 0]`.
fn glyph_params(angle: f32) -> [f32; 8] {
    [
        QuadKind::Glyph as u32 as f32,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        angle,
        0.0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::palette;

    const SCALE: f32 = 2.0;

    fn list() -> DrawList {
        let mut l = DrawList::new();
        l.begin(100, 100, SCALE, Some(palette::BG));
        l
    }

    #[test]
    fn begin_sets_viewport_and_clears_previous_frame() {
        let mut l = list();
        l.rect(Rect::new(0.0, 0.0, 10.0, 10.0), palette::TEXT);
        l.upload_atlas_region(0, 0, 1, 1, &[7]);
        l.upload_texture(TextureId(1), 1, 1, &[1, 2, 3, 4]);
        l.free_texture(TextureId(1));
        l.begin(50, 60, 1.5, None);
        assert_eq!(l.viewport(), (50, 60));
        assert_eq!(l.scale(), 1.5);
        assert_eq!(l.clear_color(), None);
        assert!(l.quads().is_empty());
        assert!(l.cmds().is_empty());
        assert!(l.uploads().is_empty());
        assert!(l.upload_pixels().is_empty());
        assert!(l.texture_pixels().is_empty());
        assert_eq!(
            l.current_clip(),
            IRect {
                x: 0,
                y: 0,
                w: 50,
                h: 60
            }
        );
    }

    #[test]
    fn rect_scales_and_snaps_to_whole_pixels() {
        let mut l = list();
        l.rect(Rect::new(1.2, 2.6, 10.1, 4.3), palette::ACCENT);
        let q = l.quads()[0];
        assert_eq!(q.rect, [2.0, 5.0, 21.0, 9.0]);
        assert_eq!(q.uv, [0.0; 4]);
        assert_eq!(
            q.color,
            [palette::ACCENT.r, palette::ACCENT.g, palette::ACCENT.b, 1.0]
        );
        assert_eq!(q.kind(), QuadKind::Solid);
        assert_eq!(q.tex, 0);
        assert_eq!(l.cmds(), &[DrawCmd::Quads { start: 0, end: 1 }]);
    }

    #[test]
    fn zero_size_and_transparent_quads_are_skipped() {
        let mut l = list();
        l.rect(Rect::new(0.0, 0.0, 0.0, 10.0), palette::TEXT);
        l.rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::TRANSPARENT);
        assert!(l.quads().is_empty());
        assert!(l.cmds().is_empty());
        // A gradient from transparent to opaque is visible and kept.
        l.gradient(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            [0.0; 4],
            Color::TRANSPARENT,
            palette::TEXT,
            GradientDir::Vertical,
        );
        assert_eq!(l.quads().len(), 1);
    }

    #[test]
    fn rounded_rect_scales_clamps_radii_and_keeps_fill() {
        let mut l = list();
        // px rect 40x20 at scale 2: radii clamp to half the shorter side (10).
        l.rounded_rect(
            Rect::new(0.0, 0.0, 20.0, 10.0),
            [2.0, 20.0, -1.0, 3.0],
            palette::SURFACE,
        );
        let q = l.quads()[0];
        assert_eq!(q.kind(), QuadKind::Rounded);
        assert_eq!(&q.params[1..5], &[4.0, 10.0, 0.0, 6.0]);
        assert_eq!(q.params[5], 0.0, "filled");
        assert_eq!(q.color, q.color2);
    }

    #[test]
    fn rounded_rect_border_is_at_least_one_pixel() {
        let mut l = list();
        l.rounded_rect_border(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            [1.0; 4],
            0.1,
            palette::BORDER,
        );
        l.rounded_rect_border(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            [1.0; 4],
            0.75,
            palette::BORDER,
        );
        assert_eq!(l.quads()[0].params[5], 1.0);
        assert_eq!(l.quads()[1].params[5], 1.5);
        assert_eq!(l.quads()[0].kind(), QuadKind::Rounded);
    }

    #[test]
    fn gradient_records_two_colours_and_direction() {
        let mut l = list();
        let from = palette::ACCENT;
        let to = palette::BG;
        l.gradient(
            Rect::new(0.0, 0.0, 20.0, 10.0),
            [1.0, 2.0, 3.0, 4.0],
            from,
            to,
            GradientDir::Horizontal,
        );
        l.gradient(
            Rect::new(0.0, 0.0, 20.0, 10.0),
            [0.0; 4],
            from,
            to,
            GradientDir::Vertical,
        );
        let q = l.quads()[0];
        assert_eq!(q.kind(), QuadKind::Gradient);
        assert_eq!(q.color, [from.r, from.g, from.b, from.a]);
        assert_eq!(q.color2, [to.r, to.g, to.b, to.a]);
        assert_eq!(&q.params[1..5], &[2.0, 4.0, 6.0, 8.0]);
        assert_eq!(q.params[7], GradientDir::Horizontal as u32 as f32);
        assert_eq!(l.quads()[1].params[7], GradientDir::Vertical as u32 as f32);
    }

    #[test]
    fn glyph_px_records_an_atlas_quad() {
        let mut l = list();
        l.glyph_px(
            Rect::new(3.0, 4.0, 5.0, 6.0),
            [0.1, 0.2, 0.3, 0.4],
            palette::TEXT,
        );
        let q = l.quads()[0];
        assert_eq!(q.kind(), QuadKind::Glyph);
        assert_eq!(q.rect, [3.0, 4.0, 5.0, 6.0], "glyph rects are already px");
        assert_eq!(q.uv, [0.1, 0.2, 0.3, 0.4]);
        assert_eq!(q.params[6], 0.0);
        assert_eq!(q.tex, 0);
    }

    #[test]
    fn glyph_px_rotated_records_the_angle() {
        let mut l = list();
        l.glyph_px_rotated(
            Rect::new(3.0, 4.0, 5.0, 6.0),
            [0.1, 0.2, 0.3, 0.4],
            palette::TEXT,
            0.7,
        );
        let q = l.quads()[0];
        assert_eq!(q.kind(), QuadKind::Glyph);
        assert_eq!(q.rect, [3.0, 4.0, 5.0, 6.0]);
        assert_eq!(q.params[6], 0.7);
    }

    #[test]
    fn image_records_texture_uv_radius_and_alpha() {
        let mut l = list();
        l.image(
            Rect::new(5.0, 6.0, 10.0, 8.0),
            TextureId(42),
            [0.0, 0.0, 1.0, 1.0],
            3.0,
            0.5,
        );
        let q = l.quads()[0];
        assert_eq!(q.kind(), QuadKind::Image);
        assert_eq!(q.rect, [10.0, 12.0, 20.0, 16.0]);
        assert_eq!(q.uv, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(q.params[1], 6.0, "radius is dp scaled to px");
        assert_eq!(q.tex, 42);
        assert_eq!(q.color, [1.0, 1.0, 1.0, 0.5]);
        // Any id the UI chooses is accepted, including one never uploaded.
        l.image(
            Rect::new(0.0, 0.0, 1.0, 1.0),
            TextureId(9_999),
            [0.0; 4],
            0.0,
            1.0,
        );
        assert_eq!(l.quads()[1].tex, 9_999);
    }

    #[test]
    fn image_px_records_physical_pixels_without_rescaling() {
        let mut l = DrawList::new();
        l.begin(200, 200, 1.333, Some(palette::BG));
        l.image_px(
            Rect::new(11.0, 13.0, 20.0, 16.0),
            TextureId(42),
            [0.1, 0.2, 0.9, 0.8],
            5.0,
            0.5,
        );
        let q = l.quads()[0];
        assert_eq!(q.kind(), QuadKind::Image);
        assert_eq!(
            q.rect,
            [11.0, 13.0, 20.0, 16.0],
            "rect_px is not multiplied by scale"
        );
        assert_eq!(q.uv, [0.1, 0.2, 0.9, 0.8]);
        assert_eq!(q.params[1], 5.0, "radius_px is not multiplied by scale");
        assert_eq!(q.tex, 42);
        assert_eq!(q.color, [1.0, 1.0, 1.0, 0.5]);
        assert_eq!(q.color2, q.color);

        // Radius clamps to half the shorter side; alpha clamps to 0..=1.
        l.image_px(
            Rect::new(0.0, 0.0, 20.0, 16.0),
            TextureId(43),
            [0.0, 0.0, 1.0, 1.0],
            50.0,
            2.0,
        );
        let q2 = l.quads()[1];
        assert_eq!(q2.params[1], 8.0);
        assert_eq!(q2.color[3], 1.0);

        // Zero-alpha and clipped quads are skipped.
        l.image_px(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            TextureId(44),
            [0.0; 4],
            0.0,
            0.0,
        );
        l.image_px(
            Rect::new(250.0, 0.0, 10.0, 10.0),
            TextureId(45),
            [0.0; 4],
            0.0,
            1.0,
        );
        assert_eq!(l.quads().len(), 2);
    }

    #[test]
    fn upload_texture_records_command_and_bytes() {
        let mut l = list();
        l.upload_texture(TextureId(7), 2, 1, &[1, 2, 3, 4, 5, 6, 7, 8]);
        l.upload_texture(TextureId(8), 1, 1, &[9, 10, 11, 12]);
        assert_eq!(
            l.cmds(),
            &[
                DrawCmd::UploadTexture(TextureUpload {
                    tex: TextureId(7),
                    w: 2,
                    h: 1,
                    offset: 0
                }),
                DrawCmd::UploadTexture(TextureUpload {
                    tex: TextureId(8),
                    w: 1,
                    h: 1,
                    offset: 8
                }),
            ]
        );
        assert_eq!(l.texture_pixels(), &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn zero_sized_texture_upload_is_skipped() {
        let mut l = list();
        l.upload_texture(TextureId(1), 0, 0, &[]);
        l.upload_texture(TextureId(2), 0, 5, &[]);
        l.upload_texture(TextureId(3), 5, 0, &[]);
        assert!(l.cmds().is_empty());
        assert!(l.texture_pixels().is_empty());
    }

    #[test]
    fn free_texture_records_command() {
        let mut l = list();
        l.free_texture(TextureId(7));
        assert_eq!(l.cmds(), &[DrawCmd::FreeTexture(TextureId(7))]);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "w*h*4")]
    fn upload_texture_with_wrong_length_panics_in_debug() {
        list().upload_texture(TextureId(1), 2, 2, &[0; 4]);
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn upload_texture_with_wrong_length_is_skipped_in_release() {
        let mut l = list();
        l.upload_texture(TextureId(1), 2, 2, &[0; 4]);
        assert!(l.cmds().is_empty());
        assert!(l.texture_pixels().is_empty());
    }

    #[test]
    fn clip_intersects_nested_rects_and_culls_quads() {
        let mut l = list();
        l.push_clip(Rect::new(10.0, 10.0, 20.0, 20.0));
        assert_eq!(
            l.current_clip(),
            IRect {
                x: 20,
                y: 20,
                w: 40,
                h: 40
            }
        );
        l.push_clip(Rect::new(0.0, 0.0, 15.0, 15.0));
        assert_eq!(
            l.current_clip(),
            IRect {
                x: 20,
                y: 20,
                w: 10,
                h: 10
            },
            "nested clips intersect"
        );
        l.rect(Rect::new(12.0, 12.0, 2.0, 2.0), palette::TEXT); // px 24,24,4,4 - inside
        l.rect(Rect::new(70.0, 70.0, 5.0, 5.0), palette::TEXT); // outside - culled
        l.rect(Rect::new(2.0, 2.0, 4.0, 4.0), palette::TEXT); // px 4,4,8,8 - clipped away
        assert_eq!(l.quads().len(), 1);
        assert_eq!(l.quads()[0].rect, [24.0, 24.0, 4.0, 4.0]);
        l.pop_clip();
        assert_eq!(
            l.current_clip(),
            IRect {
                x: 20,
                y: 20,
                w: 40,
                h: 40
            }
        );
        l.pop_clip();
        assert_eq!(
            l.current_clip(),
            IRect {
                x: 0,
                y: 0,
                w: 100,
                h: 100
            }
        );
        // Consecutive clip changes with nothing drawn between collapse.
        l.push_clip(Rect::new(1.0, 1.0, 10.0, 10.0));
        l.push_clip(Rect::new(2.0, 2.0, 10.0, 10.0));
        assert_eq!(
            l.cmds().last(),
            Some(&DrawCmd::Clip(Some(IRect {
                x: 4,
                y: 4,
                w: 18,
                h: 18
            })))
        );
        l.pop_clip();
        l.pop_clip();
        assert_eq!(l.cmds().last(), Some(&DrawCmd::Clip(None)));
    }

    #[test]
    fn consecutive_quads_merge_into_one_batch() {
        let mut l = list();
        l.rect(Rect::new(0.0, 0.0, 5.0, 5.0), palette::TEXT);
        l.rect(Rect::new(0.0, 0.0, 0.0, 0.0), palette::TEXT); // skipped, no new batch
        l.rect(Rect::new(10.0, 10.0, 5.0, 5.0), palette::TEXT);
        assert_eq!(l.cmds(), &[DrawCmd::Quads { start: 0, end: 2 }]);
        l.push_clip(Rect::new(0.0, 0.0, 100.0, 100.0));
        l.rect(Rect::new(20.0, 20.0, 5.0, 5.0), palette::TEXT);
        assert_eq!(
            l.cmds(),
            &[
                DrawCmd::Quads { start: 0, end: 2 },
                DrawCmd::Clip(Some(IRect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100
                })),
                DrawCmd::Quads { start: 2, end: 3 },
            ]
        );
    }

    #[test]
    fn atlas_upload_records_bytes_and_offsets() {
        let mut l = list();
        l.upload_atlas_region(4, 5, 2, 1, &[1, 2]);
        l.upload_atlas_region(6, 5, 1, 1, &[3]);
        assert_eq!(
            l.uploads(),
            &[
                AtlasUpload {
                    x: 4,
                    y: 5,
                    w: 2,
                    h: 1,
                    offset: 0
                },
                AtlasUpload {
                    x: 6,
                    y: 5,
                    w: 1,
                    h: 1,
                    offset: 2
                },
            ]
        );
        assert_eq!(l.upload_pixels(), &[1, 2, 3]);
    }

    #[test]
    fn quads_are_pod() {
        fn assert_pod<T: bytemuck::Pod>(_: &[T]) {}
        let mut l = list();
        l.rect(Rect::new(0.0, 0.0, 5.0, 5.0), palette::TEXT);
        assert_pod(l.quads());
        let bytes = bytemuck::cast_slice::<Quad, u8>(l.quads());
        assert_eq!(bytes.len(), std::mem::size_of::<Quad>());
        assert_eq!(bytemuck::bytes_of(&l.quads()[0]), bytes);
    }

    #[test]
    fn shrink_transient_buffers_releases_excess_capacity() {
        let mut l = list();
        for i in 0..64 {
            l.push_clip(Rect::new(0.0, 0.0, 100.0, 100.0));
            l.rect(Rect::new(i as f32, 0.0, 4.0, 4.0), palette::TEXT);
            l.pop_clip();
        }
        let atlas_bytes = vec![255u8; 4096];
        l.upload_atlas_region(0, 0, 64, 64, &atlas_bytes);
        let tex_bytes = vec![128u8; 64 * 64 * 4];
        l.upload_texture(TextureId(1), 64, 64, &tex_bytes);

        // `begin` clears lengths while preserving allocated capacities.
        l.begin(100, 100, 1.0, None);
        assert!(l.upload_pixels.capacity() >= atlas_bytes.len());
        assert!(l.texture_pixels.capacity() >= tex_bytes.len());
        assert!(l.quads.capacity() >= 64);
        assert!(l.cmds.capacity() >= 64);

        l.shrink_transient_buffers();
        assert_eq!(l.upload_pixels.capacity(), 0);
        assert_eq!(l.texture_pixels.capacity(), 0);
        assert_eq!(l.quads.capacity(), 0);
        assert_eq!(l.cmds.capacity(), 0);
    }

    #[test]
    fn test_upload_yuv_i420_rejects_invalid_dims_or_lengths() {
        let mut l = list();
        // Zero width / zero height must be no-op without panic.
        l.upload_yuv_i420(TextureId(1), 0, 4, &[], &[], &[]);
        l.upload_yuv_i420(TextureId(1), 4, 0, &[], &[], &[]);
        // Short Y, U, or V planes must be no-op without panic.
        l.upload_yuv_i420(TextureId(1), 4, 4, &[0u8; 15], &[128u8; 4], &[128u8; 4]);
        l.upload_yuv_i420(TextureId(1), 4, 4, &[0u8; 16], &[128u8; 3], &[128u8; 4]);
        l.upload_yuv_i420(TextureId(1), 4, 4, &[0u8; 16], &[128u8; 4], &[128u8; 3]);
        // Odd dimensions 17x13 require Y=221, U=9*7=63, V=63; 62 must be rejected.
        l.upload_yuv_i420(
            TextureId(1),
            17,
            13,
            &[0u8; 221],
            &[128u8; 62],
            &[128u8; 63],
        );
        assert!(l.cmds().is_empty());
        assert!(l.texture_pixels().is_empty());

        // Valid odd dimensions succeed and pack Y, U, V consecutively.
        l.upload_yuv_i420(
            TextureId(2),
            17,
            13,
            &[16u8; 221],
            &[128u8; 63],
            &[200u8; 63],
        );
        assert_eq!(
            l.cmds(),
            &[DrawCmd::UploadYuvI420(YuvI420Upload {
                tex: TextureId(2),
                w: 17,
                h: 13,
                offset: 0,
            })]
        );
        assert_eq!(l.texture_pixels().len(), 221 + 63 + 63);

        // yuv_image and image_rotated populate angle_rad, radius, and color_space.
        l.yuv_image(
            Rect::new(4.0, 5.0, 20.0, 10.0),
            TextureId(2),
            YuvImageParams {
                uv: [0.0, 0.0, 1.0, 1.0],
                radius: 3.0,
                alpha: 0.75,
                color_space: YuvColorSpace::Bt709Limited,
                angle_rad: std::f32::consts::FRAC_PI_2,
            },
        );
        l.image_rotated(
            Rect::new(4.0, 5.0, 20.0, 10.0),
            TextureId(3),
            [0.0, 0.0, 1.0, 1.0],
            2.0,
            0.5,
            -std::f32::consts::FRAC_PI_2,
        );
        assert_eq!(l.quads().len(), 2);
        let q_yuv = l.quads()[0];
        assert_eq!(q_yuv.kind(), QuadKind::YuvI420);
        assert_eq!(q_yuv.tex, 2);
        assert_eq!(q_yuv.params[1], 3.0 * SCALE);
        assert_eq!(q_yuv.params[6], std::f32::consts::FRAC_PI_2);
        assert_eq!(q_yuv.params[7], YuvColorSpace::Bt709Limited as u32 as f32);
        assert!((q_yuv.color[3] - 0.75).abs() < 1e-6);

        let q_rot = l.quads()[1];
        assert_eq!(q_rot.kind(), QuadKind::Image);
        assert_eq!(q_rot.tex, 3);
        assert_eq!(q_rot.params[1], 2.0 * SCALE);
        assert_eq!(q_rot.params[6], -std::f32::consts::FRAC_PI_2);
        assert!((q_rot.color[3] - 0.5).abs() < 1e-6);
    }
}
