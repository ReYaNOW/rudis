//! Two-level GIF/sticker preview cache, avatar image LRU cache, and favorite GIF deduplication.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rudis_media::DecodedRgba;
use rudis_proto::FavoriteGifDto;
use uuid::Uuid;

use crate::ui_contract::GifPreviewState;

/// Maximum number of compact Level 1 GIF/sticker preview entries retained in memory.
pub const MAX_GIF_COMPACT_COUNT: usize = 400;
/// In-memory budget for compact Level 1 previews (compressed bytes + first frame, 64 MiB).
pub const MAX_GIF_COMPACT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of fully decoded Level 2 animated GIF previews retained in memory.
pub const MAX_GIF_ANIMATED_COUNT: usize = 24;
/// In-memory budget for fully decoded Level 2 animated GIF previews (64 MiB).
pub const MAX_GIF_ANIMATED_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of decoded user avatars retained in memory.
pub const MAX_AVATAR_IMAGE_COUNT: usize = 128;
/// In-memory budget for decoded user avatars (32 MiB).
pub const MAX_AVATAR_IMAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
struct AccessTick(AtomicU64);

impl AccessTick {
    fn new(value: u64) -> Self {
        Self(AtomicU64::new(value))
    }

    fn load(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn store(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }

    fn fetch_next(&self) -> u64 {
        let mut prev = self.0.load(Ordering::Relaxed);
        loop {
            let next = prev.saturating_add(1);
            match self
                .0
                .compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }
}

impl Clone for AccessTick {
    fn clone(&self) -> Self {
        Self::new(self.load())
    }
}

#[derive(Clone, Debug)]
struct CompactPreviewEntry {
    compressed_bytes: Arc<Vec<u8>>,
    first_frame: Arc<DecodedRgba>,
    is_animated: bool,
    last_access: AccessTick,
}

impl CompactPreviewEntry {
    fn approx_bytes(&self) -> usize {
        self.compressed_bytes
            .len()
            .saturating_add(self.first_frame.approx_bytes())
    }
}

#[derive(Clone, Debug)]
enum TransientPreviewStatus {
    Loading,
    Failed(String),
}

/// Two-level bounded in-memory LRU cache for GIF and sticker picker previews.
///
/// - **Level 1 (`compact`)**: holds compressed source bytes + decoded first frame for up to
///   [`MAX_GIF_COMPACT_COUNT`] entries / [`MAX_GIF_COMPACT_BYTES`] bytes.
/// - **Level 2 (`animated`)**: holds fully decoded animation frames for up to
///   [`MAX_GIF_ANIMATED_COUNT`] entries / [`MAX_GIF_ANIMATED_BYTES`] bytes.
///
/// Evicting an entry from Level 2 keeps it in Level 1 so the UI smoothly degrades to
/// [`GifPreviewState::ReadyStatic`] without flashing a loading placeholder and can promote it
/// back to [`GifPreviewState::ReadyAnimated`] from compressed bytes without a network request.
#[derive(Clone, Debug)]
pub struct GifPreviewCache {
    compact: HashMap<String, CompactPreviewEntry>,
    compact_bytes: usize,
    animated: HashMap<String, (Arc<DecodedRgba>, AccessTick)>,
    animated_bytes: usize,
    transient: HashMap<String, (TransientPreviewStatus, u64)>,
    clock: AccessTick,
    max_compact_count: usize,
    max_compact_bytes: usize,
    max_animated_count: usize,
    max_animated_bytes: usize,
}

impl Default for GifPreviewCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GifPreviewCache {
    /// Creates a cache with default production bounds.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(
            MAX_GIF_COMPACT_COUNT,
            MAX_GIF_COMPACT_BYTES,
            MAX_GIF_ANIMATED_COUNT,
            MAX_GIF_ANIMATED_BYTES,
        )
    }

