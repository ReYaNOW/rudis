//! `DrawList` executor on `glow`, supporting OpenGL 3.3+ Core (desktop) and
//! OpenGL ES 3.0+ (mobile / Mesa GLES).
//!
//! One program, one VAO, one instance buffer, one R8 glyph atlas plus a map of
//! RGBA textures. Each quad is one instance (a triangle strip expanded from
//! `gl_VertexID`), so a frame costs one buffer upload plus one draw call per
//! `DrawCmd::Quads` batch and per image texture inside a batch. The shader
//! premultiplies straight colours and the executor blends every quad with
//! `ONE, ONE_MINUS_SRC_ALPHA`; RGBA textures hold premultiplied alpha and are
//! sampled with a linear filter.
//!
//! `GlExecutor` has no `Drop` impl on purpose: after a lost context the shell
//! drops the old executor without any GL calls and builds a new one from a
//! fresh loader on the new context.

pub mod shaders;

use glow::HasContext;
use rudis_draw::{
    DrawCmd, DrawList, Executor, Quad, QuadKind, TextureId, TextureUpload, YuvI420Upload,
};
use std::collections::HashMap;
use std::ffi::c_void;

/// Texture unit of the R8 glyph atlas.
const ATLAS_UNIT: i32 = 0;
/// Texture unit of the RGBA texture (or Y plane for `QuadKind::YuvI420`).
const IMAGE_UNIT: i32 = 1;
/// Texture unit of the U plane for `QuadKind::YuvI420`.
const YUV_U_UNIT: i32 = 2;
/// Texture unit of the V plane for `QuadKind::YuvI420`.
const YUV_V_UNIT: i32 = 3;

/// Vertex attributes, in instance layout order; each is a `vec4`.
const ATTRIB_NAMES: [&str; 6] = [
    "a_rect",
    "a_uv",
    "a_color",
    "a_color2",
    "a_params",
    "a_params2",
];

/// Construction phases of [`GlExecutor::from_loader`], in order.
const INIT_PHASE_NAMES: [&str; 4] = ["fns", "program", "vao", "atlas"];

