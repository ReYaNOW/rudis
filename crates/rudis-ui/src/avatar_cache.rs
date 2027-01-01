//! Shared GPU texture cache and circular renderer for user avatars.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rudis_core::ui_contract::{AppStateSnapshot, ChatSummaryView, CoreCommand};
use rudis_draw::{DrawList, Rect, TextureId};
use rudis_media::DecodedRgba;
use rudis_proto::ChatKind;
use rudis_text::{IconRasterizer, TextSystem};
use uuid::Uuid;

use crate::sidebar::draw_avatar;
use crate::widgets::snap_rect;

/// Texture ID base for user avatars (disjoint from chat feed `0x4000_0000`,
/// call video `0x5000_0000`, and GIF picker `0x6000_0000`).
const AVATAR_TEX_BASE: u32 = 0x7000_0000;

/// Cooldown before retrying an avatar fetch that has not produced a texture yet.
const DEFAULT_AVATAR_RETRY_COOLDOWN: Duration = Duration::from_secs(15);

/// Shared per-frame drawing handles including the avatar texture cache.
pub struct RenderCtx<'a> {
    pub list: &'a mut DrawList,
    pub ts: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub avatars: &'a mut AvatarTextureCache,
}

/// Target identity and layout parameters for [`draw_user_avatar`].
pub struct UserAvatarSpec<'a> {
    pub rect: Rect,
    pub display_name: &'a str,
    pub user_id: Uuid,
    pub avatar_hash: Option<&'a str>,
    pub is_group: bool,
    pub scale: f32,
}

/// GPU texture pool and request deduplicator for user avatars.
#[derive(Debug)]
pub struct AvatarTextureCache {
    textures: HashMap<(Uuid, String), TextureId>,
    requested: HashMap<(Uuid, String), Instant>,
    retry_cooldown: Duration,
    pending_frees: Vec<TextureId>,
    pending_commands: Vec<CoreCommand>,
    next_id: u32,
}

impl Default for AvatarTextureCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AvatarTextureCache {
    /// Creates an empty avatar texture cache.
    #[must_use]
    pub fn new() -> Self {
        Self::with_retry_cooldown(DEFAULT_AVATAR_RETRY_COOLDOWN)
    }

    /// Creates an empty avatar texture cache with a custom retry cooldown.
    #[must_use]
    pub fn with_retry_cooldown(retry_cooldown: Duration) -> Self {
        Self {
            textures: HashMap::new(),
            requested: HashMap::new(),
            retry_cooldown,
            pending_frees: Vec::new(),
            pending_commands: Vec::new(),
            next_id: AVATAR_TEX_BASE,
        }
    }

    /// Emits `DrawCmd::FreeTexture` for any reclaimed avatar textures.
    pub fn flush_pending_frees(&mut self, list: &mut DrawList) {
        for tid in self.pending_frees.drain(..) {
            list.free_texture(tid);
        }
    }

    /// Reclaims GL textures whose `(user_id, avatar_hash)` is no longer cached in
    /// `snapshot.avatar_images`.
    pub fn prune_unused(&mut self, snapshot: &AppStateSnapshot) {
        let mut evicted_keys = Vec::new();
        self.textures.retain(|key, tid| {
            if snapshot.avatar_images.contains_key(key) {
                true
            } else {
                self.pending_frees.push(*tid);
                evicted_keys.push(key.clone());
                false
            }
        });
        for key in evicted_keys {
            self.requested.remove(&key);
        }
    }