    /// Creates a cache with explicit Level 1 and Level 2 limits.
    #[must_use]
    pub fn with_limits(
        max_compact_count: usize,
        max_compact_bytes: usize,
        max_animated_count: usize,
        max_animated_bytes: usize,
    ) -> Self {
        Self {
            compact: HashMap::new(),
            compact_bytes: 0,
            animated: HashMap::new(),
            animated_bytes: 0,
            transient: HashMap::new(),
            clock: AccessTick::new(0),
            max_compact_count,
            max_compact_bytes,
            max_animated_count,
            max_animated_bytes,
        }
    }

    /// Updates the Level 1 and Level 2 byte budgets.
    pub fn set_byte_limits(&mut self, max_compact_bytes: usize, max_animated_bytes: usize) {
        self.max_compact_bytes = max_compact_bytes;
        self.max_animated_bytes = max_animated_bytes;
    }

    /// Evicts all Level 2 animated frames while retaining Level 1 compact previews.
    pub fn clear_animated(&mut self) {
        self.animated.clear();
        self.animated_bytes = 0;
    }

    fn next_tick(&self) -> u64 {
        self.clock.fetch_next()
    }

    fn insert_transient(&mut self, key: String, status: TransientPreviewStatus) {
        let tick = self.next_tick();
        self.transient.insert(key.clone(), (status, tick));
        while self.transient.len() > self.max_compact_count {
            let oldest = self
                .transient
                .iter()
                .filter(|(k, _)| k.as_str() != key.as_str())
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone());
            let Some(evict_key) = oldest else {
                break;
            };
            self.transient.remove(&evict_key);
        }
    }

    /// Marks `key` as `Loading` unless it already has a ready compact or animated entry.
    pub fn set_loading(&mut self, key: String) {
        if self.animated.contains_key(&key) || self.compact.contains_key(&key) {
            return;
        }
        self.insert_transient(key, TransientPreviewStatus::Loading);
    }

    /// Marks `key` as `Failed` unless it already has a ready compact or animated entry.
    pub fn set_failed(&mut self, key: String, message: String) {
        if self.animated.contains_key(&key) || self.compact.contains_key(&key) {
            return;
        }
        self.insert_transient(key, TransientPreviewStatus::Failed(message));
    }

    /// Inserts or updates a Level 1 compact preview entry (compressed bytes + first frame).
    ///
    /// Clears any transient `Loading`/`Failed` state for `key`.
    pub fn insert_compact(
        &mut self,
        key: String,
        compressed_bytes: Arc<Vec<u8>>,
        first_frame: Arc<DecodedRgba>,
        is_animated: bool,
    ) {
        self.transient.remove(&key);
        let entry_bytes = compressed_bytes
            .len()
            .saturating_add(first_frame.approx_bytes());
        if entry_bytes > self.max_compact_bytes {
            self.insert_transient(
                key,
                TransientPreviewStatus::Failed("GIF preview exceeds memory budget".to_string()),
            );
            return;
        }

        if let Some(prev) = self.compact.remove(&key) {
            self.compact_bytes = self.compact_bytes.saturating_sub(prev.approx_bytes());
        }

        let tick = self.next_tick();
        self.compact.insert(
            key.clone(),
            CompactPreviewEntry {
                compressed_bytes,
                first_frame,
                is_animated,
                last_access: AccessTick::new(tick),
            },
        );
        self.compact_bytes = self.compact_bytes.saturating_add(entry_bytes);

        while self.compact.len() > self.max_compact_count
            || self.compact_bytes > self.max_compact_bytes
        {
            let oldest = self
                .compact
                .iter()
                .filter(|(k, _)| k.as_str() != key.as_str())
                .min_by_key(|(_, entry)| entry.last_access.load())
                .map(|(k, _)| k.clone());
            let Some(evict_key) = oldest else {
                break;
            };
            if let Some(removed) = self.compact.remove(&evict_key) {
                self.compact_bytes = self.compact_bytes.saturating_sub(removed.approx_bytes());
            }
        }
    }

    /// Inserts or updates a Level 2 fully decoded animated entry.
    ///
    /// If the decoded animation exceeds `max_animated_bytes`, Level 1 (if present) is left
    /// intact so the static first frame continues rendering.
    pub fn insert_animated(&mut self, key: String, decoded: Arc<DecodedRgba>) {
        let size = decoded.approx_bytes();
        if size > self.max_animated_bytes {
            if !self.compact.contains_key(&key) {
                self.insert_transient(
                    key,
                    TransientPreviewStatus::Failed("GIF preview exceeds memory budget".to_string()),
                );
            }
            return;
        }

        self.transient.remove(&key);
        if let Some((prev, _)) = self.animated.remove(&key) {
            self.animated_bytes = self.animated_bytes.saturating_sub(prev.approx_bytes());
        }

        let tick = self.next_tick();
        if let Some(compact_entry) = self.compact.get(&key) {
            compact_entry.last_access.store(tick);
        }
        self.animated
            .insert(key.clone(), (decoded, AccessTick::new(tick)));
        self.animated_bytes = self.animated_bytes.saturating_add(size);

        while self.animated.len() > self.max_animated_count
            || self.animated_bytes > self.max_animated_bytes
        {
            let oldest = self
                .animated
                .iter()
                .filter(|(k, _)| k.as_str() != key.as_str())
                .min_by_key(|(_, (_, t))| t.load())
                .map(|(k, _)| k.clone());
            let Some(evict_key) = oldest else {
                break;
            };
            if let Some((removed, _)) = self.animated.remove(&evict_key) {
                self.animated_bytes = self.animated_bytes.saturating_sub(removed.approx_bytes());
            }
        }
    }

    /// Returns the Level 1 compressed bytes for `key`, if cached.
    #[must_use]
    pub fn get_compressed(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.compact.get(key).map(|entry| {
            entry.last_access.store(self.next_tick());
            Arc::clone(&entry.compressed_bytes)
        })
    }

    /// Returns the current [`GifPreviewState`] for `key`.
    #[must_use]
    pub fn state(&self, key: &str) -> GifPreviewState {
        if let Some((decoded, last_access)) = self.animated.get(key) {
            let tick = self.next_tick();
            last_access.store(tick);
            if let Some(entry) = self.compact.get(key) {
                entry.last_access.store(tick);
            }
            return GifPreviewState::ReadyAnimated(Arc::clone(decoded));
        }
        if let Some(entry) = self.compact.get(key) {
            entry.last_access.store(self.next_tick());
            return GifPreviewState::ReadyStatic {
                first_frame: Arc::clone(&entry.first_frame),
                is_animated: entry.is_animated,
            };
        }
        if let Some((status, _)) = self.transient.get(key) {
            return match status {
                TransientPreviewStatus::Loading => GifPreviewState::Loading,
                TransientPreviewStatus::Failed(msg) => GifPreviewState::Failed(msg.clone()),
            };
        }
        GifPreviewState::Idle
    }

    /// Builds a snapshot map of all tracked preview states.
    #[must_use]
    pub fn snapshot_map(&self) -> HashMap<String, GifPreviewState> {
        let mut out = HashMap::with_capacity(
            self.compact
                .len()
                .saturating_add(self.transient.len())
                .max(self.animated.len()),
        );
        for (k, (status, _)) in &self.transient {
            let st = match status {
                TransientPreviewStatus::Loading => GifPreviewState::Loading,
                TransientPreviewStatus::Failed(msg) => GifPreviewState::Failed(msg.clone()),
            };
            out.insert(k.clone(), st);
        }
        for (k, entry) in &self.compact {
            out.insert(
                k.clone(),
                GifPreviewState::ReadyStatic {
                    first_frame: Arc::clone(&entry.first_frame),
                    is_animated: entry.is_animated,
                },
            );
        }
        for (k, (decoded, _)) in &self.animated {
            out.insert(
                k.clone(),
                GifPreviewState::ReadyAnimated(Arc::clone(decoded)),
            );
        }
        out
    }

    /// Clears all levels and transient states.
    pub fn clear(&mut self) {
        self.compact.clear();
        self.compact_bytes = 0;
        self.animated.clear();
        self.animated_bytes = 0;
        self.transient.clear();
    }

    /// Returns the number of entries in Level 1 (compact).
    #[must_use]
    pub fn compact_len(&self) -> usize {
        self.compact.len()
    }

    /// Returns the number of entries in Level 2 (animated).
    #[must_use]
    pub fn animated_len(&self) -> usize {
        self.animated.len()
    }

    /// Returns the total number of distinct keys currently tracked across all levels.
    #[must_use]
    pub fn len(&self) -> usize {
        let mut keys: HashSet<&str> =
            HashSet::with_capacity(self.compact.len() + self.transient.len());
        keys.extend(self.compact.keys().map(String::as_str));
        keys.extend(self.animated.keys().map(String::as_str));
        keys.extend(self.transient.keys().map(String::as_str));
        keys.len()
    }

    /// Returns `true` when no preview entries are tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.compact.is_empty() && self.animated.is_empty() && self.transient.is_empty()
    }
}