/// GPU-side state of the renderer. Create once per GL context.
pub struct GlExecutor {
    gl: glow::Context,
    program: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    vbo_capacity: usize,
    attribs: [u32; ATTRIB_NAMES.len()],
    atlas: glow::Texture,
    /// 1x1 transparent RGBA texture bound for image quads whose `TextureId` is
    /// unknown (or whose upload failed), so such quads draw nothing and raise
    /// no GL error.
    fallback: glow::Texture,
    /// 1x1 neutral R8 fallback textures bound to `TEXTURE2`/`TEXTURE3` so YUV
    /// samplers are always complete even before any YUV frame is uploaded.
    fallback_yuv_u: glow::Texture,
    fallback_yuv_v: glow::Texture,
    textures: HashMap<u32, (glow::Texture, u32, u32)>,
    yuv_textures: HashMap<TextureId, (glow::Texture, glow::Texture, glow::Texture, u32, u32)>,
    /// `GL_MAX_TEXTURE_SIZE` of the context; larger uploads are dropped.
    max_texture_size: i32,
    u_viewport: Option<glow::UniformLocation>,
    gl_version: String,
    is_embedded: bool,
    phases: [(&'static str, u64); INIT_PHASE_NAMES.len()],
}

impl GlExecutor {
    /// Builds the executor from a GL symbol loader (`eglGetProcAddress`,
    /// `glutin::display::GlDisplay::get_proc_address`, etc.).
    /// The OpenGL 3.3+ Core or GLES 3.0+ context must be current on this thread.
    pub fn from_loader(mut loader: impl FnMut(&str) -> *const c_void) -> Result<Self, String> {
        let t0 = std::time::Instant::now();
        let gl = unsafe { glow::Context::from_loader_function(&mut loader) };
        let fns_ns = t0.elapsed().as_nanos() as u64;
        let mut executor = Self::new(gl)?;
        executor.phases[0].1 = fns_ns;
        Ok(executor)
    }

    /// Startup diagnostics: (phase, duration ns) of the construction, in
    /// order: GL function table, shader program, vertex state, atlas texture.
    pub fn init_phases(&self) -> &[(&'static str, u64)] {
        &self.phases
    }

    /// `GL_VERSION` string of the context.
    pub fn gl_version(&self) -> &str {
        &self.gl_version
    }

    /// Whether the active GL context is OpenGL ES (`true`) or Desktop OpenGL (`false`).
    pub fn is_embedded(&self) -> bool {
        self.is_embedded
    }

    fn new(gl: glow::Context) -> Result<Self, String> {
        let mut phases = [("", 0u64); INIT_PHASE_NAMES.len()];
        for (slot, name) in phases.iter_mut().zip(INIT_PHASE_NAMES) {
            *slot = (name, 0);
        }
        let mut t = std::time::Instant::now();
        unsafe {
            let is_embedded = gl.version().is_embedded;
            let gl_version = gl.get_parameter_string(glow::VERSION);
            let max_texture_size = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE);
            let program = shaders::link_program(&gl)?;
            phases[1].1 = t.elapsed().as_nanos() as u64;
            t = std::time::Instant::now();
            let u_viewport = gl.get_uniform_location(program, "u_viewport");
            let u_atlas = gl.get_uniform_location(program, "u_atlas");
            let u_image = gl.get_uniform_location(program, "u_image");
            let u_yuv_u = gl.get_uniform_location(program, "u_yuv_u");
            let u_yuv_v = gl.get_uniform_location(program, "u_yuv_v");
            if u_viewport.is_none()
                || u_atlas.is_none()
                || u_image.is_none()
                || u_yuv_u.is_none()
                || u_yuv_v.is_none()
            {
                gl.delete_program(program);
                return Err("missing uniform in the drawing program".into());
            }
            gl.use_program(Some(program));
            gl.uniform_1_i32(u_atlas.as_ref(), ATLAS_UNIT);
            gl.uniform_1_i32(u_image.as_ref(), IMAGE_UNIT);
            gl.uniform_1_i32(u_yuv_u.as_ref(), YUV_U_UNIT);
            gl.uniform_1_i32(u_yuv_v.as_ref(), YUV_V_UNIT);

            let vao = gl.create_vertex_array()?;
            let vbo = gl.create_buffer()?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            let mut attribs = [0u32; ATTRIB_NAMES.len()];
            for (slot, name) in ATTRIB_NAMES.iter().enumerate() {
                let loc = gl
                    .get_attrib_location(program, name)
                    .ok_or_else(|| format!("missing vertex attribute {name}"))?;
                gl.enable_vertex_attrib_array(loc);
                gl.vertex_attrib_divisor(loc, 1);
                attribs[slot] = loc;
            }
            phases[2].1 = t.elapsed().as_nanos() as u64;
            t = std::time::Instant::now();

            let atlas = gl.create_texture()?;
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(atlas));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::R8 as i32,
                rudis_draw::ATLAS_SIZE as i32,
                rudis_draw::ATLAS_SIZE as i32,
                0,
                glow::RED,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );

            let fallback = gl.create_texture()?;
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(fallback));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                1,
                1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&[0, 0, 0, 0])),
            );
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            let fallback_yuv_u = create_r8_fallback(&gl, glow::TEXTURE2)?;
            let fallback_yuv_v = create_r8_fallback(&gl, glow::TEXTURE3)?;
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            gl.active_texture(glow::TEXTURE0);
            let err = gl.get_error();
            if err != glow::NO_ERROR {
                return Err(format!("GL init error 0x{err:04X}"));
            }
            phases[3].1 = t.elapsed().as_nanos() as u64;

            Ok(Self {
                gl,
                program,
                vao,
                vbo,
                vbo_capacity: 0,
                attribs,
                atlas,
                fallback,
                fallback_yuv_u,
                fallback_yuv_v,
                textures: HashMap::new(),
                yuv_textures: HashMap::new(),
                max_texture_size,
                u_viewport,
                gl_version,
                is_embedded,
                phases,
            })
        }
    }

    /// Uploads or frees RGBA and planar YUV/I420 textures queued by the list,
    /// in call order. Texture work happens on `TEXTURE1`, so a new texture
    /// never takes the unit of the glyph atlas; the atlas and fallback YUV
    /// units are restored on return.
    unsafe fn apply_textures(&mut self, list: &DrawList) {
        let gl = &self.gl;
        let max_texture_size = self.max_texture_size;
        unsafe {
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.active_texture(glow::TEXTURE1);
            for cmd in list.cmds() {
                match *cmd {
                    DrawCmd::UploadTexture(u) => {
                        if let Some((ty, tu, tv, _, _)) = self.yuv_textures.remove(&u.tex) {
                            delete_yuv_planes(gl, ty, tu, tv);
                        }
                        upload_rgba_texture(gl, max_texture_size, &mut self.textures, list, u);
                    }
                    DrawCmd::UploadYuvI420(u) => {
                        if let Some((tex, _, _)) = self.textures.remove(&u.tex.0) {
                            gl.delete_texture(tex);
                        }
                        upload_yuv_texture(gl, max_texture_size, &mut self.yuv_textures, list, u);
                    }
                    DrawCmd::FreeTexture(id) => {
                        if let Some((tex, _, _)) = self.textures.remove(&id.0) {
                            gl.delete_texture(tex);
                        }
                        if let Some((ty, tu, tv, _, _)) = self.yuv_textures.remove(&id) {
                            delete_yuv_planes(gl, ty, tu, tv);
                        }
                    }
                    DrawCmd::Quads { .. } | DrawCmd::Clip(_) => {}
                }
            }
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            gl.active_texture(glow::TEXTURE2);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.fallback_yuv_u));
            gl.active_texture(glow::TEXTURE3);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.fallback_yuv_v));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
        }
    }
}