    /// Reclaims GL textures whose `user_id` is not in `pinned_user_ids`
    /// (used under critical memory pressure).
    pub fn prune_unpinned(&mut self, pinned_user_ids: &HashSet<Uuid>) {
        let mut evicted_keys = Vec::new();
        self.textures.retain(|key, tid| {
            if pinned_user_ids.contains(&key.0) {
                true
            } else {
                self.pending_frees.push(*tid);
                evicted_keys.push(key.clone());
                false
            }
        });
        for key in evicted_keys {
            self.requested.remove(&key);
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.textures.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.textures.is_empty()
    }

    #[must_use]
    pub fn pending_free_count(&self) -> usize {
        self.pending_frees.len()
    }

    /// Clears session-bound avatar state and queues all uploaded textures for GPU
    /// reclamation on the next frame.
    pub fn reset_session(&mut self) {
        for (_, tid) in self.textures.drain() {
            self.pending_frees.push(tid);
        }
        self.requested.clear();
        self.pending_commands.clear();
    }

    /// Drops tracked GPU texture handles without emitting GL `FreeTexture`
    /// commands (for EGL/GL context loss where handles are already gone),
    /// preserving `requested` deduplication state and `pending_commands`.
    pub fn reset_gpu(&mut self) {
        self.textures.clear();
        self.pending_frees.clear();
    }

    /// Removes pending/failed request markers for avatars that do not yet have
    /// an uploaded GPU texture, allowing an immediate retry.
    pub fn clear_failed_requests(&mut self) {
        self.requested
            .retain(|key, _| self.textures.contains_key(key));
    }

    fn mark_request_if_needed(&mut self, key: (Uuid, String), now: Instant) -> bool {
        if self.textures.contains_key(&key) {
            return false;
        }
        let should_request = match self.requested.get(&key) {
            None => true,
            Some(&requested_at) => {
                now.saturating_duration_since(requested_at) >= self.retry_cooldown
            }
        };
        if should_request {
            self.requested.insert(key, now);
        }
        should_request
    }

    /// Drains queued [`CoreCommand::RequestUserAvatar`] commands emitted during rendering.
    pub fn drain_pending_commands(&mut self) -> Vec<CoreCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    fn ensure_texture(
        &mut self,
        list: &mut DrawList,
        key: (Uuid, String),
        decoded: &Arc<DecodedRgba>,
    ) -> Option<TextureId> {
        let expected_len = (decoded.w as usize)
            .checked_mul(decoded.h as usize)
            .and_then(|px| px.checked_mul(4))?;
        if decoded.w == 0 || decoded.h == 0 || decoded.rgba.len() != expected_len {
            return None;
        }
        if let Some(&tid) = self.textures.get(&key) {
            return Some(tid);
        }
        let tid = TextureId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        list.upload_texture(tid, decoded.w, decoded.h, &decoded.rgba);
        self.textures.insert(key, tid);
        Some(tid)
    }
}

/// Resolves the latest non-empty `avatar_hash` for `user_id` across `me`, the
/// given chat's members, the user directory, and any other loaded chat members.
#[must_use]
pub fn resolve_user_avatar_hash(
    snapshot: &AppStateSnapshot,
    chat_id: Option<Uuid>,
    user_id: Uuid,
) -> Option<&str> {
    if let Some(me) = snapshot.me.as_ref()
        && me.id == user_id
    {
        return non_empty_hash(me.avatar_hash.as_deref());
    }
    if let Some(cid) = chat_id
        && let Some(members) = snapshot.chat_members.get(&cid)
        && let Some(m) = members.iter().find(|m| m.user_id == user_id)
        && let Some(h) = non_empty_hash(m.avatar_hash.as_deref())
    {
        return Some(h);
    }
    if let Some(u) = snapshot.directory_users.iter().find(|u| u.id == user_id)
        && let Some(h) = non_empty_hash(u.avatar_hash.as_deref())
    {
        return Some(h);
    }
    for members in snapshot.chat_members.values() {
        if let Some(m) = members.iter().find(|m| m.user_id == user_id)
            && let Some(h) = non_empty_hash(m.avatar_hash.as_deref())
        {
            return Some(h);
        }
    }
    None
}

/// Resolves the peer `(user_id, avatar_hash)` for a DM chat summary.
/// Falls back to `(chat.id, None)` for groups or if the peer is unknown.
#[must_use]
pub fn resolve_dm_peer_avatar<'a>(
    snapshot: &'a AppStateSnapshot,
    chat: &ChatSummaryView,
) -> (Uuid, Option<&'a str>) {
    if chat.kind != ChatKind::Dm {
        return (chat.id, None);
    }
    let me_id = snapshot.me.as_ref().map(|u| u.id);
    let peer_id = chat.peer_user_id.or_else(|| {
        snapshot
            .chat_members
            .get(&chat.id)
            .and_then(|members| members.iter().find(|m| Some(m.user_id) != me_id))
            .map(|m| m.user_id)
    });
    match peer_id {
        Some(uid) => (uid, resolve_user_avatar_hash(snapshot, Some(chat.id), uid)),
        None => (chat.id, None),
    }
}

