//! Fonts, shaping, glyph atlas, fallback chain and emoji.
//!
//! `TextSystem` owns the bundled fonts ([`Face`]), the swash shaping and
//! scaling contexts, the loaded fallback chain and the emoji raster cache.
//! Rasterization happens on the CPU; new glyph bitmaps reach the GPU only as
//! `DrawList::upload_atlas_region` data and emoji images as RGBA textures
//! (`upload_texture` / `image`), so no graphics crate is involved.
//!
//! Atlas: one 2048x2048 R8 texture, shelf packing with 1 px gaps. A glyph is
//! keyed by (font, glyph id, pixel size in 1/64 px, horizontal subpixel bin of
//! 1/4 px); an icon mask ([`TextSystem::draw_mask`]) by its id and pixel size,
//! so text and icons share the one atlas. When it fills up, entries that do
//! not fit are skipped for the frame, `atlas_overflowed()` turns true, and the
//! next `begin_frame` drops every entry and starts packing from scratch (the
//! caller redraws that frame).

use rudis_draw::{ATLAS_SIZE, Color, DrawList, Rect, TextureId, TextureIds};
use std::collections::HashMap;
use swash::scale::image::Image;
use swash::scale::{Render, ScaleContext, Source};
use swash::shape::ShapeContext;
use swash::zeno::{Angle, Format, Transform, Vector};
use swash::{Charmap, FontRef};

pub mod emoji;
pub mod emoji_raster;
pub mod fallback;
pub mod fallback_sys;
pub mod hit_test;
pub mod layout;

pub use emoji::{EmojiBitmap, EmojiRaster, NoEmoji};
pub use emoji_raster::BitmapEmojiRaster;
pub use fallback::{EmptyFallback, FallbackFonts, FontData};
pub use fallback_sys::SystemFallbackFonts;
pub use layout::{
    Cluster, Inline, InlinePlace, InlineSegment, Line, LineFrame, Paragraph, ShapedGlyph, Wrap,
};

use emoji::cluster_len;

static INTER_REGULAR: &[u8] = include_bytes!("../../fonts/Inter-Regular.otf");
static INTER_SEMIBOLD: &[u8] = include_bytes!("../../fonts/Inter-SemiBold.otf");
static MONO_REGULAR: &[u8] = include_bytes!("../../fonts/JetBrainsMono-Regular.ttf");

/// Synthetic italic slant (no italic file is bundled).
const SYNTH_ITALIC_DEGREES: f32 = 12.0;
/// Horizontal subpixel positions per pixel.
const SUBPIXEL_BINS: f32 = 4.0;
/// Budget of the emoji texture cache: RGBA textures only, `w * h * 4` per
/// record. The rasters kept in memory for `reset_atlas` re-uploads are not
/// counted.
pub const EMOJI_CACHE_BYTES: usize = 4 << 20;

/// First font id of a fallback file; ids below are bundled faces.
pub const FALLBACK_BASE: u8 = 8;
/// Font id of an emoji cluster (no shaped glyphs).
pub(crate) const EMOJI_FONT: u8 = u8::MAX;

/// Font family of a run.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    /// Inter Regular.
    Sans,
    /// Inter SemiBold, a separate file (no synthetic emboldening).
    SansBold,
    /// JetBrains Mono Regular: ligatures off, `tnum` optional.
    Mono,
}

/// Style of a text run. `size_lp` is in layout pixels (dp).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct TextStyle {
    pub face: Face,
    pub italic: bool,
    pub size_lp: f32,
    pub color: Color,
    /// Tabular figures (`tnum`).
    pub tnum: bool,
    /// Extra advance after every cluster, in dp.
    pub letter_spacing_lp: f32,
    /// One line truncated by width with "…" (labels, headings).
    pub ellipsis: bool,
    /// Line step in dp, from explicit `line-height`. `None` keeps the default
    /// [`layout::LINE_HEIGHT_FACTOR`] metrics. Set together with
    /// `frame_height_lp` by [`TextStyle::line_metrics`].
    pub step_lp: Option<f32>,
    /// Calibrated height of the text frame in dp, set together with
    /// `step_lp`; it may be smaller than the step (the rest is leading).
    pub frame_height_lp: Option<f32>,
}