unsafe fn create_r8_fallback(gl: &glow::Context, unit: u32) -> Result<glow::Texture, String> {
    unsafe {
        let tex = gl.create_texture()?;
        gl.active_texture(unit);
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        configure_linear_clamp(gl);
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::R8 as i32,
            1,
            1,
            0,
            glow::RED,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&[128u8])),
        );
        Ok(tex)
    }
}

unsafe fn configure_linear_clamp(gl: &glow::Context) {
    unsafe {
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
    }
}

unsafe fn delete_yuv_planes(
    gl: &glow::Context,
    ty: glow::Texture,
    tu: glow::Texture,
    tv: glow::Texture,
) {
    unsafe {
        gl.delete_texture(ty);
        gl.delete_texture(tu);
        gl.delete_texture(tv);
    }
}

unsafe fn upload_rgba_texture(
    gl: &glow::Context,
    max_texture_size: i32,
    textures: &mut HashMap<u32, (glow::Texture, u32, u32)>,
    list: &DrawList,
    u: TextureUpload,
) {
    if u.w == 0 || u.h == 0 || u.w > max_texture_size as u32 || u.h > max_texture_size as u32 {
        return;
    }
    let Some(end) = (u.w as usize)
        .checked_mul(u.h as usize)
        .and_then(|n| n.checked_mul(4))
        .and_then(|len| u.offset.checked_add(len))
    else {
        return;
    };
    let pixels = list.texture_pixels();
    if end > pixels.len() {
        return;
    }
    unsafe {
        match textures.get(&u.tex.0).copied() {
            Some((tex, prev_w, prev_h)) if prev_w == u.w && prev_h == u.h => {
                // Hot path: same dimensions — update in place without
                // reallocating storage or stalling on glGetError().
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    u.w as i32,
                    u.h as i32,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&pixels[u.offset..end])),
                );
            }
            existing => {
                let tex = match existing {
                    Some((tex, _, _)) => tex,
                    None => match gl.create_texture() {
                        Ok(tex) => {
                            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                            configure_linear_clamp(gl);
                            tex
                        }
                        Err(_) => return,
                    },
                };
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    u.w as i32,
                    u.h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&pixels[u.offset..end])),
                );
                // A texture whose upload failed is incomplete and would
                // sample as opaque black; drop it so image quads fall
                // back to the transparent 1x1 texture.
                let err = gl.get_error();
                if err != glow::NO_ERROR {
                    gl.delete_texture(tex);
                    textures.remove(&u.tex.0);
                } else {
                    textures.insert(u.tex.0, (tex, u.w, u.h));
                }
            }
        }
    }
}

