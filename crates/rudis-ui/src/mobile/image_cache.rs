//! Bounded LRU GPU texture cache for mobile attachments and GIFs.

use std::collections::{HashMap, HashSet};

use rudis_draw::{DrawList, TextureId};
use uuid::Uuid;

/// Maximum GPU texture memory budget for mobile attachment/GIF previews (16 MiB).
pub const MOBILE_IMAGE_GPU_BUDGET_BYTES: usize = 16 * 1024 * 1024;
/// Target thumbnail dimension for chat feed attachment previews (px).
pub const THUMB_PX: u32 = 480;
/// Target max dimension for full-screen `MediaViewer` textures (px).
pub const VIEWER_PX: u32 = 1600;
/// Disjoint `TextureId` base for mobile image cache (`0x8000_0000`).
pub(super) const MOBILE_IMAGE_TEX_BASE: u32 = 0x8000_0000;

/// Cache key for [`ImageTextureCache`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ImageCacheKey {
    Attachment { id: Uuid, max_dim: u32 },
    Gif { id: String, frame_index: u32 },
}

struct ImageCacheEntry {
    tex_id: TextureId,
    width: u32,
    height: u32,
    bytes: usize,
    last_used_tick: u64,
}

/// Bounded LRU GPU texture cache (≤ 16 MiB) for mobile attachments and GIFs.
pub struct ImageTextureCache {
    entries: HashMap<ImageCacheKey, ImageCacheEntry>,
    pending_frees: Vec<TextureId>,
    total_bytes: usize,
    max_bytes: usize,
    tick: u64,
    next_id: u32,
}

impl Default for ImageTextureCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageTextureCache {
    #[must_use]
    pub fn new() -> Self {
        Self::with_budget(MOBILE_IMAGE_GPU_BUDGET_BYTES)
    }

    #[must_use]
    pub fn with_budget(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            pending_frees: Vec::new(),
            total_bytes: 0,
            max_bytes,
            tick: 0,
            next_id: MOBILE_IMAGE_TEX_BASE,
        }
    }

    #[must_use]
    pub fn bytes_used(&self) -> usize {
        self.total_bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn pending_free_count(&self) -> usize {
        self.pending_frees.len()
    }

    /// Emits `DrawCmd::FreeTexture` for any evicted textures.
    pub fn flush_pending_frees(&mut self, list: &mut DrawList) {
        for tid in self.pending_frees.drain(..) {
            list.free_texture(tid);
        }
    }

    /// Drops all tracked GPU handles and `pending_frees` without emitting GL
    /// `FreeTexture` commands (used on EGL context loss).
    pub fn reset_gpu(&mut self) {
        self.entries.clear();
        self.pending_frees.clear();
        self.total_bytes = 0;
    }

    /// Evicts all cached textures and queues their `TextureId`s for GPU
    /// reclamation on the next frame (used on session logout).
    pub fn clear_all(&mut self) {
        for (_, entry) in self.entries.drain() {
            self.pending_frees.push(entry.tex_id);
        }
        self.total_bytes = 0;
    }

    /// Evicts cached textures that are not pinned on screen, queuing freed
    /// `TextureId`s in `pending_frees`. When `critical == true`, evicts all
    /// non-pinned attachments and all GIF textures.
    pub fn trim_unpinned(&mut self, pinned_attachments: &HashSet<Uuid>, critical: bool) {
        let mut freed_bytes = 0usize;
        self.entries.retain(|key, entry| {
            let keep = match key {
                ImageCacheKey::Attachment { id, .. } => pinned_attachments.contains(id),
                ImageCacheKey::Gif { .. } => !critical,
            };
            if !keep {
                freed_bytes = freed_bytes.saturating_add(entry.bytes);
                self.pending_frees.push(entry.tex_id);
            }
            keep
        });
        self.total_bytes = self.total_bytes.saturating_sub(freed_bytes);
        if !critical {
            let soft_budget = self.max_bytes / 2;
            while self.total_bytes > soft_budget {
                let victim = self
                    .entries
                    .iter()
                    .filter(|(k, _)| matches!(k, ImageCacheKey::Gif { .. }))
                    .min_by_key(|(_, e)| e.last_used_tick)
                    .map(|(k, _)| k.clone());
                let Some(victim_key) = victim else {
                    break;
                };
                if let Some(entry) = self.entries.remove(&victim_key) {
                    self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                    self.pending_frees.push(entry.tex_id);
                }
            }
        }
    }

    /// Returns cached `TextureId` if present and refreshes its LRU timestamp
    /// without requiring pixel data or triggering any decode.
    pub fn get(&mut self, key: &ImageCacheKey) -> Option<TextureId> {
        let entry = self.entries.get_mut(key)?;
        self.tick = self.tick.saturating_add(1);
        entry.last_used_tick = self.tick;
        Some(entry.tex_id)
    }

    /// Returns cached `TextureId` if present (updating LRU without invoking
    /// `produce`), otherwise invokes `produce` once on cache miss and uploads
    /// the returned `(width, height, rgba_premul)` texture.
    pub fn get_or_upload_with<F>(
        &mut self,
        key: ImageCacheKey,
        list: &mut DrawList,
        produce: F,
    ) -> Option<TextureId>
    where
        F: FnOnce() -> Option<(u32, u32, Vec<u8>)>,
    {
        if let Some(tid) = self.get(&key) {
            return Some(tid);
        }
        let (width, height, rgba_premul) = produce()?;
        self.get_or_upload(key, width, height, &rgba_premul, list)
    }

    /// Returns cached `TextureId` if present, otherwise uploads premultiplied
    /// RGBA pixels after evicting LRU entries to stay within `max_bytes`.
    pub fn get_or_upload(
        &mut self,
        key: ImageCacheKey,
        width: u32,
        height: u32,
        rgba_premul: &[u8],
        list: &mut DrawList,
    ) -> Option<TextureId> {
        self.tick = self.tick.saturating_add(1);
        let now_tick = self.tick;

        if let Some(entry) = self.entries.get_mut(&key) {
            if entry.width == width && entry.height == height {
                entry.last_used_tick = now_tick;
                return Some(entry.tex_id);
            }
            let old_tid = entry.tex_id;
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            self.entries.remove(&key);
            self.pending_frees.push(old_tid);
        }

        if width == 0 || height == 0 {
            return None;
        }
        let bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))?;
        if rgba_premul.len() != bytes || bytes > self.max_bytes {
            return None;
        }

        while self.total_bytes.saturating_add(bytes) > self.max_bytes {
            if !self.evict_lru() {
                break;
            }
        }

        let tex_id = TextureId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1);
        if self.next_id < MOBILE_IMAGE_TEX_BASE {
            self.next_id = MOBILE_IMAGE_TEX_BASE;
        }
        list.upload_texture(tex_id, width, height, rgba_premul);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            ImageCacheEntry {
                tex_id,
                width,
                height,
                bytes,
                last_used_tick: now_tick,
            },
        );
        Some(tex_id)
    }

    fn evict_lru(&mut self) -> bool {
        let Some(victim_key) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used_tick)
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        if let Some(entry) = self.entries.remove(&victim_key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            self.pending_frees.push(entry.tex_id);
            true
        } else {
            false
        }
    }

    /// Returns attachment UUIDs currently resident in GPU cache.
    #[must_use]
    pub fn pinned_attachment_ids(&self) -> HashSet<Uuid> {
        self.entries
            .keys()
            .filter_map(|k| match k {
                ImageCacheKey::Attachment { id, .. } => Some(*id),
                ImageCacheKey::Gif { .. } => None,
            })
            .collect()
    }
}
