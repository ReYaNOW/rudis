//! Self-contained text shaping, paragraph layout, glyph atlas, fallback/emoji
//! hooks, and vector icon rasterization for Rudis.
//!
//! Produces only [`rudis_draw::DrawList`] commands (atlas uploads, texture
//! uploads/frees, and glyph/image quads) and has no graphics or product UI
//! dependencies.

pub mod icons;
pub mod text;

pub use icons::{Icon, IconRasterizer, IconUse, Raster, rasterize};
pub use text::{
    BitmapEmojiRaster, Cluster, EMOJI_CACHE_BYTES, EmojiBitmap, EmojiRaster, EmptyFallback,
    FALLBACK_BASE, Face, FallbackFonts, FontData, Inline, InlinePlace, InlineSegment, Line,
    LineFrame, NoEmoji, Paragraph, ShapedGlyph, SystemFallbackFonts, TextStyle, TextSystem, Wrap,
    emoji, emoji_raster, face_data, fallback, fallback_sys, hit_test, layout,
};
