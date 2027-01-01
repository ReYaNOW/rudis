//! GLSL ES 3.00 and Desktop GLSL 330 Core sources of the single drawing
//! program and its linking helper.
//!
//! One instance per quad. The vertex stage expands a triangle strip from
//! `gl_VertexID` and rotates it around the quad centre; the fragment stage
//! computes coverage (rounded box SDF, glyph mask, texel alpha) and writes
//! premultiplied colour, so the executor blends every quad with
//! `ONE, ONE_MINUS_SRC_ALPHA`.
//!
//! Instance layout (`rudis_draw::Quad`, 100 bytes): `a_rect` (x, y, w, h px),
//! `a_uv` (u0, v0, u1, v1), `a_color`, `a_color2`, `a_params` (kind, radius
//! top-left, top-right, bottom-right) and `a_params2` (radius bottom-left,
//! border width px, rotation angle rad, gradient direction). The trailing
//! `Quad::tex` field is not an attribute: the executor groups image quads by
//! texture itself, since GLES 3.0 does not allow dynamic sampler indexing.

use glow::HasContext;

/// GLSL ES 3.00 preamble (Android, Mesa GLES, WebGL 2).
pub(crate) const GLES_PREAMBLE: &str = "#version 300 es\nprecision highp float;\n";
/// Desktop OpenGL 3.30 Core preamble (macOS 4.1 Core, Windows 3.3/4.1 Core, Linux desktop GL).
pub(crate) const DESKTOP_PREAMBLE: &str = "#version 330 core\n";

pub(crate) const VERTEX_BODY: &str = r#"in vec4 a_rect;
in vec4 a_uv;
in vec4 a_color;
in vec4 a_color2;
in vec4 a_params;
in vec4 a_params2;

uniform vec2 u_viewport;

out vec2 v_uv;
out vec4 v_color;
out vec4 v_color2;
out vec2 v_local;
out vec2 v_half;
flat out vec4 v_radii;
flat out float v_border;
flat out vec2 v_kind_dir;

void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    vec2 local = (corner - 0.5) * a_rect.zw;
    float angle = a_params2.z;
    float c = cos(angle);
    float s = sin(angle);
    vec2 rotated = vec2(local.x * c - local.y * s, local.x * s + local.y * c);
    vec2 p = a_rect.xy + a_rect.zw * 0.5 + rotated;
    v_uv = mix(a_uv.xy, a_uv.zw, corner);
    v_color = a_color;
    v_color2 = a_color2;
    v_local = local;
    v_half = a_rect.zw * 0.5;
    v_radii = vec4(a_params.y, a_params.z, a_params.w, a_params2.x);
    v_border = a_params2.y;
    v_kind_dir = vec2(a_params.x, a_params2.w);
    gl_Position = vec4(p.x / u_viewport.x * 2.0 - 1.0, 1.0 - p.y / u_viewport.y * 2.0, 0.0, 1.0);
}
"#;

pub(crate) const FRAGMENT_BODY: &str = r#"in vec2 v_uv;
in vec4 v_color;
in vec4 v_color2;
in vec2 v_local;
in vec2 v_half;
flat in vec4 v_radii;
flat in float v_border;
flat in vec2 v_kind_dir;

uniform sampler2D u_atlas;
uniform sampler2D u_image;
uniform sampler2D u_yuv_u;
uniform sampler2D u_yuv_v;

out vec4 out_color;

float rounded_box(vec2 p, vec2 half_size, vec4 radii) {
    vec2 q = abs(p) - half_size;
    float r = p.x < 0.0
        ? (p.y < 0.0 ? radii.x : radii.w)
        : (p.y < 0.0 ? radii.y : radii.z);
    vec2 qr = q + r;
    return length(max(qr, 0.0)) + min(max(qr.x, qr.y), 0.0) - r;
}

float coverage(float d) {
    return clamp(0.5 - d, 0.0, 1.0);
}