unsafe fn upload_yuv_texture(
    gl: &glow::Context,
    max_texture_size: i32,
    yuv_textures: &mut HashMap<TextureId, (glow::Texture, glow::Texture, glow::Texture, u32, u32)>,
    list: &DrawList,
    u: YuvI420Upload,
) {
    if u.w == 0 || u.h == 0 || u.w > max_texture_size as u32 || u.h > max_texture_size as u32 {
        return;
    }
    let cw = u.w.div_ceil(2);
    let ch = u.h.div_ceil(2);
    let Some(y_len) = (u.w as usize).checked_mul(u.h as usize) else {
        return;
    };
    let Some(c_len) = (cw as usize).checked_mul(ch as usize) else {
        return;
    };
    let Some(u_off) = u.offset.checked_add(y_len) else {
        return;
    };
    let Some(v_off) = u_off.checked_add(c_len) else {
        return;
    };
    let Some(end) = v_off.checked_add(c_len) else {
        return;
    };
    let pixels = list.texture_pixels();
    if end > pixels.len() {
        return;
    }
    let y_slice = &pixels[u.offset..u_off];
    let u_slice = &pixels[u_off..v_off];
    let v_slice = &pixels[v_off..end];

    unsafe {
        match yuv_textures.get(&u.tex).copied() {
            Some((ty, tu, tv, prev_w, prev_h)) if prev_w == u.w && prev_h == u.h => {
                for (tex, pw, ph, data) in [
                    (ty, u.w, u.h, y_slice),
                    (tu, cw, ch, u_slice),
                    (tv, cw, ch, v_slice),
                ] {
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        0,
                        0,
                        pw as i32,
                        ph as i32,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(data)),
                    );
                }
            }
            existing => {
                let (ty, tu, tv) = match existing {
                    Some((ty, tu, tv, _, _)) => (ty, tu, tv),
                    None => {
                        let Ok(ty) = gl.create_texture() else {
                            return;
                        };
                        let Ok(tu) = gl.create_texture() else {
                            gl.delete_texture(ty);
                            return;
                        };
                        let Ok(tv) = gl.create_texture() else {
                            gl.delete_texture(ty);
                            gl.delete_texture(tu);
                            return;
                        };
                        for tex in [ty, tu, tv] {
                            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                            configure_linear_clamp(gl);
                        }
                        (ty, tu, tv)
                    }
                };
                while gl.get_error() != glow::NO_ERROR {}
                for (tex, pw, ph, data) in [
                    (ty, u.w, u.h, y_slice),
                    (tu, cw, ch, u_slice),
                    (tv, cw, ch, v_slice),
                ] {
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::R8 as i32,
                        pw as i32,
                        ph as i32,
                        0,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(data)),
                    );
                }
                let mut err = glow::NO_ERROR;
                loop {
                    let e = gl.get_error();
                    if e == glow::NO_ERROR {
                        break;
                    }
                    if err == glow::NO_ERROR {
                        err = e;
                    }
                }
                if err != glow::NO_ERROR {
                    delete_yuv_planes(gl, ty, tu, tv);
                    yuv_textures.remove(&u.tex);
                } else {
                    yuv_textures.insert(u.tex, (ty, tu, tv, u.w, u.h));
                }
            }
        }
    }
}

/// Texture binding key of a quad inside a batch. Contiguous quads with the
/// same binding form one instanced draw call.
#[derive(Copy, Clone, PartialEq, Eq)]
enum BoundTex {
    None,
    Rgba(u32),
    Yuv(u32),
}

fn bound_tex(quad: &Quad) -> BoundTex {
    match quad.kind() {
        QuadKind::Image => BoundTex::Rgba(quad.tex),
        QuadKind::YuvI420 => BoundTex::Yuv(quad.tex),
        _ => BoundTex::None,
    }
}

impl Executor for GlExecutor {
    fn execute(&mut self, list: &DrawList) {
        let quad_size = std::mem::size_of::<Quad>();
        let (w, h) = list.viewport();
        unsafe {
            let gl = &self.gl;
            gl.viewport(0, 0, w as i32, h as i32);
            gl.disable(glow::SCISSOR_TEST);
            if let Some(c) = list.clear_color() {
                gl.clear_color(c.r, c.g, c.b, c.a);
                gl.clear(glow::COLOR_BUFFER_BIT);
            }
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));

