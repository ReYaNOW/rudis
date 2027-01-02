//! Bitmap emoji rasterizer backed by the vendored picker sprite sheet with
//! optional system color-emoji font fallback via `swash`.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::OnceLock;

use swash::FontRef;
use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::ShapeContext;

use super::emoji::{EmojiBitmap, EmojiRaster};

const ATLAS_PNG: &[u8] = include_bytes!("../../assets/emoji/atlas.png");
const MANIFEST_TXT: &str = include_str!("../../assets/emoji/manifest.txt");
const CELL_PX: u32 = 32;

struct BundledAtlas {
    width: u32,
    height: u32,
    /// Premultiplied RGBA bytes for the full atlas (`width * height * 4`).
    rgba_premul: Vec<u8>,
    /// Cluster string -> `(col, row)` cell coordinates in the sprite grid.
    cells: HashMap<String, (u32, u32)>,
}

static BUNDLED_ATLAS: OnceLock<Option<BundledAtlas>> = OnceLock::new();
static SYSTEM_EMOJI_FONT: OnceLock<Option<Vec<u8>>> = OnceLock::new();

/// [`EmojiRaster`] implementation using the vendored `assets/emoji/atlas.png`
/// sprite sheet for deterministic rendering across all platforms, falling back
/// to a system color emoji font through `swash` when available.
pub struct BitmapEmojiRaster {
    use_system_fallback: bool,
    shape_ctx: ShapeContext,
    scale_ctx: ScaleContext,
}

impl BitmapEmojiRaster {
    /// Creates a rasterizer that serves vendored sprites first and falls back
    /// to a system color emoji font via `swash` for other clusters.
    pub fn new() -> Self {
        Self {
            use_system_fallback: true,
            shape_ctx: ShapeContext::new(),
            scale_ctx: ScaleContext::new(),
        }
    }

    /// Creates a deterministic rasterizer for headless tests/snapshots that
    /// uses only the vendored sprite sheet and never queries host OS fonts.
    pub fn bundled_only() -> Self {
        Self {
            use_system_fallback: false,
            shape_ctx: ShapeContext::new(),
            scale_ctx: ScaleContext::new(),
        }
    }

    /// Returns `true` if `cluster` is present in the vendored sprite sheet.
    pub fn has_bundled(&self, cluster: &str) -> bool {
        bundled_atlas().is_some_and(|atlas| atlas.cells.contains_key(cluster))
    }

    fn raster_bundled(&self, cluster: &str, size_px: u32) -> Option<EmojiBitmap> {
        let atlas = bundled_atlas()?;
        let &(col, row) = atlas.cells.get(cluster)?;
        let x0 = col.checked_mul(CELL_PX)?;
        let y0 = row.checked_mul(CELL_PX)?;
        if x0.checked_add(CELL_PX)? > atlas.width || y0.checked_add(CELL_PX)? > atlas.height {
            return None;
        }

        let mut cell = vec![0u8; (CELL_PX as usize) * (CELL_PX as usize) * 4];
        let src_stride = (atlas.width as usize) * 4;
        let dst_stride = (CELL_PX as usize) * 4;
        for row_idx in 0..(CELL_PX as usize) {
            let src_start = ((y0 as usize) + row_idx) * src_stride + (x0 as usize) * 4;
            let dst_start = row_idx * dst_stride;
            let src_row = atlas.rgba_premul.get(src_start..src_start + dst_stride)?;
            cell[dst_start..dst_start + dst_stride].copy_from_slice(src_row);
        }

        if size_px == CELL_PX {
            return Some(EmojiBitmap {
                w: CELL_PX,
                h: CELL_PX,
                rgba_premul: cell,
            });
        }

        let resized = resize_premul_bilinear(&cell, CELL_PX, CELL_PX, size_px, size_px);
        Some(EmojiBitmap {
            w: size_px,
            h: size_px,
            rgba_premul: resized,
        })
    }