impl TextStyle {
    pub const fn sans(size_lp: f32, color: Color) -> Self {
        Self {
            face: Face::Sans,
            italic: false,
            size_lp,
            color,
            tnum: false,
            letter_spacing_lp: 0.0,
            ellipsis: false,
            step_lp: None,
            frame_height_lp: None,
        }
    }

    pub const fn sans_bold(size_lp: f32, color: Color) -> Self {
        Self {
            face: Face::SansBold,
            ..Self::sans(size_lp, color)
        }
    }

    pub const fn mono(size_lp: f32, color: Color) -> Self {
        Self {
            face: Face::Mono,
            ..Self::sans(size_lp, color)
        }
    }

    pub const fn italic(self) -> Self {
        Self {
            italic: true,
            ..self
        }
    }

    pub const fn tnum(self) -> Self {
        Self { tnum: true, ..self }
    }

    pub const fn letter_spacing(self, lp: f32) -> Self {
        Self {
            letter_spacing_lp: lp,
            ..self
        }
    }

    pub const fn ellipsis(self) -> Self {
        Self {
            ellipsis: true,
            ..self
        }
    }

    /// Explicit line metrics: a line step and a text frame height, both in dp.
    /// Both are set or neither.
    pub const fn line_metrics(self, step_lp: f32, frame_height_lp: f32) -> Self {
        Self {
            step_lp: Some(step_lp),
            frame_height_lp: Some(frame_height_lp),
            ..self
        }
    }

    /// The explicit `(step, frame height)` pair in dp, when both are set.
    pub fn explicit_metrics(&self) -> Option<(f32, f32)> {
        match (self.step_lp, self.frame_height_lp) {
            (Some(step), Some(frame)) => Some((step, frame)),
            _ => None,
        }
    }

    /// Index into the bundled font table: face * 2 + italic.
    pub(crate) fn font_id(&self) -> u8 {
        let face = match self.face {
            Face::Sans => 0,
            Face::SansBold => 2,
            Face::Mono => 4,
        };
        face + self.italic as u8
    }
}

/// One bundled font variant; italic is synthetic, bold is a separate file.
#[derive(Copy, Clone)]
pub(crate) struct FontEntry {
    pub font: FontRef<'static>,
    pub charmap: Charmap<'static>,
    pub synth_italic: bool,
    /// Ascent / descent per em (positive numbers).
    pub ascent_em: f32,
    pub descent_em: f32,
}

impl FontEntry {
    fn from_static(data: &'static [u8], synth_italic: bool) -> Self {
        let Some(font) = FontRef::from_index(data, 0) else {
            unreachable!("bundled font data must parse");
        };
        let m = font.metrics(&[]);
        let upem = m.units_per_em.max(1) as f32;
        Self {
            font,
            charmap: font.charmap(),
            synth_italic,
            ascent_em: m.ascent / upem,
            descent_em: m.descent.abs() / upem,
        }
    }

    fn covers(&self, ch: char) -> bool {
        self.charmap.map(ch) != 0
    }

    pub(crate) fn covers_char(&self, ch: char) -> bool {
        self.covers(ch)
    }
}

fn load_fonts() -> [FontEntry; 6] {
    [
        FontEntry::from_static(INTER_REGULAR, false),
        FontEntry::from_static(INTER_REGULAR, true),
        FontEntry::from_static(INTER_SEMIBOLD, false),
        FontEntry::from_static(INTER_SEMIBOLD, true),
        FontEntry::from_static(MONO_REGULAR, false),
        FontEntry::from_static(MONO_REGULAR, true),
    ]
}

/// The bundled file of a face, for tests (`bold_uses_semibold_face`).
pub fn face_data(face: Face) -> &'static [u8] {
    match face {
        Face::Sans => INTER_REGULAR,
        Face::SansBold => INTER_SEMIBOLD,
        Face::Mono => MONO_REGULAR,
    }
}

/// One loaded fallback file. The bytes stay in `data` for the life of the
/// system, so `font` may be used as `'static`.
struct FallbackEntry {
    /// Keeps the bytes behind `font` alive for the life of the system.
    #[allow(dead_code)]
    data: FontData,
    font: FontRef<'static>,
    charmap: Charmap<'static>,
    ascent_em: f32,
    descent_em: f32,
}

