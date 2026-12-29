//! Fallback fonts: the chain the layout walks when the primary font of a
//! style has no glyph.
//!
//! The platform owns the chain; `rudis-text` only asks index by index and maps
//! a file on the first request. Order matters: the first index whose font
//! covers the character wins, and a file is loaded at most once. Only text
//! fonts take part; emoji clusters go to [`super::EmojiRaster`] instead.

use std::sync::Arc;

/// Bytes of one fallback font file, shared with the layout.
///
/// The `Arc` keeps the bytes alive while a `swash::FontRef` points into them
/// (the layout stores the ref for the lifetime of the `TextSystem`).
#[derive(Clone)]
pub struct FontData(pub Arc<dyn AsRef<[u8]> + Send + Sync>);

impl FontData {
    pub fn new(bytes: impl AsRef<[u8]> + Send + Sync + 'static) -> Self {
        Self(Arc::new(bytes))
    }

    pub fn bytes(&self) -> &[u8] {
        self.0.as_ref().as_ref()
    }
}

impl std::fmt::Debug for FontData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontData")
            .field("len", &self.bytes().len())
            .finish()
    }
}

/// The fallback chain, provided by the platform shell.
pub trait FallbackFonts {
    /// Number of fonts in the chain (may be discovered lazily by the shell).
    fn len(&self) -> usize;

    /// Bytes of the font at `index`; `None` when it cannot be read. Called at
    /// most once per index: the layout caches the result, successful or not.
    fn load(&mut self, index: usize) -> Option<FontData>;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A chain with no fonts (tests without fallback, headless without system fonts).
pub struct EmptyFallback;

impl FallbackFonts for EmptyFallback {
    fn len(&self) -> usize {
        0
    }

    fn load(&mut self, _index: usize) -> Option<FontData> {
        None
    }
}