    fn raster_system(&mut self, cluster: &str, size_px: u32) -> Option<EmojiBitmap> {
        let font_bytes = system_emoji_font()?;
        let font_ref = FontRef::from_index(font_bytes, 0)?;

        let mut shaper = self
            .shape_ctx
            .builder(font_ref)
            .size(size_px as f32)
            .build();
        shaper.add_str(cluster);
        let mut glyph_id: Option<u16> = None;
        shaper.shape_with(|gcluster| {
            if glyph_id.is_none() {
                for g in gcluster.glyphs {
                    if g.id != 0 {
                        glyph_id = Some(g.id);
                        break;
                    }
                }
            }
        });
        let gid = glyph_id.or_else(|| {
            let ch = cluster.chars().next()?;
            let mapped = font_ref.charmap().map(ch);
            (mapped != 0).then_some(mapped)
        })?;

        let mut scaler = self
            .scale_ctx
            .builder(font_ref)
            .size(size_px as f32)
            .build();
        let image = Render::new(&[
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::ColorOutline(0),
        ])
        .render(&mut scaler, gid)?;

        if image.content != Content::Color {
            return None;
        }
        let w = image.placement.width;
        let h = image.placement.height;
        let expected_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if w == 0 || h == 0 || image.data.len() != expected_len {
            return None;
        }

        let mut rgba_premul = image.data;
        premultiply_rgba_in_place(&mut rgba_premul);
        Some(EmojiBitmap { w, h, rgba_premul })
    }
}

impl Default for BitmapEmojiRaster {
    fn default() -> Self {
        Self::new()
    }
}

impl EmojiRaster for BitmapEmojiRaster {
    fn raster(&mut self, cluster: &str, size_px: u32) -> Option<EmojiBitmap> {
        if cluster.is_empty() || size_px == 0 {
            return None;
        }
        if let Some(bmp) = self.raster_bundled(cluster, size_px) {
            return Some(bmp);
        }
        if self.use_system_fallback {
            return self.raster_system(cluster, size_px);
        }
        None
    }
}

fn bundled_atlas() -> Option<&'static BundledAtlas> {
    BUNDLED_ATLAS.get_or_init(decode_bundled_atlas).as_ref()
}

fn decode_bundled_atlas() -> Option<BundledAtlas> {
    let mut decoder = png::Decoder::new(Cursor::new(ATLAS_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    let mut rgba = vec![0u8; buf_size];
    let info = reader.next_frame(&mut rgba).ok()?;
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    let expected = (info.width as usize)
        .checked_mul(info.height as usize)?
        .checked_mul(4)?;
    rgba.truncate(expected);
    if rgba.len() != expected {
        return None;
    }
    premultiply_rgba_in_place(&mut rgba);

    let mut cells = HashMap::new();
    for raw_line in MANIFEST_TXT.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(cluster) = parts.next() else {
            continue;
        };
        let (Some(col_s), Some(row_s)) = (parts.next(), parts.next()) else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        let (Ok(col), Ok(row)) = (col_s.parse::<u32>(), row_s.parse::<u32>()) else {
            continue;
        };
        cells.insert(cluster.to_string(), (col, row));
    }

    Some(BundledAtlas {
        width: info.width,
        height: info.height,
        rgba_premul: rgba,
        cells,
    })
}

fn premultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = u16::from(px[3]);
        if a == 255 {
            continue;
        }
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            continue;
        }
        px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
        px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
        px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
    }
}