/// Bounded in-memory LRU cache for decoded user avatars (≤ 128 entries and ≤ 32 MiB).
#[derive(Clone, Debug)]
pub struct AvatarImageCache {
    entries: HashMap<(Uuid, String), (Arc<DecodedRgba>, u64)>,
    total_bytes: usize,
    clock: u64,
    max_count: usize,
    max_bytes: usize,
}

impl Default for AvatarImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AvatarImageCache {
    /// Creates an empty avatar cache with default bounds.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(MAX_AVATAR_IMAGE_COUNT, MAX_AVATAR_IMAGE_BYTES)
    }

    /// Creates an empty avatar cache with explicit count and byte budgets.
    #[must_use]
    pub fn with_limits(max_count: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            clock: 0,
            max_count,
            max_bytes,
        }
    }

    /// Updates the byte budget for decoded avatars.
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    /// Evicts all cached avatars whose user id is not in `pinned_user_ids`.
    pub fn trim_unpinned(&mut self, pinned_user_ids: &HashSet<Uuid>) {
        self.entries
            .retain(|(user_id, _), _| pinned_user_ids.contains(user_id));
        self.total_bytes = self.entries.values().fold(0usize, |acc, (img, _)| {
            acc.saturating_add(img.approx_bytes())
        });
    }

    /// Inserts or refreshes a decoded avatar for `(user_id, avatar_hash)`.
    pub fn insert(&mut self, user_id: Uuid, avatar_hash: String, image: Arc<DecodedRgba>) {
        let size = image.approx_bytes();
        if size > self.max_bytes {
            return;
        }
        let key = (user_id, avatar_hash);
        if let Some((prev, _)) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes());
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(key.clone(), (image, self.clock));
        self.total_bytes = self.total_bytes.saturating_add(size);

        while self.entries.len() > self.max_count || self.total_bytes > self.max_bytes {
            let oldest = self
                .entries
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, (_, tick))| *tick)
                .map(|(k, _)| k.clone());
            let Some(evict_key) = oldest else {
                break;
            };
            if let Some((removed, _)) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes());
            }
        }
    }

    /// Returns `true` if `(user_id, avatar_hash)` is currently cached.
    #[must_use]
    pub fn contains(&self, user_id: Uuid, avatar_hash: &str) -> bool {
        self.entries
            .contains_key(&(user_id, avatar_hash.to_string()))
    }

    /// Returns a cloned map suitable for [`crate::ui_contract::AppStateSnapshot`].
    #[must_use]
    pub fn snapshot_map(&self) -> HashMap<(Uuid, String), Arc<DecodedRgba>> {
        self.entries
            .iter()
            .map(|(k, (img, _))| (k.clone(), Arc::clone(img)))
            .collect()
    }

    /// Clears all cached avatars.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    /// Returns the number of cached avatars.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no avatars are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Validates that an `avatar_hash` consists solely of ASCII hexadecimal characters
