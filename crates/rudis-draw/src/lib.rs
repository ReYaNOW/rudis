//! Backend-neutral drawing command list: the only graphics boundary of the app.
//!
//! UI and text layers record quads, clips, atlas uploads and texture
//! uploads/frees into a [`DrawList`]; a backend implementing [`Executor`]
//! replays them (`rudis-gl` on a GPU context, `rudis-headless` in offscreen
//! tests). No graphics crate is a dependency of this crate.

pub mod draw_list;
pub mod geometry;

pub use draw_list::{
    ATLAS_SIZE, AtlasUpload, DrawCmd, DrawList, Executor, GradientDir, Quad, QuadKind, TextureId,
    TextureUpload, YuvColorSpace, YuvI420Upload, YuvImageParams,
};
pub use geometry::{Color, IRect, Rect, palette};

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Source of texture ids for one GL context, shared by every producer that
/// uploads into it (text emoji, thumbnails, video frames). Ids start at 1,
/// so no producer may start its own counter: two counters would hand out the
/// same id to two textures.
#[derive(Clone)]
pub struct TextureIds(Arc<AtomicU32>);

impl TextureIds {
    pub fn new() -> Self {
        Self(Arc::new(AtomicU32::new(1)))
    }

    /// The next id; ids are handed out once and never reused (an executor
    /// frees a texture only through the recorded `FreeTexture` command).
    pub fn next(&self) -> TextureId {
        TextureId(self.0.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for TextureIds {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TextureIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TextureIds")
            .field(&self.0.load(Ordering::Relaxed))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_ids_start_at_one_and_never_repeat() {
        let ids = TextureIds::new();
        let clone = ids.clone();
        assert_eq!(ids.next(), TextureId(1));
        assert_eq!(clone.next(), TextureId(2));
        assert_eq!(ids.next(), TextureId(3));
        assert_eq!(TextureIds::default().next(), TextureId(1));
    }
}