fn resize_premul_bilinear(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let sw = src_w as f32;
    let sh = src_h as f32;
    let dw = dst_w as f32;
    let dh = dst_h as f32;

    for dy in 0..dst_h {
        let sy = (((dy as f32) + 0.5) * sh / dh - 0.5).clamp(0.0, (src_h - 1) as f32);
        let y0 = sy.floor() as u32;
        let y1 = (y0 + 1).min(src_h - 1);
        let fy = sy - y0 as f32;

        for dx in 0..dst_w {
            let sx = (((dx as f32) + 0.5) * sw / dw - 0.5).clamp(0.0, (src_w - 1) as f32);
            let x0 = sx.floor() as u32;
            let x1 = (x0 + 1).min(src_w - 1);
            let fx = sx - x0 as f32;

            let i00 = ((y0 * src_w + x0) as usize) * 4;
            let i10 = ((y0 * src_w + x1) as usize) * 4;
            let i01 = ((y1 * src_w + x0) as usize) * 4;
            let i11 = ((y1 * src_w + x1) as usize) * 4;
            let out = ((dy * dst_w + dx) as usize) * 4;

            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;

            for c in 0..4 {
                let v = f32::from(src[i00 + c]) * w00
                    + f32::from(src[i10 + c]) * w10
                    + f32::from(src[i01 + c]) * w01
                    + f32::from(src[i11 + c]) * w11;
                dst[out + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}

fn system_emoji_font() -> Option<&'static [u8]> {
    SYSTEM_EMOJI_FONT
        .get_or_init(load_system_emoji_font)
        .as_deref()
}

fn load_system_emoji_font() -> Option<Vec<u8>> {
    for path in system_emoji_candidates() {
        if !path.is_file() {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path)
            && FontRef::from_index(&bytes, 0).is_some()
        {
            return Some(bytes);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn system_emoji_candidates() -> Vec<PathBuf> {
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
        "/usr/share/fonts/noto/NotoColorEmoji.ttf",
        "/usr/share/fonts/google-noto-emoji/NotoColorEmoji.ttf",
        "/usr/share/fonts/truetype/twitter-color-emoji/TwitterColorEmoji-SVGinOT.ttf",
    ];
    CANDIDATES.iter().map(PathBuf::from).collect()
}

#[cfg(target_os = "macos")]
fn system_emoji_candidates() -> Vec<PathBuf> {
    vec![PathBuf::from("/System/Library/Fonts/Apple Color Emoji.ttc")]
}

#[cfg(target_os = "windows")]
fn system_emoji_candidates() -> Vec<PathBuf> {
    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    vec![windir.join("Fonts").join("seguiemj.ttf")]
}

/// Android and other non-desktop targets use the bundled sprite atlas only and
/// intentionally return no system font candidates (never reading
/// `/system/fonts/NotoColorEmoji.ttf`).
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn system_emoji_candidates() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bundled_only_emoji_raster_skips_system_candidates() {
        let mut raster = BitmapEmojiRaster::bundled_only();
        assert!(!raster.use_system_fallback);

        // Non-bundled cluster must return None without querying OS emoji fonts
        // (including `/system/fonts/NotoColorEmoji.ttf` on Android).
        assert!(!raster.has_bundled("🦄"));
        assert!(raster.raster("🦄", 32).is_none());

        // Bundled clusters still rasterize from the vendored sprite atlas.
        let bundled_cluster = bundled_atlas()
            .and_then(|atlas| atlas.cells.keys().next().cloned())
            .expect("bundled emoji atlas must contain at least one cluster");
        let bmp = raster
            .raster(&bundled_cluster, 32)
            .expect("bundled cluster must rasterize in bundled_only mode");
        assert_eq!(bmp.w, 32);
        assert_eq!(bmp.h, 32);

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        assert!(system_emoji_candidates().is_empty());
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn assert_system_emoji_renders(raster: &mut BitmapEmojiRaster, cluster: &str) {
        assert!(
            !raster.has_bundled(cluster),
            "{cluster:?} should exercise system emoji fallback"
        );
        let bmp = raster
            .raster(cluster, 32)
            .unwrap_or_else(|| panic!("system emoji font must rasterize {cluster:?}"));
        assert!(bmp.w > 0 && bmp.h > 0, "empty bitmap dims for {cluster:?}");
        assert_eq!(
            bmp.rgba_premul.len(),
            (bmp.w as usize) * (bmp.h as usize) * 4
        );
        assert!(
            bmp.rgba_premul
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "transparent system emoji bitmap for {cluster:?}"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_system_emoji_font_present_and_renders_non_bundled_and_zwj() {
        let font = system_emoji_font().expect("Windows seguiemj.ttf must be loaded");
        assert!(!font.is_empty());
        assert!(FontRef::from_index(font, 0).is_some());

        let mut raster = BitmapEmojiRaster::new();
        assert_system_emoji_renders(&mut raster, "🦄");
        assert_system_emoji_renders(&mut raster, "👩\u{200D}💻");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_emoji_font_present_and_renders_non_bundled_and_zwj() {
        let font = system_emoji_font().expect("macOS Apple Color Emoji.ttc must be loaded");
        assert!(!font.is_empty());
        assert!(FontRef::from_index(font, 0).is_some());

        let mut raster = BitmapEmojiRaster::new();
        assert_system_emoji_renders(&mut raster, "🦄");
        assert_system_emoji_renders(&mut raster, "👩\u{200D}💻");
    }
}