/// (excluding path traversal characters such as `/`, `\`, or `..`).
#[must_use]
pub fn is_valid_avatar_hash(hash: &str) -> bool {
    !hash.is_empty() && hash.len() <= 128 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Normalizes a GIF URL for duplicate comparison: trims whitespace, returns `None` if empty,
/// and lowercases scheme + authority when `://` is present.
#[must_use]
pub fn normalize_gif_url_key(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, suffix) = rest.split_at(auth_end);
        Some(format!(
            "{}://{}{}",
            scheme.to_ascii_lowercase(),
            authority.to_ascii_lowercase(),
            suffix
        ))
    } else {
        Some(trimmed.to_string())
    }
}

/// Deduplicates favorite GIF entries while preserving order (newest first).
///
/// Drops any subsequent entry that shares a `gif_key`, `attachment_id` (`Some`),
/// non-empty `content_sha256`, or normalized `gif_url` with an earlier entry.
#[must_use]
pub fn dedup_favorite_gifs(items: Vec<FavoriteGifDto>) -> Vec<FavoriteGifDto> {
    let mut seen_keys: HashSet<String> = HashSet::with_capacity(items.len());
    let mut seen_attachments: HashSet<Uuid> = HashSet::new();
    let mut seen_hashes: HashSet<String> = HashSet::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(items.len());

    for item in items {
        let sha_key = item
            .content_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let url_key = normalize_gif_url_key(&item.gif_url);

        let is_dup = seen_keys.contains(&item.gif_key)
            || item
                .attachment_id
                .is_some_and(|id| seen_attachments.contains(&id))
            || sha_key.as_deref().is_some_and(|h| seen_hashes.contains(h))
            || url_key.as_deref().is_some_and(|u| seen_urls.contains(u));

        if is_dup {
            continue;
        }

        seen_keys.insert(item.gif_key.clone());
        if let Some(att_id) = item.attachment_id {
            seen_attachments.insert(att_id);
        }
        if let Some(sha) = sha_key {
            seen_hashes.insert(sha);
        }
        if let Some(url) = url_key {
            seen_urls.insert(url);
        }
        out.push(item);
    }

    out
}