/// Draws a circular user avatar texture when available, otherwise falls back to
/// initials and queues [`CoreCommand::RequestUserAvatar`] once per `(user_id, hash)`.
pub fn draw_user_avatar(
    list: &mut DrawList,
    ts: &mut TextSystem,
    avatars: &mut AvatarTextureCache,
    snapshot: &AppStateSnapshot,
    spec: UserAvatarSpec<'_>,
) {
    let r = snap_rect(spec.rect, spec.scale);
    if !spec.is_group
        && let Some(hash) = non_empty_hash(spec.avatar_hash)
    {
        let key = (spec.user_id, hash.to_owned());
        if let Some(decoded) = snapshot.avatar_images.get(&key)
            && let Some(tid) = avatars.ensure_texture(list, key.clone(), decoded)
        {
            list.image(r, tid, [0.0, 0.0, 1.0, 1.0], r.w * 0.5, 1.0);
            return;
        }
        draw_avatar(
            list,
            ts,
            r,
            spec.display_name,
            spec.user_id,
            false,
            spec.scale,
        );
        if avatars.mark_request_if_needed(key, Instant::now()) {
            avatars
                .pending_commands
                .push(CoreCommand::RequestUserAvatar {
                    user_id: spec.user_id,
                    avatar_hash: hash.to_owned(),
                });
        }
        return;
    }

    draw_avatar(
        list,
        ts,
        r,
        spec.display_name,
        spec.user_id,
        spec.is_group,
        spec.scale,
    );
}

fn non_empty_hash(hash: Option<&str>) -> Option<&str> {
    hash.map(str::trim).filter(|h| !h.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_cooldown_allows_re_request_after_expiry() {
        let mut cache = AvatarTextureCache::with_retry_cooldown(Duration::from_secs(15));
        let key = (Uuid::from_u128(1), "hash_a".to_string());
        let t0 = Instant::now();

        assert!(cache.mark_request_if_needed(key.clone(), t0));
        assert!(!cache.mark_request_if_needed(key.clone(), t0 + Duration::from_secs(5)));
        assert!(!cache.mark_request_if_needed(key.clone(), t0 + Duration::from_secs(14)));
        assert!(cache.mark_request_if_needed(key.clone(), t0 + Duration::from_secs(15)));
        assert!(!cache.mark_request_if_needed(key, t0 + Duration::from_secs(20)));
    }

    #[test]
    fn clear_failed_requests_drops_unloaded_and_keeps_loaded() {
        let mut cache = AvatarTextureCache::new();
        let failed_key = (Uuid::from_u128(1), "missing".to_string());
        let loaded_key = (Uuid::from_u128(2), "loaded".to_string());
        let t0 = Instant::now();

        assert!(cache.mark_request_if_needed(failed_key.clone(), t0));
        assert!(cache.mark_request_if_needed(loaded_key.clone(), t0));
        cache
            .textures
            .insert(loaded_key.clone(), TextureId(AVATAR_TEX_BASE));

        cache.clear_failed_requests();

        assert!(
            !cache.requested.contains_key(&failed_key),
            "failed request without texture must be cleared"
        );
        assert!(
            cache.requested.contains_key(&loaded_key),
            "loaded avatar entry must remain"
        );
        assert!(
            cache.mark_request_if_needed(failed_key, t0 + Duration::from_secs(1)),
            "cleared failed key must be requestable immediately"
        );
    }

    #[test]
    fn test_avatar_cache_reset_gpu_clears_textures_and_pending_frees_keeps_requested() {
        let mut cache = AvatarTextureCache::new();
        let uid1 = Uuid::from_u128(10);
        let uid2 = Uuid::from_u128(20);
        let key1 = (uid1, "hash_1".to_string());
        let key2 = (uid2, "hash_2".to_string());
        let decoded = Arc::new(DecodedRgba {
            w: 2,
            h: 2,
            has_alpha: true,
            rgba: vec![255u8; 16],
            frames: Vec::new(),
        });

        let mut list = DrawList::new();
        list.begin(100, 100, 1.0, None);
        assert!(
            cache
                .ensure_texture(&mut list, key1.clone(), &decoded)
                .is_some()
        );
        assert!(cache.mark_request_if_needed(key2.clone(), Instant::now()));
        cache.pending_frees.push(TextureId(AVATAR_TEX_BASE + 99));
        cache.pending_commands.push(CoreCommand::RequestUserAvatar {
            user_id: uid2,
            avatar_hash: "hash_2".to_string(),
        });

        cache.reset_gpu();

        assert!(cache.textures.is_empty());
        assert!(cache.pending_frees.is_empty());
        assert!(cache.requested.contains_key(&key2));
        assert_eq!(cache.pending_commands.len(), 1);

        // No FreeTexture commands should be emitted after reset_gpu.
        list.begin(100, 100, 1.0, None);
        cache.flush_pending_frees(&mut list);
        assert!(list.cmds().is_empty());

        // Re-ensuring the same key re-uploads the texture on the new context.
        assert!(cache.ensure_texture(&mut list, key1, &decoded).is_some());
        assert!(
            list.cmds()
                .iter()
                .any(|c| matches!(c, rudis_draw::DrawCmd::UploadTexture(_)))
        );
    }
}