            // Texture and atlas uploads/frees first: every quad of the list sees
            // the textures as of the end of the upload/free commands.
            if !list.uploads().is_empty() {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
                let bytes = list.upload_pixels();
                for u in list.uploads() {
                    let end = u.offset + (u.w * u.h) as usize;
                    if end > bytes.len() {
                        continue;
                    }
                    gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        u.x as i32,
                        u.y as i32,
                        u.w as i32,
                        u.h as i32,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&bytes[u.offset..end])),
                    );
                }
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            }
            self.apply_textures(list);
            let gl = &self.gl;

            if list.quads().is_empty() {
                return;
            }
            let quads = list.quads();
            let data = std::slice::from_raw_parts(
                quads.as_ptr().cast::<u8>(),
                std::mem::size_of_val(quads),
            );
            if data.is_empty() {
                return;
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            if data.len() > self.vbo_capacity {
                self.vbo_capacity = data.len().next_power_of_two();
            }
            // Orphan the previous VBO backing store before uploading so GLES 3.0
            // and desktop OpenGL drivers do not stall waiting for in-flight draws
            // from the previous frame to finish reading it.
            gl.buffer_data_size(
                glow::ARRAY_BUFFER,
                self.vbo_capacity as i32,
                glow::STREAM_DRAW,
            );
            gl.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, data);

            gl.uniform_2_f32(self.u_viewport.as_ref(), w as f32, h as f32);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);

            for cmd in list.cmds() {
                match *cmd {
                    DrawCmd::Clip(None) => gl.disable(glow::SCISSOR_TEST),
                    DrawCmd::Clip(Some(r)) => {
                        gl.enable(glow::SCISSOR_TEST);
                        // GL scissor origin is bottom-left.
                        gl.scissor(r.x, h as i32 - (r.y + r.h), r.w, r.h);
                    }
                    DrawCmd::Quads { start, end } => {
                        let (start, end) = (start as usize, end as usize);
                        let mut i = start;
                        while i < end {
                            let bound = bound_tex(&quads[i]);
                            let mut j = i + 1;
                            while j < end && bound_tex(&quads[j]) == bound {
                                j += 1;
                            }
                            match bound {
                                BoundTex::None => {}
                                BoundTex::Rgba(id) => {
                                    let tex = self
                                        .textures
                                        .get(&id)
                                        .map(|&(tex, _, _)| tex)
                                        .unwrap_or(self.fallback);
                                    gl.active_texture(glow::TEXTURE1);
                                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                                }
                                BoundTex::Yuv(id) => {
                                    let Some(&(ty, tu, tv, _, _)) =
                                        self.yuv_textures.get(&TextureId(id))
                                    else {
                                        i = j;
                                        continue;
                                    };
                                    gl.active_texture(glow::TEXTURE1);
                                    gl.bind_texture(glow::TEXTURE_2D, Some(ty));
                                    gl.active_texture(glow::TEXTURE2);
                                    gl.bind_texture(glow::TEXTURE_2D, Some(tu));
                                    gl.active_texture(glow::TEXTURE3);
                                    gl.bind_texture(glow::TEXTURE_2D, Some(tv));
                                }
                            }
                            let base = i * quad_size;
                            for (slot, loc) in self.attribs.iter().enumerate() {
                                gl.vertex_attrib_pointer_f32(
                                    *loc,
                                    4,
                                    glow::FLOAT,
                                    false,
                                    quad_size as i32,
                                    (base + slot * 16) as i32,
                                );
                            }
                            gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, (j - i) as i32);
                            i = j;
                        }
                    }
                    DrawCmd::UploadTexture(_)
                    | DrawCmd::UploadYuvI420(_)
                    | DrawCmd::FreeTexture(_) => {}
                }
            }
            gl.disable(glow::SCISSOR_TEST);
        }
    }

    fn read_rgba(&mut self, width: u32, height: u32) -> Vec<u8> {
        let row = width as usize * 4;
        let mut raw = vec![0u8; row * height as usize];
        unsafe {
            self.gl.finish();
            self.gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            self.gl.read_pixels(
                0,
                0,
                width as i32,
                height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut raw)),
            );
        }
        // GL rows are bottom-up.
        let mut out = vec![0u8; raw.len()];
        for y in 0..height as usize {
            let src = (height as usize - 1 - y) * row;
            out[y * row..(y + 1) * row].copy_from_slice(&raw[src..src + row]);
        }
        out
    }
}