/// Finds an existing favorite GIF's canonical `gif_key` matching by `gif_key`,
/// `attachment_id` (`Some`), or normalized `gif_url`.
#[must_use]
pub fn find_matching_favorite_key(
    favorites: &[FavoriteGifDto],
    gif_key: &str,
    attachment_id: Option<Uuid>,
    gif_url: &str,
) -> Option<String> {
    let target_url = normalize_gif_url_key(gif_url);
    favorites
        .iter()
        .find(|fav| {
            fav.gif_key == gif_key
                || (attachment_id.is_some() && fav.attachment_id == attachment_id)
                || (target_url.is_some() && normalize_gif_url_key(&fav.gif_url) == target_url)
        })
        .map(|fav| fav.gif_key.clone())
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use rudis_media::DecodedFrame;

    use super::*;
    use crate::ui_contract::ClientSettingsView;

    fn make_frame_rgba(byte_len: usize) -> Arc<DecodedRgba> {
        Arc::new(DecodedRgba {
            w: 1,
            h: 1,
            has_alpha: true,
            rgba: vec![0u8; byte_len],
            frames: Vec::new(),
        })
    }

    fn make_animated_rgba(frame_bytes: usize) -> Arc<DecodedRgba> {
        Arc::new(DecodedRgba {
            w: 1,
            h: 1,
            has_alpha: true,
            rgba: vec![0u8; frame_bytes],
            frames: vec![
                DecodedFrame {
                    rgba: vec![1u8; frame_bytes],
                    delay_ms: 50,
                },
                DecodedFrame {
                    rgba: vec![2u8; frame_bytes],
                    delay_ms: 50,
                },
            ],
        })
    }

    fn make_favorite(
        gif_key: &str,
        attachment_id: Option<Uuid>,
        gif_url: &str,
        content_sha256: Option<&str>,
    ) -> FavoriteGifDto {
        FavoriteGifDto {
            gif_key: gif_key.to_string(),
            title: format!("Title {gif_key}"),
            attachment_id,
            gif_url: gif_url.to_string(),
            preview_url: gif_url.to_string(),
            width: 100,
            height: 100,
            content_sha256: content_sha256.map(ToString::to_string),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn gif_preview_cache_two_level_eviction_and_promotion() {
        let mut cache = GifPreviewCache::new();
        assert!(cache.is_empty());

        for i in 0..30 {
            let key = format!("gif:{i}");
            let compressed = Arc::new(vec![i as u8; 64]);
            let first_frame = make_frame_rgba(16);
            let animated = make_animated_rgba(16);

            cache.set_loading(key.clone());
            assert_eq!(cache.state(&key), GifPreviewState::Loading);

            cache.insert_compact(key.clone(), compressed, first_frame, true);
            assert!(matches!(
                cache.state(&key),
                GifPreviewState::ReadyStatic {
                    is_animated: true,
                    ..
                }
            ));

            cache.insert_animated(key.clone(), animated);
            assert!(cache.state(&key).is_animated_ready());
        }

        // Level 2 capped at 24; Level 1 retains all 30 entries.
        assert_eq!(cache.animated_len(), MAX_GIF_ANIMATED_COUNT);
        assert_eq!(cache.compact_len(), 30);

        // Oldest 6 entries (0..6) evicted from Level 2, remain ReadyStatic in Level 1.
        for i in 0..6 {
            let key = format!("gif:{i}");
            let st = cache.state(&key);
            assert!(
                matches!(
                    st,
                    GifPreviewState::ReadyStatic {
                        is_animated: true,
                        ..
                    }
                ),
                "expected {key} to degrade to ReadyStatic, got {st:?}"
            );
            assert!(st.is_ready());
            assert!(!st.is_animated_ready());
            assert!(st.decoded().is_some());

            // Compressed bytes remain available for zero-network promotion.
            let compressed = cache
                .get_compressed(&key)
                .expect("evicted animated entry must retain Level 1 compressed bytes");
            assert_eq!(compressed.as_slice(), &[i as u8; 64]);
        }

        // Newer 24 entries (6..30) remain ReadyAnimated.
        for i in 6..30 {
            let key = format!("gif:{i}");
            let st = cache.state(&key);
            assert!(st.is_animated_ready(), "expected {key} ReadyAnimated");
            assert!(st.is_ready());
            assert!(st.decoded().is_some());
        }

        // Promote gif:0 back to ReadyAnimated using compressed bytes -> evicts gif:6 to ReadyStatic.
        assert!(cache.get_compressed("gif:0").is_some());
        cache.insert_animated("gif:0".to_string(), make_animated_rgba(16));
        assert!(cache.state("gif:0").is_animated_ready());
        assert!(matches!(
            cache.state("gif:6"),
            GifPreviewState::ReadyStatic {
                is_animated: true,
                ..
            }
        ));
        assert_eq!(cache.animated_len(), MAX_GIF_ANIMATED_COUNT);

        let snap = cache.snapshot_map();
        assert_eq!(snap.len(), 30);
        assert!(
            snap.get("gif:0")
                .is_some_and(GifPreviewState::is_animated_ready)
        );
        assert!(matches!(
            snap.get("gif:6"),
            Some(GifPreviewState::ReadyStatic {
                is_animated: true,
                ..
            })
        ));
    }

    #[test]
    fn dedup_favorite_gifs_collapses_key_attachment_sha_and_url_duplicates() {
        let shared_att = Uuid::new_v4();
        let other_att = Uuid::new_v4();

        let items = vec![
            // Primary entry 1: has key, attachment, sha, url
            make_favorite(
                "klipy:1",
                Some(shared_att),
                "HTTPS://Media.Klipy.COM/gifs/One.gif",
                Some("abc123def456"),
            ),
            // Duplicate by gif_key
            make_favorite("klipy:1", None, "https://other.example/x.gif", None),
            // Duplicate by attachment_id (different gif_key)
            make_favorite(
                &format!("att:{shared_att}"),
                Some(shared_att),
                "https://other.example/y.gif",
                None,
            ),
            // Duplicate by content_sha256 (different gif_key: att:uuid vs klipy:1, case-insensitive)
            make_favorite(
                &format!("att:{other_att}"),
                Some(other_att),
                "https://other.example/z.gif",
                Some("  ABC123DEF456 "),
            ),
            // Duplicate by normalized gif_url (scheme + host case + whitespace)
            make_favorite(
                "klipy:99",
                None,
                "  https://media.klipy.com/gifs/One.gif  ",
                None,
            ),
            // Distinct entry 2
            make_favorite(
                "klipy:2",
                None,
                "https://media.klipy.com/gifs/Two.gif",
                Some("999888777"),
            ),
        ];

        let deduped = dedup_favorite_gifs(items);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].gif_key, "klipy:1");
        assert_eq!(deduped[1].gif_key, "klipy:2");
    }

    #[test]
    fn client_settings_show_gif_metadata_defaults_false_and_parses_true() {
        let mut value = serde_json::to_value(ClientSettingsView::default()).expect("serialize");
        let obj = value.as_object_mut().expect("json object");
        obj.remove("show_gif_metadata");

        let parsed_default: ClientSettingsView =
            serde_json::from_value(value.clone()).expect("deserialize without show_gif_metadata");
        assert!(!parsed_default.show_gif_metadata);

        value.as_object_mut().expect("json object").insert(
            "show_gif_metadata".to_string(),
            serde_json::Value::Bool(true),
        );
        let parsed_true: ClientSettingsView =
            serde_json::from_value(value).expect("deserialize with show_gif_metadata=true");
        assert!(parsed_true.show_gif_metadata);
    }

    #[test]
    fn avatar_hash_validation_rejects_path_traversal() {
        assert!(is_valid_avatar_hash("deadbeef0123456789ABCDEF"));
        assert!(!is_valid_avatar_hash(""));
        assert!(!is_valid_avatar_hash("../etc/passwd"));
        assert!(!is_valid_avatar_hash("abc/def"));
        assert!(!is_valid_avatar_hash("abc\\def"));
        assert!(!is_valid_avatar_hash("not-hex!"));
    }

    #[test]
    fn gif_preview_cache_lru_updates_on_get_compressed_and_state() {
        // Level 1 LRU: reading `a` via `get_compressed` keeps `a` alive and evicts `b`.
        let mut cache = GifPreviewCache::new();
        cache.max_compact_count = 2;
        cache.insert_compact(
            "a".to_string(),
            Arc::new(vec![1; 16]),
            make_frame_rgba(8),
            true,
        );
        cache.insert_compact(
            "b".to_string(),
            Arc::new(vec![2; 16]),
            make_frame_rgba(8),
            true,
        );

        assert!(cache.get_compressed("a").is_some());

        cache.insert_compact(
            "c".to_string(),
            Arc::new(vec![3; 16]),
            make_frame_rgba(8),
            true,
        );
        assert!(
            cache.get_compressed("a").is_some(),
            "`a` must survive LRU eviction"
        );
        assert!(cache.get_compressed("c").is_some(), "`c` must be cached");
        assert!(
            cache.get_compressed("b").is_none(),
            "`b` must be evicted as LRU"
        );
        assert_eq!(cache.state("b"), GifPreviewState::Idle);

        // Level 2 LRU: reading `a` via `state` keeps `a` animated and degrades `b` to static.
        let mut anim_cache = GifPreviewCache::new();
        anim_cache.max_animated_count = 2;
        for key in ["a", "b", "c"] {
            anim_cache.insert_compact(
                key.to_string(),
                Arc::new(vec![0; 16]),
                make_frame_rgba(8),
                true,
            );
        }
        anim_cache.insert_animated("a".to_string(), make_animated_rgba(8));
        anim_cache.insert_animated("b".to_string(), make_animated_rgba(8));

        assert!(anim_cache.state("a").is_animated_ready());

        anim_cache.insert_animated("c".to_string(), make_animated_rgba(8));
        assert!(
            anim_cache.state("a").is_animated_ready(),
            "`a` must stay animated"
        );
        assert!(
            anim_cache.state("c").is_animated_ready(),
            "`c` must be animated"
        );
        assert!(
            matches!(
                anim_cache.state("b"),
                GifPreviewState::ReadyStatic {
                    is_animated: true,
                    ..
                }
            ),
            "`b` must be evicted from Level 2 to ReadyStatic"
        );
    }
}