void main() {
    float kind = v_kind_dir.x;
    float a;
    vec3 rgb;
    if (kind == 2.0) {
        rgb = v_color.rgb;
        a = v_color.a * texture(u_atlas, v_uv).r;
    } else if (kind == 4.0) {
        float cover = 1.0;
        if (v_radii.x > 0.0) {
            cover = coverage(rounded_box(v_local, v_half, vec4(v_radii.x)));
        }
        vec4 c = texture(u_image, v_uv) * v_color.a * cover;
        if (c.a <= 0.0) discard;
        out_color = c;
        return;
    } else if (kind == 5.0) {
        float cover = 1.0;
        if (v_radii.x > 0.0) {
            cover = coverage(rounded_box(v_local, v_half, vec4(v_radii.x)));
        }
        float y = texture(u_image, v_uv).r;
        float u = texture(u_yuv_u, v_uv).r;
        float v = texture(u_yuv_v, v_uv).r;
        float cs = v_kind_dir.y;
        float yn;
        float un;
        float vn;
        vec3 yuv_rgb;
        if (cs < 0.5) {
            yn = (y - 16.0 / 255.0) * (255.0 / 219.0);
            un = (u - 128.0 / 255.0) * (255.0 / 224.0);
            vn = (v - 128.0 / 255.0) * (255.0 / 224.0);
            yuv_rgb = vec3(
                yn + 1.402 * vn,
                yn - 0.344136 * un - 0.714136 * vn,
                yn + 1.772 * un
            );
        } else if (cs < 1.5) {
            yn = (y - 16.0 / 255.0) * (255.0 / 219.0);
            un = (u - 128.0 / 255.0) * (255.0 / 224.0);
            vn = (v - 128.0 / 255.0) * (255.0 / 224.0);
            yuv_rgb = vec3(
                yn + 1.5748 * vn,
                yn - 0.187324 * un - 0.468124 * vn,
                yn + 1.8556 * un
            );
        } else if (cs < 2.5) {
            yn = y;
            un = u - 128.0 / 255.0;
            vn = v - 128.0 / 255.0;
            yuv_rgb = vec3(
                yn + 1.402 * vn,
                yn - 0.344136 * un - 0.714136 * vn,
                yn + 1.772 * un
            );
        } else {
            yn = y;
            un = u - 128.0 / 255.0;
            vn = v - 128.0 / 255.0;
            yuv_rgb = vec3(
                yn + 1.5748 * vn,
                yn - 0.187324 * un - 0.468124 * vn,
                yn + 1.8556 * un
            );
        }
        rgb = clamp(yuv_rgb, 0.0, 1.0);
        a = v_color.a * cover;
    } else {
        float cover = 1.0;
        if (kind != 0.0) {
            float d = rounded_box(v_local, v_half, v_radii);
            cover = coverage(d);
            if (v_border > 0.0) {
                cover *= clamp(d + v_border + 0.5, 0.0, 1.0);
            }
        }
        if (kind == 3.0) {
            float t = v_kind_dir.y == 0.0
                ? v_local.y / v_half.y * 0.5 + 0.5
                : v_local.x / v_half.x * 0.5 + 0.5;
            vec4 c = mix(v_color, v_color2, clamp(t, 0.0, 1.0));
            rgb = c.rgb;
            a = c.a * cover;
        } else {
            rgb = v_color.rgb;
            a = v_color.a * cover;
        }
    }
    if (a <= 0.0) discard;
    out_color = vec4(rgb * a, a);
}
"#;

/// Returns the GLSL version/precision preamble for the active GL profile.
pub fn shader_preamble(is_embedded: bool) -> &'static str {
    if is_embedded {
        GLES_PREAMBLE
    } else {
        DESKTOP_PREAMBLE
    }
}