impl FallbackEntry {
    fn from_data(data: FontData) -> Option<Self> {
        let bytes = data.bytes();
        let font = FontRef::from_index(bytes, 0)?;
        // SAFETY: `bytes` is owned by `data`, which this entry keeps in the
        // same struct for as long as the `TextSystem` lives; the ref is only
        // used while that system owns the entry.
        let font: FontRef<'static> =
            unsafe { std::mem::transmute::<FontRef<'_>, FontRef<'static>>(font) };
        let m = font.metrics(&[]);
        let upem = m.units_per_em.max(1) as f32;
        Some(Self {
            data,
            font,
            charmap: font.charmap(),
            ascent_em: m.ascent / upem,
            descent_em: m.descent.abs() / upem,
        })
    }
}

/// One slot of the fallback chain. `Untried` and `Failed` both lack a font,
/// but only `Untried` may still call [`FallbackFonts::load`]: the trait loads
/// each index at most once, successful or not.
enum FallbackSlot {
    Untried,
    Failed,
    Loaded(FallbackEntry),
}

impl FallbackSlot {
    fn loaded(&self) -> Option<&FallbackEntry> {
        match self {
            FallbackSlot::Loaded(entry) => Some(entry),
            FallbackSlot::Untried | FallbackSlot::Failed => None,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
struct GlyphKey {
    font: u8,
    subpx: u8,
    glyph: u16,
    size_64: u32,
}

/// One entry of the shared atlas: a text glyph or an icon mask.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
enum AtlasKey {
    Glyph(GlyphKey),
    /// An icon mask: the icon's id (its `Icon` discriminant) and the mask's
    /// pixel size.
    Mask {
        id: u32,
        px: u32,
    },
}

/// Atlas entry; `w == 0` means an empty glyph (space) or one that did not fit.
#[derive(Copy, Clone, Debug)]
struct AtlasGlyph {
    left: i32,
    top: i32,
    w: u32,
    h: u32,
    x: u32,
    y: u32,
}

struct GlyphAtlas {
    map: HashMap<AtlasKey, AtlasGlyph>,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    overflowed: bool,
}

impl GlyphAtlas {
    fn new() -> Self {
        Self {
            map: HashMap::with_capacity(1024),
            shelf_x: 1,
            shelf_y: 1,
            shelf_h: 0,
            overflowed: false,
        }
    }

    fn reset(&mut self) {
        self.map.clear();
        self.shelf_x = 1;
        self.shelf_y = 1;
        self.shelf_h = 0;
        self.overflowed = false;
    }

    /// Reserves a `w`x`h` region (1 px gap around it), or `None` when full.
    fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w + 2 > ATLAS_SIZE || h + 2 > ATLAS_SIZE {
            return None;
        }
        if self.shelf_x + w + 1 > ATLAS_SIZE {
            self.shelf_y += self.shelf_h + 1;
            self.shelf_x = 1;
            self.shelf_h = 0;
        }
        if self.shelf_y + h + 1 > ATLAS_SIZE {
            return None;
        }
        let pos = (self.shelf_x, self.shelf_y);
        self.shelf_x += w + 1;
        self.shelf_h = self.shelf_h.max(h);
        Some(pos)
    }
}

type EmojiKey = (String, u32);

/// One cached emoji image: the GPU texture, the raster kept for `reset_atlas`
/// re-uploads, and the LRU bookkeeping.
struct EmojiEntry {
    /// RGBA pixels; kept after the upload so a lost context re-uploads the
    /// same texture id without rasterizing again.
    bitmap: EmojiBitmap,
    /// Id from the shared [`TextureIds`], handed out once per record.
    texture: TextureId,
    /// True once the bitmap has been uploaded into `texture`; cleared by
    /// `reset_atlas` (context loss). The executor keeps textures between
    /// frames, so they are uploaded once, not once per frame.
    uploaded: bool,
    /// Advance in pixels at the requested size.
    scale: f32,
    /// Bytes the texture occupies: `w * h * 4`. The retained raster is not
    /// counted: [`EMOJI_CACHE_BYTES`] and [`TextSystem::emoji_cache_bytes`]
    /// are about GPU textures.
    bytes: usize,
    /// Number of the last frame that touched the record (layout or draw);
    /// the least recently touched record is evicted first.
    touched: u64,
    /// Insertion order; breaks ties between records touched in the same frame
    /// so eviction does not depend on `HashMap` iteration.
    serial: u64,
}

/// Fonts + shaping + fallback chain + glyph atlas + emoji cache. One per
/// surface / window.
pub struct TextSystem {
    pub(crate) fonts: [FontEntry; 6],
    pub(crate) shape: ShapeContext,
    scale_ctx: ScaleContext,
    atlas: GlyphAtlas,
    image: Image,
    fallback: Box<dyn FallbackFonts>,
    /// Fallback chain slots; slot i has font id `FALLBACK_BASE + i`.
    fallback_entries: Vec<FallbackSlot>,
    /// (character, primary font id) -> font id; 0 = no font has the glyph.
    resolved: HashMap<(char, u8), u8>,
    emoji: Box<dyn EmojiRaster>,
    emoji_cache: HashMap<EmojiKey, EmojiEntry>,
    /// Bytes of the cached emoji textures (`w * h * 4` per record); retained
    /// rasters are not counted.
    emoji_bytes: usize,
    /// Cache budget; [`EMOJI_CACHE_BYTES`] unless a test lowers it.
    emoji_limit: usize,
    /// Frame counter; records touched in the current frame are not evicted.
    frame: u64,
    /// Insertion counter for deterministic eviction ties.
    next_serial: u64,
    /// Texture ids of the executor this system draws into, shared with every
    /// other producer of that context.
    ids: TextureIds,
    /// Texture frees waiting for the next recorded frame.
    pending_frees: Vec<TextureId>,
    /// Frees already recorded into the current frame's list. If that frame
    /// overflows the glyph atlas, its list is discarded and these frees never
    /// reach the executor, so they go back to `pending_frees` for the redraw.
    frame_frees: Vec<TextureId>,
    /// Mono cell advance per pixel size (1/64 px), for fallback normalization.
    mono_cells: HashMap<u32, f32>,
}

impl TextSystem {
    pub fn new(
        fallback: Box<dyn FallbackFonts>,
        emoji: Box<dyn EmojiRaster>,
        ids: TextureIds,
    ) -> Self {
        let n = fallback.len();
        Self {
            fonts: load_fonts(),
            shape: ShapeContext::new(),
            scale_ctx: ScaleContext::new(),
            atlas: GlyphAtlas::new(),
            image: Image::new(),
            fallback,
            fallback_entries: (0..n.min(64)).map(|_| FallbackSlot::Untried).collect(),
            resolved: HashMap::with_capacity(256),
            emoji,
            emoji_cache: HashMap::new(),
            emoji_bytes: 0,
            emoji_limit: EMOJI_CACHE_BYTES,
            frame: 0,
            next_serial: 0,
            ids,
            pending_frees: Vec::new(),
            frame_frees: Vec::new(),
            mono_cells: HashMap::new(),
        }
    }

    /// A system with no fallback fonts and no emoji (tests of pure layout);
    /// it gets a texture id source of its own.
    pub fn without_fallback() -> Self {
        Self::new(
            Box::new(EmptyFallback),
            Box::new(NoEmoji),
            TextureIds::new(),
        )
    }

    /// Call once before recording a frame. Returns true when the previous
    /// frame overflowed the glyph atlas: its list was discarded and is
    /// recorded again. Texture frees of evicted emoji are recorded into
    /// `list`.
    pub fn begin_frame(&mut self, list: &mut DrawList) -> bool {
        self.frame += 1;
        self.evict_emoji();
        let overflowed = self.atlas.overflowed;
        if overflowed {
            self.pending_frees.append(&mut self.frame_frees);
            self.reset_atlas();
        } else {
            self.frame_frees.clear();
        }
        self.flush_frees(list);
        overflowed
    }

    /// Moves queued free commands into `list`, remembering them while that
    /// list can still be discarded by an atlas overflow.
    fn flush_frees(&mut self, list: &mut DrawList) {
        for tex in std::mem::take(&mut self.pending_frees) {
            list.free_texture(tex);
            self.frame_frees.push(tex);
        }
    }

    /// Forgets every cached glyph and marks every emoji texture un-uploaded,
    /// so the next frames upload them again (glyphs are also rasterized
    /// anew). Call when the GL context is recreated.
    pub fn reset_atlas(&mut self) {
        self.atlas.reset();
        for e in self.emoji_cache.values_mut() {
            e.uploaded = false;
        }
    }

    /// True when some glyph of the current frame did not fit into the atlas:
    /// the frame is incomplete and must be redrawn after `begin_frame`.
    pub fn atlas_overflowed(&self) -> bool {
        self.atlas.overflowed
    }

    /// Number of glyph bitmaps cached in the atlas (icon masks excluded).
    pub fn atlas_glyph_count(&self) -> usize {
        self.atlas
            .map
            .keys()
            .filter(|k| matches!(k, AtlasKey::Glyph(_)))
            .count()
    }

    /// Bytes the cached emoji textures occupy on the GPU (`w * h * 4` per
    /// record). The rasters kept in memory for `reset_atlas` re-uploads are
    /// not counted.
    pub fn emoji_cache_bytes(&self) -> usize {
        self.emoji_bytes
    }

    /// Number of emoji records cached.
    pub fn emoji_cache_len(&self) -> usize {
        self.emoji_cache.len()
    }

    /// Lowers the cache budget; for tests, so they need not allocate 4 MiB of
    /// images. The excess goes at the start of the next frame, when records of
    /// the finished frame may be evicted.
    #[doc(hidden)]
    pub fn set_emoji_cache_limit(&mut self, bytes: usize) {
        self.emoji_limit = bytes;
    }

    pub(crate) fn font_entry(&self, font: u8) -> FontEntry {
        if font < self.fonts.len() as u8 {
            return self.fonts[font as usize];
        }
        let Some(e) = font
            .checked_sub(FALLBACK_BASE)
            .and_then(|idx| self.fallback_entries.get(idx as usize))
            .and_then(|slot| slot.loaded())
        else {
            return self.fonts[0];
        };
        FontEntry {
            font: e.font,
            charmap: e.charmap,
            synth_italic: false,
            ascent_em: e.ascent_em,
            descent_em: e.descent_em,
        }
    }

    /// Font id for `ch` in a run whose primary is `primary`, or `None` when
    /// no bundled or fallback font has the glyph (the caller substitutes
    /// U+FFFD).
    pub(crate) fn font_for(&mut self, primary: u8, ch: char) -> Option<u8> {
        let primary_entry = self.fonts[primary as usize];
        if primary_entry.covers(ch) {
            return Some(primary);
        }
        if ch.is_whitespace() || ch.is_control() {
            return Some(primary);
        }
        if let Some(&id) = self.resolved.get(&(ch, primary)) {
            return (id != 0).then_some(id);
        }
        let mut found = None;
        let n = self.fallback.len().min(self.fallback_entries.len());
        for i in 0..n {
            if matches!(self.fallback_entries[i], FallbackSlot::Untried) {
                let data = self.fallback.load(i);
                self.fallback_entries[i] = match data.and_then(FallbackEntry::from_data) {
                    Some(entry) => FallbackSlot::Loaded(entry),
                    None => FallbackSlot::Failed,
                };
            }
            let Some(entry) = self.fallback_entries[i].loaded() else {
                continue;
            };
            if entry.charmap.map(ch) != 0 {
                found = Some(FALLBACK_BASE + i as u8);
                break;
            }
        }
        if found.is_none() {
            // Another bundled face may have it (JetBrains Mono carries the
            // replacement character, Inter does not).
            found = (0..self.fonts.len() as u8).find(|&id| self.fonts[id as usize].covers(ch));
        }
        self.resolved.insert((ch, primary), found.unwrap_or(0));
        found
    }

    /// Font that draws U+FFFD for a run whose primary is `primary`; the
    /// primary font when it covers the replacement character itself.
    pub(crate) fn replacement_font(&mut self, primary: u8) -> u8 {
        self.font_for(primary, '\u{FFFD}').unwrap_or(primary)
    }

    /// True when the fallback chain has at least one loaded font.
    pub fn has_fallback(&self) -> bool {
        self.fallback_entries.iter().any(|s| s.loaded().is_some())
    }

    /// Emoji cluster advance at `px`, rasterizing on the first use. The
    /// result is cached by (cluster, size) under the cache budget; the record
    /// counts as used by the current frame.
    pub(crate) fn emoji_advance(&mut self, cluster: &str, px: f32) -> f32 {
        let key = (cluster.to_string(), (px.max(0.0) * 64.0).round() as u32);
        let frame = self.frame;
        if let Some(e) = self.emoji_cache.get_mut(&key) {
            e.touched = frame;
            return e.scale;
        }
        // No image: reserve one em so the line stays readable.
        self.rasterize_emoji(key, cluster, px).unwrap_or(px)
    }

    /// Rasterizes one emoji record and caches it as touched by the current
    /// frame. Returns the advance, or `None` when the rasterizer has no image
    /// for the cluster.
    fn rasterize_emoji(&mut self, key: EmojiKey, cluster: &str, px: f32) -> Option<f32> {
        let size_px = px.round().max(1.0) as u32;
        let bitmap = self.emoji.raster(cluster, size_px)?;
        let tex = self.ids.next();
        let advance = if bitmap.h == 0 {
            px
        } else {
            bitmap.w.max(1) as f32 * px / bitmap.h as f32
        };
        let bytes = bitmap.w as usize * bitmap.h as usize * 4;
        let serial = self.next_serial;
        self.next_serial += 1;
        let entry = EmojiEntry {
            bitmap,
            texture: tex,
            uploaded: false,
            scale: advance,
            bytes,
            touched: self.frame,
            serial,
        };
        self.emoji_bytes += bytes;
        self.emoji_cache.insert(key, entry);
        Some(advance)
    }

    /// Drops the least recently used records until the texture bytes fit the
    /// budget and queues their textures for the next recorded frame.
    fn evict_emoji(&mut self) {
        let frame = self.frame;
        while self.emoji_bytes > self.emoji_limit {
            let victim = self
                .emoji_cache
                .iter()
                .filter(|(_, e)| e.touched != frame)
                .min_by_key(|(_, e)| (e.touched, e.serial))
                .map(|(k, _)| k.clone());
            let Some(key) = victim else {
                break;
            };
            if let Some(e) = self.emoji_cache.remove(&key) {
                self.emoji_bytes -= e.bytes;
                self.pending_frees.push(e.texture);
            }
        }
    }

    /// Mono cell width in px: advance of a digit in the primary mono face at
    /// `px`. Fallback glyphs in a mono run are forced into whole cells, so
    /// columns never shift.
    pub(crate) fn mono_cell_px(&mut self, px: f32) -> f32 {
        let key = (px.max(0.0) * 64.0).round() as u32;
        if let Some(&w) = self.mono_cells.get(&key) {
            return w;
        }
        let entry = self.fonts[TextStyle::mono(0.0, Color::TRANSPARENT).font_id() as usize];
        let mut shaper = self
            .shape
            .builder(entry.font)
            .script(swash::text::Script::Latin)
            .size(px)
            .build();
        shaper.add_str("0");
        let mut cell = 0.0;
        shaper.shape_with(|c| {
            for g in c.glyphs {
                cell += g.advance;
            }
        });
        if cell <= 0.0 {
            cell = px;
        }
        self.mono_cells.insert(key, cell);
        cell
    }

    /// Draws a laid-out paragraph with its top-left at (`x`, `y`) dp.
    /// `para` must have been laid out at `list.scale()`. Lines outside the
    /// current clip are skipped. New glyphs are rasterized and queued as atlas
    /// uploads, emoji as RGBA textures; every recorded list must be executed.
    pub fn draw_paragraph(&mut self, list: &mut DrawList, para: &Paragraph, x: f32, y: f32) {
        self.flush_frees(list);
        let scale = list.scale();
        debug_assert!(
            (para.layout_scale() - scale).abs() < 1e-6,
            "paragraph laid out at another scale"
        );
        let ox = (x * scale).round();
        let oy = (y * scale).round();
        let clip = list.current_clip();
        let (clip_top, clip_bottom) = (clip.y as f32, (clip.y + clip.h) as f32);
        let clusters = para.clusters();
        let glyphs = para.glyphs();
        for line in para.lines() {
            let top = oy + line.top as f32;
            if top >= clip_bottom || top + line.height as f32 <= clip_top {
                continue;
            }
            let baseline = oy + line.baseline as f32;
            let mut pen = ox;
            for c in &clusters[line.clusters.start as usize..line.clusters.end as usize] {
                if para.is_inline_cluster(c) {
                    pen += c.advance;
                    continue;
                }
                let style = para.style(c.style);
                if c.font == EMOJI_FONT {
                    let text = &para.text()[c.bytes.start as usize..c.bytes.end as usize];
                    self.draw_emoji(list, text, style.size_lp * scale, pen, baseline);
                    pen += c.advance;
                    continue;
                }
                let size_px = style.size_lp * scale;
                let mut advanced = 0.0f32;
                for g in &glyphs[c.glyphs.start as usize..c.glyphs.end as usize] {
                    if !c.is_whitespace() {
                        let gx = pen + g.x;
                        self.draw_glyph(
                            list,
                            c.font,
                            g.id,
                            size_px,
                            gx,
                            baseline - g.y,
                            style.color,
                            g.scale_x,
                        );
                    }
                    pen += g.advance;
                    advanced += g.advance;
                }
                pen += c.advance - advanced;
            }
        }
    }

    /// Convenience wrapper that rasterizes `icon` via `icons` and draws it at
    /// `rect_dp` (dp) tinted with `color`.
    pub fn draw_icon(
        &mut self,
        list: &mut DrawList,
        icons: &mut crate::icons::IconRasterizer,
        icon: crate::icons::Icon,
        rect_dp: Rect,
        color: Color,
    ) {
        let rect_px = rect_dp.scaled(list.scale()).snapped();
        let px = rect_px.w.min(rect_px.h).round().max(1.0) as u32;
        let raster = icons.raster(icon, px);
        self.draw_mask(
            list,
            icon as u32,
            raster.width,
            (raster.width, raster.height, &raster.mask),
            rect_px,
            color,
        );
    }

    /// Draws an icon mask — `(width, height, pixels)`, R8 alpha, tight rows —
    /// into the shared atlas and records a tinted quad at `rect_px` (physical
    /// pixels). `id` and `px` name the mask in the atlas key: the first call
    /// allocates a region, uploads it and remembers it, later calls only
    /// record the quad. After [`TextSystem::reset_atlas`] the next call
    /// re-uploads the same pixels without rasterizing. A mask that does not
    /// fit sets `atlas_overflowed` and records no quad, like a glyph.
    pub fn draw_mask(
        &mut self,
        list: &mut DrawList,
        id: u32,
        px: u32,
        mask: (u32, u32, &[u8]),
        rect_px: Rect,
        color: Color,
    ) {
        self.draw_mask_turned(list, id, px, mask, rect_px, color, 0.0);
    }

    /// [`TextSystem::draw_mask`] turned by `angle_rad` around the centre of
    /// `rect_px`; 0 is the still mask, the same quad.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_mask_turned(
        &mut self,
        list: &mut DrawList,
        id: u32,
        px: u32,
        mask: (u32, u32, &[u8]),
        rect_px: Rect,
        color: Color,
        angle_rad: f32,
    ) {
        let (w, h, pixels) = mask;
        if w == 0 || h == 0 {
            return;
        }
        debug_assert_eq!(
            pixels.len(),
            (w * h) as usize,
            "an icon mask must be w*h bytes"
        );
        let key = AtlasKey::Mask { id, px };
        let entry = match self.atlas.map.get(&key) {
            Some(e) => *e,
            None => {
                let Some((x, y)) = self.atlas.alloc(w, h) else {
                    self.atlas.overflowed = true;
                    return;
                };
                list.upload_atlas_region(x, y, w, h, pixels);
                let entry = AtlasGlyph {
                    left: 0,
                    top: 0,
                    w,
                    h,
                    x,
                    y,
                };
                self.atlas.map.insert(key, entry);
                entry
            }
        };
        let s = ATLAS_SIZE as f32;
        let uv = [
            entry.x as f32 / s,
            entry.y as f32 / s,
            (entry.x + entry.w) as f32 / s,
            (entry.y + entry.h) as f32 / s,
        ];
        list.glyph_px_rotated(rect_px, uv, color, angle_rad);
    }

    /// Draws one emoji cluster at `px` pixels.
    fn draw_emoji(&mut self, list: &mut DrawList, cluster: &str, px: f32, x: f32, baseline: f32) {
        let key = (cluster.to_string(), (px.max(0.0) * 64.0).round() as u32);
        let frame = self.frame;
        match self.emoji_cache.get_mut(&key) {
            Some(e) => e.touched = frame,
            None => {
                if self.rasterize_emoji(key.clone(), cluster, px).is_none() {
                    return;
                }
            }
        }
        let Some(e) = self.emoji_cache.get_mut(&key) else {
            return;
        };
        if !e.uploaded {
            list.upload_texture(e.texture, e.bitmap.w, e.bitmap.h, &e.bitmap.rgba_premul);
            e.uploaded = true;
        }
        let scale = list.scale();
        let (w, h) = (e.bitmap.w as f32 / scale, e.bitmap.h as f32 / scale);
        let rect = Rect::new(
            (x / scale).round(),
            ((baseline - e.bitmap.h as f32) / scale).round(),
            w,
            h,
        );
        list.image(rect, e.texture, [0.0, 0.0, 1.0, 1.0], 0.0, 1.0);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_glyph(
        &mut self,
        list: &mut DrawList,
        font: u8,
        glyph: u16,
        size_px: f32,
        x: f32,
        baseline: f32,
        color: Color,
        scale_x: f32,
    ) {
        let fx = x.floor();
        let subpx = (((x - fx) * SUBPIXEL_BINS) as u8).min(SUBPIXEL_BINS as u8 - 1);
        let glyph = GlyphKey {
            font,
            subpx,
            glyph,
            size_64: (size_px * 64.0).round() as u32,
        };
        let key = AtlasKey::Glyph(glyph);
        let entry = match self.atlas.map.get(&key) {
            Some(e) => *e,
            None => match self.rasterize(list, glyph, size_px) {
                Some(e) => e,
                None => return,
            },
        };
        if entry.w == 0 {
            return;
        }
        let s = ATLAS_SIZE as f32;
        let rect = Rect::new(
            fx + entry.left as f32,
            baseline.round() - entry.top as f32,
            entry.w as f32 * scale_x,
            entry.h as f32,
        );
        let uv = [
            entry.x as f32 / s,
            entry.y as f32 / s,
            (entry.x + entry.w) as f32 / s,
            (entry.y + entry.h) as f32 / s,
        ];
        list.glyph_px(rect, uv, color);
    }

    /// Rasterizes a glyph, packs it and queues its upload. `None` on overflow.
    fn rasterize(
        &mut self,
        list: &mut DrawList,
        key: GlyphKey,
        size_px: f32,
    ) -> Option<AtlasGlyph> {
        let entry = self.font_entry(key.font);
        let mut scaler = self
            .scale_ctx
            .builder(entry.font)
            .size(size_px)
            .hint(false)
            .build();
        let mut render = Render::new(&[Source::Outline]);
        render
            .format(Format::Alpha)
            .offset(Vector::new(key.subpx as f32 / SUBPIXEL_BINS, 0.0));
        if entry.synth_italic {
            render.transform(Some(Transform::skew(
                Angle::from_degrees(SYNTH_ITALIC_DEGREES),
                Angle::ZERO,
            )));
        }
        self.image.clear();
        let ok = render.render_into(&mut scaler, key.glyph, &mut self.image);
        let p = self.image.placement;
        let mut glyph = AtlasGlyph {
            left: p.left,
            top: p.top,
            w: p.width,
            h: p.height,
            x: 0,
            y: 0,
        };
        if !ok || p.width == 0 || p.height == 0 {
            glyph.w = 0;
            self.atlas.map.insert(AtlasKey::Glyph(key), glyph);
            return Some(glyph);
        }
        let Some((x, y)) = self.atlas.alloc(p.width, p.height) else {
            self.atlas.overflowed = true;
            return None;
        };
        glyph.x = x;
        glyph.y = y;
        list.upload_atlas_region(x, y, p.width, p.height, &self.image.data);
        self.atlas.map.insert(AtlasKey::Glyph(key), glyph);
        Some(glyph)
    }
}

/// Detects emoji clusters for itemization (see [`emoji::cluster_len`]).
pub(crate) fn emoji_cluster_len(s: &str) -> Option<usize> {
    cluster_len(s)
}