/// Builds the full `(vertex, fragment)` GLSL sources for the active GL profile.
///
/// Embedded contexts (Android / Mesa GLES) get `#version 300 es` with
/// `precision highp float;`; desktop OpenGL contexts (macOS 4.1 Core,
/// Windows 3.3/4.1 Core, Linux desktop GL) get `#version 330 core` with no
/// precision qualifiers.
pub fn shader_sources(is_embedded: bool) -> (String, String) {
    let preamble = shader_preamble(is_embedded);
    (
        format!("{preamble}\n{VERTEX_BODY}"),
        format!("{preamble}\n{FRAGMENT_BODY}"),
    )
}

/// Compiles and links the drawing program; shaders are detached and deleted
/// after linking.
pub(crate) unsafe fn link_program(gl: &glow::Context) -> Result<glow::Program, String> {
    let is_embedded = gl.version().is_embedded;
    let (vertex_src, fragment_src) = shader_sources(is_embedded);
    unsafe {
        let program = gl.create_program()?;
        let mut shaders = Vec::with_capacity(2);
        for (kind, src) in [
            (glow::VERTEX_SHADER, vertex_src.as_str()),
            (glow::FRAGMENT_SHADER, fragment_src.as_str()),
        ] {
            let shader = match gl.create_shader(kind) {
                Ok(s) => s,
                Err(err) => {
                    for s in shaders {
                        gl.detach_shader(program, s);
                        gl.delete_shader(s);
                    }
                    gl.delete_program(program);
                    return Err(err);
                }
            };
            gl.shader_source(shader, src);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let log = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                for s in shaders {
                    gl.detach_shader(program, s);
                    gl.delete_shader(s);
                }
                gl.delete_program(program);
                return Err(format!("shader compile failed: {log}"));
            }
            gl.attach_shader(program, shader);
            shaders.push(shader);
        }
        gl.link_program(program);
        for s in shaders {
            gl.detach_shader(program, s);
            gl.delete_shader(s);
        }
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("program link failed: {log}"));
        }
        Ok(program)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gles_shader_preamble_uses_300_es_and_highp_precision() {
        assert_eq!(
            shader_preamble(true),
            "#version 300 es\nprecision highp float;\n"
        );
        let (vert, frag) = shader_sources(true);
        assert!(vert.starts_with("#version 300 es\nprecision highp float;\n"));
        assert!(frag.starts_with("#version 300 es\nprecision highp float;\n"));
        assert!(!vert.contains("#version 330"));
        assert!(!frag.contains("#version 330"));
        assert!(vert.contains("in vec4 a_rect;"));
        assert!(frag.contains("out vec4 out_color;"));
    }

    #[test]
    fn desktop_shader_preamble_uses_330_core_without_precision() {
        assert_eq!(shader_preamble(false), "#version 330 core\n");
        let (vert, frag) = shader_sources(false);
        assert!(vert.starts_with("#version 330 core\n"));
        assert!(frag.starts_with("#version 330 core\n"));
        assert!(!vert.contains("#version 300 es"));
        assert!(!frag.contains("#version 300 es"));
        assert!(!vert.contains("precision "));
        assert!(!frag.contains("precision "));
        assert!(vert.contains("in vec4 a_rect;"));
        assert!(frag.contains("out vec4 out_color;"));
    }

    #[test]
    fn shader_bodies_are_shared_between_gles_and_desktop() {
        let (gv, gf) = shader_sources(true);
        let (dv, df) = shader_sources(false);
        assert_eq!(
            gv.strip_prefix(GLES_PREAMBLE),
            dv.strip_prefix(DESKTOP_PREAMBLE)
        );
        assert_eq!(
            gf.strip_prefix(GLES_PREAMBLE),
            df.strip_prefix(DESKTOP_PREAMBLE)
        );
    }

    #[test]
    fn test_shader_sources_include_yuv_samplers_both_profiles() {
        let (_gv, gf) = shader_sources(true);
        let (_dv, df) = shader_sources(false);
        for frag in [&gf, &df] {
            assert!(frag.contains("uniform sampler2D u_yuv_u;"));
            assert!(frag.contains("uniform sampler2D u_yuv_v;"));
        }
    }
}
