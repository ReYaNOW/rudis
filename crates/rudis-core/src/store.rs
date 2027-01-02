//! Client state store, outbox deduplication, scoped attachment LRU cache, and keyring fallback.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rudis_media::{DecodedFirstFrame, DecodedRgba, MediaError};
use rudis_proto::{
    AdminOverviewDto, AdminTelemetrySummaryDto, AttachmentDto, AttachmentKind, AuthResponse,
    CallSummaryDto, ChatDto, ChatKind, ChatMemberChangeKind, ChatMemberDto, ChatMemberRole,
    FavoriteGifDto, GifCategoryDto, GifItemDto, InviteDto, LinkPreviewDto, MessageDto,
    MessagesPageResponse, ReactionDto, ServerInfoDto, ServerWsFrame, StickerItemDto, UserDto,
    UserSummaryDto,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::http_client::{HttpClient, SessionTokens};
use crate::traits::{CallPipelineTelemetry, SecretStore, StateStorage, StorageError};
use crate::ui_contract::{
    ActiveCallState, AppStateSnapshot, AttachmentLoadState, AuthPhase, CallParticipantView,
    ChatSummaryView, ClientSettingsView, ConnectionQuality, DEFAULT_ADMIN_TELEMETRY_HOURS,
    DiagnosticReportStatus, GifPreviewState, IncomingCallState, MemoryTrimLevel, OutboxItemView,
    OutboxStatus, UpdateUiState, WsConnectionState,
};
use crate::ws_sync::WsSyncEvent;

pub use crate::picker_cache::{
    AvatarImageCache, GifPreviewCache, MAX_AVATAR_IMAGE_BYTES, MAX_AVATAR_IMAGE_COUNT,
    MAX_GIF_ANIMATED_BYTES, MAX_GIF_ANIMATED_COUNT, MAX_GIF_COMPACT_BYTES, MAX_GIF_COMPACT_COUNT,
    dedup_favorite_gifs, find_matching_favorite_key, is_valid_avatar_hash, normalize_gif_url_key,
};

/// Default per-account disk budget for [`AttachmentCache`] (256 MiB).
pub const DEFAULT_ATTACHMENT_CACHE_BYTES: u64 = 256 * 1024 * 1024;
/// In-memory budget for decoded full-resolution images (128 MiB).
pub const MAX_DECODED_IMAGE_BYTES: usize = 128 * 1024 * 1024;
/// Maximum number of simultaneously cached decoded images.
pub const MAX_DECODED_IMAGE_COUNT: usize = 32;
/// Maximum number of simultaneously cached GIF picker preview states (Level 1 compact cap).
pub const MAX_GIF_PREVIEW_COUNT: usize = MAX_GIF_COMPACT_COUNT;
/// Maximum number of cached link previews retained in memory.
pub const MAX_LINK_PREVIEW_CACHE_ENTRIES: usize = 256;
/// Key under which the serialized session refresh token is stored in [`SecretStore`].
pub const SESSION_SECRET_KEY: &str = "rudis_session_v1";
/// Time-to-live for incoming typing indicators before they expire automatically.
pub const TYPING_TTL: Duration = Duration::from_secs(5);
/// Time-to-live for per-peer call RTT telemetry before it expires to `None`.
pub const PEER_TELEMETRY_TTL: Duration = Duration::from_secs(6);
/// Non-blocking banner text shown when the OS keyring/secret store is unavailable.
pub const SECRET_STORE_WARNING: &str =
    "Системное хранилище секретов недоступно — сессия не сохранится после перезапуска";
/// Non-blocking banner text shown when the OS secret store failed to decrypt stored credentials.
pub const SECRET_STORE_CORRUPTED_WARNING: &str =
    "Хранилище секретов повреждено — сохранённая сессия сброшена, войдите снова";

/// Cached per-peer call telemetry reported over WebSocket or updated optimistically by an admin.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerTelemetryEntry {
    pub rtt_ms: Option<u32>,
    pub vad_threshold_db: Option<f32>,
    pub mic_gain: Option<f32>,
    pub updated_at: Instant,
}

/// Persisted refresh session blob saved inside [`SecretStore`] (never written to [`StateStorage`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSession {
    pub server_url: String,
    pub user_id: Uuid,
    pub session_id: Uuid,
    pub refresh_token: String,
}

/// Optimistic in-memory message awaiting server acknowledgment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxEntry {
    pub client_msg_id: Uuid,
    pub chat_id: Uuid,
    pub body: String,
    pub reply_to_id: Option<Uuid>,
    pub attachment_ids: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
    pub status: OutboxStatus,
}

impl OutboxEntry {
    /// Creates a new `Sending` outbox entry.
    #[must_use]
    pub fn new(
        client_msg_id: Uuid,
        chat_id: Uuid,
        body: String,
        reply_to_id: Option<Uuid>,
        attachment_ids: Vec<Uuid>,
    ) -> Self {
        Self {
            client_msg_id,
            chat_id,
            body,
            reply_to_id,
            attachment_ids,
            created_at: Utc::now(),
            status: OutboxStatus::Sending,
        }
    }

    /// Returns `true` if this entry failed with a transient error and is eligible for
    /// automatic FIFO retry upon reconnect or foreground resume.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self.status,
            OutboxStatus::Failed {
                retryable: true,
                ..
            }
        )
    }

    /// Converts this entry into the frozen UI contract view.
    #[must_use]
    pub fn to_view(&self) -> OutboxItemView {
        OutboxItemView {
            client_msg_id: self.client_msg_id,
            chat_id: self.chat_id,
            body: self.body.clone(),
            reply_to_id: self.reply_to_id,
            attachment_ids: self.attachment_ids.clone(),
            created_at: self.created_at,
            status: self.status.clone(),
        }
    }
}

/// Disk-backed attachment LRU cache scoped by `SHA-256(server_url || NUL || user_id)`.
#[derive(Clone)]
pub struct AttachmentCache {
    storage: Arc<dyn StateStorage>,
    scope_dir: String,
    budget_bytes: u64,
    access_clock: Arc<AtomicU64>,
    last_access: Arc<Mutex<HashMap<String, u64>>>,
    cleared: Arc<AtomicBool>,
    io_lock: Arc<Mutex<()>>,
}

impl std::fmt::Debug for AttachmentCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachmentCache")
            .field("scope_dir", &self.scope_dir)
            .field("budget_bytes", &self.budget_bytes)
            .finish_non_exhaustive()
    }
}

impl AttachmentCache {
    /// Creates a scoped cache with the default 256 MiB disk budget.
    #[must_use]
    pub fn new(storage: Arc<dyn StateStorage>, server_url: &str, user_id: Uuid) -> Self {
        Self::with_budget_bytes(storage, server_url, user_id, DEFAULT_ATTACHMENT_CACHE_BYTES)
    }

    /// Creates a scoped cache with an explicit byte budget.
    #[must_use]
    pub fn with_budget_bytes(
        storage: Arc<dyn StateStorage>,
        server_url: &str,
        user_id: Uuid,
        budget_bytes: u64,
    ) -> Self {
        Self {
            storage,
            scope_dir: Self::scope_dir_for(server_url, user_id),
            budget_bytes,
            access_clock: Arc::new(AtomicU64::new(1)),
            last_access: Arc::new(Mutex::new(HashMap::new())),
            cleared: Arc::new(AtomicBool::new(false)),
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Computes the deterministic relative cache directory for `(server_url, user_id)`.
    #[must_use]
    pub fn scope_dir_for(server_url: &str, user_id: Uuid) -> String {
        let mut hasher = Sha256::new();
        hasher.update(server_url.trim().trim_end_matches('/').as_bytes());
        hasher.update([0u8]);
        hasher.update(user_id.to_string().as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        format!("cache/{hex}")
    }

    /// Returns the relative scope directory managed by this cache.
    #[must_use]
    pub fn scope_dir(&self) -> &str {
        &self.scope_dir
    }

    /// Returns the configured byte budget.
    #[must_use]
    pub const fn budget_bytes(&self) -> u64 {
        self.budget_bytes
    }

    /// Returns the relative file path for `attachment_id`.
    #[must_use]
    pub fn rel_path_for(&self, attachment_id: Uuid) -> String {
        format!("{}/{attachment_id}.bin", self.scope_dir)
    }

    /// Returns the relative file path for the 480 px inline preview of `attachment_id`.
    #[must_use]
    pub fn preview_rel_path_for(&self, attachment_id: Uuid) -> String {
        format!("{}/previews/{attachment_id}_p480.bin", self.scope_dir)
    }

    /// Reads a cached 480 px preview from the scoped cache and updates its LRU recency.
    ///
    /// Zero-byte files are treated as corrupt, removed from disk, and reported as a cache miss.
    pub fn get_preview(&self, attachment_id: Uuid) -> Result<Option<Vec<u8>>, StorageError> {
        if self.cleared.load(Ordering::Acquire) {
            return Ok(None);
        }
        let rel_path = self.preview_rel_path_for(attachment_id);
        let Some(data) = self.storage.read_file(&rel_path)? else {
            return Ok(None);
        };
        if data.is_empty() {
            let _ = self.remove_preview(attachment_id);
            return Ok(None);
        }
        self.touch(&rel_path);
        Ok(Some(data))
    }

    /// Writes a 480 px preview to the scoped cache and evicts oldest entries above `budget_bytes`.
    ///
    /// Empty slices are ignored so 0-byte files cannot poison the cache.
    pub fn put_preview(&self, attachment_id: Uuid, bytes: &[u8]) -> Result<String, StorageError> {
        let rel_path = self.preview_rel_path_for(attachment_id);
        if bytes.is_empty() {
            return Ok(rel_path);
        }
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            return Err(StorageError::Io("attachment cache cleared".to_string()));
        }
        self.storage.write_file(&rel_path, bytes)?;
        self.touch(&rel_path);
        self.evict_over_budget(Some(&rel_path))?;
        Ok(rel_path)
    }

    /// Writes a 480 px preview and runs LRU eviction on a blocking thread off the UI/async worker.
    pub async fn put_preview_background(
        &self,
        attachment_id: Uuid,
        bytes: Vec<u8>,
    ) -> Result<String, StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.put_preview(attachment_id, &bytes))
            .await
            .map_err(|err| {
                StorageError::Io(format!("attachment preview cache task failed: {err}"))
            })?
    }

    /// Removes a single 480 px preview entry from the scoped cache.
    pub fn remove_preview(&self, attachment_id: Uuid) -> Result<(), StorageError> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            return Ok(());
        }
        let rel_path = self.preview_rel_path_for(attachment_id);
        if let Ok(mut map) = self.last_access.lock() {
            map.remove(&rel_path);
        }
        self.storage.delete_file(&rel_path)
    }

    /// Removes a single 480 px preview entry from the scoped cache on a blocking thread.
    pub async fn remove_preview_background(&self, attachment_id: Uuid) -> Result<(), StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.remove_preview(attachment_id))
            .await
            .map_err(|err| {
                StorageError::Io(format!(
                    "attachment preview cache remove task failed: {err}"
                ))
            })?
    }

    /// Marks this cache instance as cancelled/cleared so in-flight background writes
    /// cannot repopulate the cache after logout or session switch.
    pub(crate) fn cancel(&self) {
        self.cleared.store(true, Ordering::Release);
    }

    /// Reads an attachment from the scoped cache and updates its LRU recency.
    ///
    /// Zero-byte files are treated as corrupt, removed from disk, and reported as a cache miss.
    pub fn get(&self, attachment_id: Uuid) -> Result<Option<Vec<u8>>, StorageError> {
        if self.cleared.load(Ordering::Acquire) {
            return Ok(None);
        }
        let rel_path = self.rel_path_for(attachment_id);
        let Some(data) = self.storage.read_file(&rel_path)? else {
            return Ok(None);
        };
        if data.is_empty() {
            let _ = self.remove(attachment_id);
            return Ok(None);
        }
        self.touch(&rel_path);
        Ok(Some(data))
    }

    /// Writes an attachment to the scoped cache and evicts oldest entries above `budget_bytes`.
    ///
    /// Empty slices are ignored so 0-byte files cannot poison the cache.
    pub fn put(&self, attachment_id: Uuid, bytes: &[u8]) -> Result<String, StorageError> {
        let rel_path = self.rel_path_for(attachment_id);
        if bytes.is_empty() {
            return Ok(rel_path);
        }
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            return Err(StorageError::Io("attachment cache cleared".to_string()));
        }
        self.storage.write_file(&rel_path, bytes)?;
        self.touch(&rel_path);
        self.evict_over_budget(Some(&rel_path))?;
        Ok(rel_path)
    }

    /// Removes a single attachment entry from the scoped cache.
    pub(crate) fn remove(&self, attachment_id: Uuid) -> Result<(), StorageError> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            return Ok(());
        }
        let rel_path = self.rel_path_for(attachment_id);
        if let Ok(mut map) = self.last_access.lock() {
            map.remove(&rel_path);
        }
        self.storage.delete_file(&rel_path)
    }

    /// Removes a single attachment entry from the scoped cache on a blocking thread.
    pub(crate) async fn remove_background(&self, attachment_id: Uuid) -> Result<(), StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.remove(attachment_id))
            .await
            .map_err(|err| {
                StorageError::Io(format!("attachment cache remove task failed: {err}"))
            })?
    }

    /// Writes an attachment and runs LRU eviction on a blocking thread off the UI/async worker.
    pub async fn put_background(
        &self,
        attachment_id: Uuid,
        bytes: Vec<u8>,
    ) -> Result<String, StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.put(attachment_id, &bytes))
            .await
            .map_err(|err| StorageError::Io(format!("attachment cache task failed: {err}")))?
    }

    /// Returns `true` if `attachment_id` is present on disk with non-zero size without reading its bytes.
    ///
    /// Zero-byte files are treated as corrupt, removed from disk, and reported as a cache miss.
    #[must_use]
    pub fn has_cached(&self, attachment_id: Uuid) -> bool {
        if self.cleared.load(Ordering::Acquire) {
            return false;
        }
        let rel_path = self.rel_path_for(attachment_id);
        if let Some(abs_path) = self.storage.resolve_path(&rel_path) {
            match std::fs::metadata(&abs_path) {
                Ok(meta) if meta.len() > 0 => {
                    self.touch(&rel_path);
                    true
                }
                Ok(_) => {
                    let _ = self.remove(attachment_id);
                    false
                }
                Err(_) => false,
            }
        } else if self.storage.exists_file(&rel_path) {
            match self.storage.read_file(&rel_path) {
                Ok(Some(bytes)) if !bytes.is_empty() => {
                    self.touch(&rel_path);
                    true
                }
                Ok(Some(_)) => {
                    let _ = self.remove(attachment_id);
                    false
                }
                _ => false,
            }
        } else {
            false
        }
    }

    /// Resolves the absolute filesystem path for `attachment_id`, when backed by real disk storage.
    #[must_use]
    pub fn resolve_path(&self, attachment_id: Uuid) -> Option<PathBuf> {
        self.storage.resolve_path(&self.rel_path_for(attachment_id))
    }

    /// Returns a unique sibling temporary path next to the final cache file, if disk-backed.
    #[must_use]
    pub fn temp_download_path(&self, attachment_id: Uuid) -> Option<PathBuf> {
        let final_path = self.resolve_path(attachment_id)?;
        Some(final_path.with_extension(format!("part.{}", Uuid::new_v4())))
    }

    /// Commits a streamed temporary file into the cache, using atomic rename when the storage
    /// backend exposes a filesystem path or falling back to [`StateStorage::write_file`].
    pub fn commit_streamed_file(
        &self,
        attachment_id: Uuid,
        temp_path: &Path,
    ) -> Result<String, StorageError> {
        let rel_path = self.rel_path_for(attachment_id);
        if std::fs::metadata(temp_path)
            .ok()
            .is_some_and(|meta| meta.len() == 0)
        {
            let _ = std::fs::remove_file(temp_path);
            return Ok(rel_path);
        }
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            let _ = std::fs::remove_file(temp_path);
            return Err(StorageError::Io("attachment cache cleared".to_string()));
        }
        if let Some(final_path) = self.storage.resolve_path(&rel_path) {
            if let Some(parent) = final_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .map_err(|err| StorageError::Io(format!("create cache dir failed: {err}")))?;
            }
            if let Err(rename_err) = std::fs::rename(temp_path, &final_path) {
                let _ = std::fs::remove_file(&final_path);
                if std::fs::rename(temp_path, &final_path).is_err() {
                    std::fs::copy(temp_path, &final_path).map_err(|copy_err| {
                        let _ = std::fs::remove_file(temp_path);
                        StorageError::Io(format!(
                            "commit streamed file failed (rename: {rename_err}; copy: {copy_err})"
                        ))
                    })?;
                    let _ = std::fs::remove_file(temp_path);
                }
            }
        } else {
            let bytes = std::fs::read(temp_path).map_err(|err| {
                StorageError::Io(format!("read streamed temp file failed: {err}"))
            })?;
            let write_res = self.storage.write_file(&rel_path, &bytes);
            let _ = std::fs::remove_file(temp_path);
            write_res?;
        }
        self.touch(&rel_path);
        self.evict_over_budget(Some(&rel_path))?;
        Ok(rel_path)
    }

    /// Commits a streamed temporary file and computes the updated cache byte total off the async
    /// worker thread.
    pub async fn commit_streamed_file_background(
        &self,
        attachment_id: Uuid,
        temp_path: PathBuf,
    ) -> Result<(String, u64), StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            let rel_path = cache.commit_streamed_file(attachment_id, &temp_path)?;
            let total = cache.total_bytes().unwrap_or(0);
            Ok((rel_path, total))
        })
        .await
        .map_err(|err| StorageError::Io(format!("attachment cache commit task failed: {err}")))?
    }

    /// Finalizes a file already committed directly into the scoped cache path (for example by
    /// resumable download): removes it and fails if the cache has been cleared, drops empty files,
    /// updates LRU access tracking, enforces the cache byte budget, and returns the updated cache
    /// byte total.
    pub fn finalize_committed_file(&self, attachment_id: Uuid) -> Result<u64, StorageError> {
        let rel_path = self.rel_path_for(attachment_id);
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            if let Ok(mut map) = self.last_access.lock() {
                map.remove(&rel_path);
            }
            let _ = self.storage.delete_file(&rel_path);
            return Err(StorageError::Io("attachment cache cleared".to_string()));
        }
        let is_empty = if let Some(abs_path) = self.storage.resolve_path(&rel_path) {
            std::fs::metadata(&abs_path)
                .ok()
                .is_some_and(|meta| meta.len() == 0)
        } else {
            self.storage
                .read_file(&rel_path)
                .ok()
                .flatten()
                .is_some_and(|bytes| bytes.is_empty())
        };
        if is_empty {
            if let Ok(mut map) = self.last_access.lock() {
                map.remove(&rel_path);
            }
            let _ = self.storage.delete_file(&rel_path);
            return Ok(self.total_bytes().unwrap_or(0));
        }
        self.touch(&rel_path);
        self.evict_over_budget(Some(&rel_path))?;
        Ok(self.total_bytes().unwrap_or(0))
    }

    /// Finalizes a file already committed directly into the scoped cache path on a blocking thread
    /// off the async worker.
    pub async fn finalize_committed_file_background(
        &self,
        attachment_id: Uuid,
    ) -> Result<u64, StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.finalize_committed_file(attachment_id))
            .await
            .map_err(|err| {
                StorageError::Io(format!("attachment cache finalize task failed: {err}"))
            })?
    }

    /// Clears the scoped disk cache on a blocking thread off the async worker.
    pub async fn clear_background(&self) -> Result<(), StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.clear())
            .await
            .map_err(|err| StorageError::Io(format!("attachment cache clear task failed: {err}")))?
    }

    /// Removes cached files in the scoped disk cache on a blocking thread without disabling
    /// future cache operations in the current session.
    pub async fn clear_contents_background(&self) -> Result<(), StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.clear_contents())
            .await
            .map_err(|err| {
                StorageError::Io(format!(
                    "attachment cache clear contents task failed: {err}"
                ))
            })?
    }

    /// Computes total cached bytes on a blocking thread off the async worker.
    pub async fn total_bytes_background(&self) -> Result<u64, StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.total_bytes())
            .await
            .map_err(|err| StorageError::Io(format!("attachment cache size task failed: {err}")))?
    }

    /// Decodes an image into premultiplied RGBA8 on a blocking thread outside the UI thread.
    ///
    /// When `max_dim` is `Some(limit)`, downscales images whose longest side exceeds `limit`.
    /// When `max_bytes` is `Some(budget)` and the decoded result (for example a multi-frame GIF)
    /// exceeds `budget`, falls back to the first frame if it fits within `budget`, otherwise
    /// returns [`MediaError::TooLarge`].
    pub async fn decode_image_background(
        bytes: Vec<u8>,
        max_dim: Option<u32>,
        max_bytes: Option<usize>,
    ) -> Result<Arc<DecodedRgba>, MediaError> {
        tokio::task::spawn_blocking(move || {
            let primary = match max_dim {
                Some(limit) => rudis_media::decode_image_premul_scaled(&bytes, limit),
                None => rudis_media::decode_image_premul(
                    &bytes,
                    rudis_media::MAX_IMAGE_DIM,
                    rudis_media::MAX_IMAGE_PIXELS,
                ),
            };
            match primary {
                Ok(decoded) => {
                    if let Some(budget) = max_bytes
                        && decoded.approx_bytes() > budget
                    {
                        if decoded.is_animated() {
                            let first = DecodedRgba {
                                w: decoded.w,
                                h: decoded.h,
                                has_alpha: decoded.has_alpha,
                                rgba: decoded.rgba,
                                frames: Vec::new(),
                            };
                            if first.approx_bytes() <= budget {
                                return Ok(first);
                            }
                        }
                        return Err(MediaError::TooLarge);
                    }
                    Ok(decoded)
                }
                Err(MediaError::TooLarge)
                    if rudis_media::detect_image_format(&bytes)
                        == Some(rudis_media::ImageFormat::Gif) =>
                {
                    let first = match max_dim {
                        Some(limit) => {
                            rudis_media::decode_image_first_frame_premul_scaled(&bytes, limit)?
                        }
                        None => rudis_media::decode_image_first_frame_premul(&bytes)?,
                    }
                    .first_frame;
                    if let Some(budget) = max_bytes
                        && first.approx_bytes() > budget
                    {
                        return Err(MediaError::TooLarge);
                    }
                    Ok(first)
                }
                Err(err) => Err(err),
            }
        })
        .await
        .map_err(|_| MediaError::DecodeFailed)?
        .map(Arc::new)
    }

    /// Decodes only the first frame of an image into premultiplied RGBA8 on a blocking thread.
    pub async fn decode_first_frame_background(
        bytes: Arc<Vec<u8>>,
    ) -> Result<DecodedFirstFrame, MediaError> {
        tokio::task::spawn_blocking(move || rudis_media::decode_image_first_frame_premul(&bytes))
            .await
            .map_err(|_| MediaError::DecodeFailed)?
    }

    /// Returns the relative file path for a cached user avatar if `avatar_hash` is valid ASCII hex.
    #[must_use]
    pub fn avatar_rel_path_for(&self, user_id: Uuid, avatar_hash: &str) -> Option<String> {
        if !is_valid_avatar_hash(avatar_hash) {
            return None;
        }
        Some(format!(
            "{}/avatars/{user_id}_{}.webp",
            self.scope_dir,
            avatar_hash.to_ascii_lowercase()
        ))
    }

    /// Reads a cached user avatar from disk and updates its LRU recency.
    ///
    /// Returns `Ok(None)` if `avatar_hash` is not valid ASCII hex or the entry is absent.
    pub fn get_avatar(
        &self,
        user_id: Uuid,
        avatar_hash: &str,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        if self.cleared.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Some(rel_path) = self.avatar_rel_path_for(user_id, avatar_hash) else {
            return Ok(None);
        };
        let data = self.storage.read_file(&rel_path)?;
        if data.is_some() {
            self.touch(&rel_path);
        }
        Ok(data)
    }

    /// Writes a user avatar to the scoped cache and evicts oldest entries above `budget_bytes`.
    pub fn put_avatar(
        &self,
        user_id: Uuid,
        avatar_hash: &str,
        bytes: &[u8],
    ) -> Result<Option<String>, StorageError> {
        let Some(rel_path) = self.avatar_rel_path_for(user_id, avatar_hash) else {
            return Ok(None);
        };
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            return Err(StorageError::Io("attachment cache cleared".to_string()));
        }
        self.storage.write_file(&rel_path, bytes)?;
        self.touch(&rel_path);
        self.evict_over_budget(Some(&rel_path))?;
        Ok(Some(rel_path))
    }

    /// Writes a user avatar and runs LRU eviction on a blocking thread off the UI/async worker.
    pub async fn put_avatar_background(
        &self,
        user_id: Uuid,
        avatar_hash: String,
        bytes: Vec<u8>,
    ) -> Result<Option<String>, StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.put_avatar(user_id, &avatar_hash, &bytes))
            .await
            .map_err(|err| StorageError::Io(format!("avatar cache task failed: {err}")))?
    }

    /// Returns the relative file path for a user's persisted avatar ETag metadata.
    #[must_use]
    pub fn avatar_etag_rel_path_for(&self, user_id: Uuid) -> String {
        format!("{}/avatars/{user_id}.etag", self.scope_dir)
    }

    /// Reads the persisted `(etag, avatar_hash)` pair for `user_id`, if present.
    pub fn get_avatar_etag(&self, user_id: Uuid) -> Result<Option<(String, String)>, StorageError> {
        if self.cleared.load(Ordering::Acquire) {
            return Ok(None);
        }
        let rel_path = self.avatar_etag_rel_path_for(user_id);
        let Some(bytes) = self.storage.read_file(&rel_path)? else {
            return Ok(None);
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Ok(None);
        };
        let mut lines = text.lines();
        let Some(etag) = lines.next().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let Some(hash) = lines
            .next()
            .map(str::trim)
            .filter(|s| is_valid_avatar_hash(s))
        else {
            return Ok(None);
        };
        Ok(Some((etag.to_string(), hash.to_string())))
    }

    /// Persists the `(etag, avatar_hash)` pair for `user_id` via [`StateStorage`].
    pub fn put_avatar_etag(
        &self,
        user_id: Uuid,
        etag: &str,
        avatar_hash: &str,
    ) -> Result<(), StorageError> {
        if etag.trim().is_empty() || !is_valid_avatar_hash(avatar_hash) {
            return Ok(());
        }
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            return Err(StorageError::Io("attachment cache cleared".to_string()));
        }
        let rel_path = self.avatar_etag_rel_path_for(user_id);
        let content = format!("{}\n{}", etag.trim(), avatar_hash.to_ascii_lowercase());
        self.storage.write_file(&rel_path, content.as_bytes())
    }

    /// Persists avatar ETag metadata on a blocking thread off the async worker.
    pub async fn put_avatar_etag_background(
        &self,
        user_id: Uuid,
        etag: String,
        avatar_hash: String,
    ) -> Result<(), StorageError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.put_avatar_etag(user_id, &etag, &avatar_hash))
            .await
            .map_err(|err| StorageError::Io(format!("avatar etag cache task failed: {err}")))?
    }

    /// Returns a reference to the backing [`StateStorage`].
    #[must_use]
    pub fn storage(&self) -> &dyn StateStorage {
        self.storage.as_ref()
    }

    /// Removes the entire scoped cache directory via [`StateStorage::remove_dir_all`].
    pub fn clear(&self) -> Result<(), StorageError> {
        self.cleared.store(true, Ordering::Release);
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cleared.store(true, Ordering::Release);
        if let Ok(mut map) = self.last_access.lock() {
            map.clear();
        }
        self.storage.remove_dir_all(&self.scope_dir)
    }

    /// Removes cached files in the scoped cache directory without poisoning the cache for
    /// subsequent operations in the same session.
    ///
    /// If the cache was already permanently cleared via [`Self::clear`] (e.g. on logout),
    /// returns `Ok(())` without clearing the `cleared` flag.
    pub fn clear_contents(&self) -> Result<(), StorageError> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.cleared.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Ok(mut map) = self.last_access.lock() {
            map.clear();
        }
        self.storage.remove_dir_all(&self.scope_dir)
    }

    /// Returns total currently stored bytes inside this scoped cache, excluding in-flight
    /// temporary `.part.<uuid>` download files.
    pub fn total_bytes(&self) -> Result<u64, StorageError> {
        let entries = self.storage.list_files(&self.scope_dir)?;
        Ok(entries
            .iter()
            .filter(|e| !is_temp_download_rel_path(&e.rel_path))
            .map(|e| e.size_bytes)
            .sum())
    }

    fn touch(&self, rel_path: &str) {
        let tick = self.access_clock.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut map) = self.last_access.lock() {
            map.insert(rel_path.to_string(), tick);
        }
    }

    fn evict_over_budget(&self, keep_rel_path: Option<&str>) -> Result<usize, StorageError> {
        let mut entries: Vec<_> = self
            .storage
            .list_files(&self.scope_dir)?
            .into_iter()
            .filter(|e| !is_temp_download_rel_path(&e.rel_path))
            .collect();
        let mut total: u64 = entries.iter().map(|e| e.size_bytes).sum();
        if total <= self.budget_bytes {
            return Ok(0);
        }

        let access_snapshot: HashMap<String, u64> = self
            .last_access
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();

        entries.sort_by(|a, b| {
            let a_tick = access_snapshot.get(&a.rel_path).copied().unwrap_or(0);
            let b_tick = access_snapshot.get(&b.rel_path).copied().unwrap_or(0);
            a_tick
                .cmp(&b_tick)
                .then_with(|| a.modified_unix_ms.cmp(&b.modified_unix_ms))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
        });

        let mut evicted = 0usize;
        for entry in entries {
            if total <= self.budget_bytes {
                break;
            }
            if keep_rel_path == Some(entry.rel_path.as_str()) {
                continue;
            }
            self.storage.delete_file(&entry.rel_path)?;
            if let Ok(mut map) = self.last_access.lock() {
                map.remove(&entry.rel_path);
            }
            total = total.saturating_sub(entry.size_bytes);
            evicted += 1;
        }
        Ok(evicted)
    }
}

fn is_temp_download_rel_path(rel_path: &str) -> bool {
    let file_name = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    file_name.contains(".part.")
}

#[derive(Clone, Debug)]
struct DecodedImageEntry {
    image: Arc<DecodedRgba>,
    last_access: u64,
    /// `true` when an animated image was degraded to its static first frame under memory pressure.
    degraded: bool,
    /// `true` when the cached image is a downscaled 480 px preview rather than the full original.
    is_preview: bool,
}

fn static_first_frame(image: &DecodedRgba) -> DecodedRgba {
    let rgba = if !image.rgba.is_empty() {
        image.rgba.clone()
    } else if let Some(first) = image.frames.first() {
        first.rgba.clone()
    } else {
        Vec::new()
    };
    DecodedRgba {
        w: image.w,
        h: image.h,
        has_alpha: image.has_alpha,
        rgba,
        frames: Vec::new(),
    }
}

/// Bounded in-memory LRU cache for decoded full-resolution images (≤ 128 MiB and ≤ 32 entries).
///
/// Under memory pressure, animated GIFs are first degraded to their crisp static first frame
/// (freeing ~95% of RAM without reverting to blurred ThumbHash) before any entry is fully evicted.
#[derive(Clone, Debug)]
struct DecodedImageLru {
    entries: HashMap<Uuid, DecodedImageEntry>,
    total_bytes: usize,
    clock: u64,
    max_bytes: usize,
    max_count: usize,
}

impl Default for DecodedImageLru {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            clock: 0,
            max_bytes: MAX_DECODED_IMAGE_BYTES,
            max_count: MAX_DECODED_IMAGE_COUNT,
        }
    }
}

impl DecodedImageLru {
    fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    fn insert(&mut self, attachment_id: Uuid, image: Arc<DecodedRgba>) -> bool {
        self.insert_with_flags(attachment_id, image, false, false)
    }

    fn insert_preview(&mut self, attachment_id: Uuid, image: Arc<DecodedRgba>) -> bool {
        self.insert_with_flags(attachment_id, image, false, true)
    }

    fn insert_degraded(&mut self, attachment_id: Uuid, image: Arc<DecodedRgba>) -> bool {
        self.insert_with_flags(attachment_id, image, true, false)
    }

    fn insert_with_flags(
        &mut self,
        attachment_id: Uuid,
        image: Arc<DecodedRgba>,
        force_degraded: bool,
        is_preview: bool,
    ) -> bool {
        let (image, degraded) = if image.approx_bytes() > self.max_bytes {
            if image.is_animated() {
                let first_only = Arc::new(static_first_frame(&image));
                if first_only.approx_bytes() > self.max_bytes {
                    return false;
                }
                (first_only, true)
            } else {
                return false;
            }
        } else {
            (image, force_degraded)
        };
        let size = image.approx_bytes();
        if let Some(prev) = self.entries.remove(&attachment_id) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.image.approx_bytes());
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(
            attachment_id,
            DecodedImageEntry {
                image,
                last_access: self.clock,
                degraded,
                is_preview,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(size);

        // Phase A: under memory pressure, degrade oldest animated GIFs to static frame 0 first.
        while self.total_bytes > self.max_bytes {
            let oldest_animated = self
                .entries
                .iter()
                .filter(|(id, entry)| **id != attachment_id && entry.image.is_animated())
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(id, _)| *id);
            let Some(degrade_id) = oldest_animated else {
                break;
            };
            if let Some(entry) = self.entries.get_mut(&degrade_id) {
                let prev_bytes = entry.image.approx_bytes();
                let static_img = Arc::new(static_first_frame(&entry.image));
                let next_bytes = static_img.approx_bytes();
                entry.image = static_img;
                entry.degraded = true;
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(prev_bytes)
                    .saturating_add(next_bytes);
            }
        }

        // Phase B: if entry count or static memory still exceeds budget, evict oldest entries.
        while self.entries.len() > self.max_count || self.total_bytes > self.max_bytes {
            let oldest = self
                .entries
                .iter()
                .filter(|(id, _)| **id != attachment_id)
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(id, _)| *id);
            let Some(evict_id) = oldest else {
                break;
            };
            if let Some(removed) = self.entries.remove(&evict_id) {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(removed.image.approx_bytes());
            }
        }
        true
    }

    fn trim_unpinned(&mut self, pinned: &HashSet<Uuid>) {
        self.entries.retain(|id, _| pinned.contains(id));
        self.total_bytes = self.entries.values().fold(0usize, |acc, entry| {
            acc.saturating_add(entry.image.approx_bytes())
        });
    }

    fn get(&mut self, attachment_id: Uuid) -> Option<Arc<DecodedRgba>> {
        self.clock = self.clock.saturating_add(1);
        let tick = self.clock;
        self.entries.get_mut(&attachment_id).map(|entry| {
            entry.last_access = tick;
            Arc::clone(&entry.image)
        })
    }

    fn contains(&self, attachment_id: Uuid) -> bool {
        self.entries.contains_key(&attachment_id)
    }

    fn has_full(&self, attachment_id: Uuid) -> bool {
        self.entries
            .get(&attachment_id)
            .is_some_and(|entry| !entry.degraded)
    }

    fn has_full_original(&self, attachment_id: Uuid) -> bool {
        self.entries
            .get(&attachment_id)
            .is_some_and(|entry| !entry.degraded && !entry.is_preview)
    }

    fn is_preview(&self, attachment_id: Uuid) -> bool {
        self.entries
            .get(&attachment_id)
            .is_some_and(|entry| entry.is_preview)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn as_map(&self) -> HashMap<Uuid, Arc<DecodedRgba>> {
        self.entries
            .iter()
            .map(|(&id, entry)| (id, Arc::clone(&entry.image)))
            .collect()
    }

    fn preview_ids(&self) -> HashSet<Uuid> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.is_preview)
            .map(|(&id, _)| id)
            .collect()
    }
}

const MAX_PENDING_MESSAGE_MUTATIONS_PER_CHAT: usize = 256;

#[derive(Clone, Debug, Default)]
struct PendingMessageMutation {
    edited: Option<(String, DateTime<Utc>)>,
    deleted_at: Option<DateTime<Utc>>,
}

/// Core client state store shared between network sync, outbox, cache, and UI snapshots.
#[derive(Debug)]
pub struct AppState {
    pub revision: u64,
    pub auth_phase: AuthPhase,
    pub restoring_session: bool,
    pub ws_state: WsConnectionState,
    pub server_url: String,
    pub server_info: Option<ServerInfoDto>,
    pub auth_error: Option<String>,
    pub status_banner: Option<String>,
    pub status_banner_seq: u64,
    pub me: Option<UserDto>,
    pub session_id: Option<Uuid>,
    pub directory_users: Vec<UserSummaryDto>,
    pub chats: HashMap<Uuid, ChatSummaryView>,
    pub chats_loaded: bool,
    pub chat_order: Vec<Uuid>,
    pub chat_cursors: BTreeMap<Uuid, i64>,
    unread_snapshot_event_seq: HashMap<Uuid, i64>,
    pending_message_mutations: HashMap<Uuid, HashMap<Uuid, PendingMessageMutation>>,
    pub selected_chat_id: Option<Uuid>,
    pub chat_members: HashMap<Uuid, Vec<ChatMemberDto>>,
    pub messages_by_chat: HashMap<Uuid, Vec<MessageDto>>,
    pub history_loaded_chats: HashSet<Uuid>,
    pub has_older_by_chat: HashMap<Uuid, bool>,
    pub has_newer_by_chat: HashMap<Uuid, bool>,
    pub outbox: Vec<OutboxEntry>,
    pub pending_uploads: Vec<AttachmentDto>,
    pub search_results: Vec<MessageDto>,
    pub around_seq: Option<i64>,
    decoded_images: DecodedImageLru,
    pub attachment_states: HashMap<Uuid, AttachmentLoadState>,
    pub link_previews: HashMap<String, LinkPreviewDto>,
    link_preview_order: VecDeque<String>,
    pub attachment_cache: Option<AttachmentCache>,
    pub active_calls_by_chat: HashMap<Uuid, CallSummaryDto>,
    pub active_call: Option<ActiveCallState>,
    pub incoming_call: Option<IncomingCallState>,
    pub local_muted: bool,
    pub local_deafened: bool,
    pub local_mic_level: f32,
    pub connection_quality: ConnectionQuality,
    pub call_pipeline_telemetry: CallPipelineTelemetry,
    pub client_log_path: Option<String>,
    pub diagnostic_report_status: DiagnosticReportStatus,
    pub peer_telemetry: HashMap<Uuid, PeerTelemetryEntry>,
    pub livekit_degraded: bool,
    pub mic_test_active: bool,
    pub camera_preview_active: bool,
    pub settings: ClientSettingsView,
    pub admin_overview: Option<AdminOverviewDto>,
    pub admin_telemetry: Option<AdminTelemetrySummaryDto>,
    pub admin_telemetry_loading: bool,
    pub admin_telemetry_error: Option<String>,
    pub admin_telemetry_hours: u32,
    pub admin_invites: Vec<InviteDto>,
    pub admin_users: Vec<UserDto>,
    pub last_created_invite_plaintext: Option<String>,
    pub secret_store_warning: Option<String>,
    pub online_user_ids: HashSet<Uuid>,
    pub typing_by_chat: HashMap<Uuid, HashMap<Uuid, Instant>>,
    pub update: UpdateUiState,
    pub gif_configured: bool,
    pub gif_loading: bool,
    pub gif_error: Option<String>,
    pub gif_query: String,
    pub gif_items: Vec<GifItemDto>,
    pub gif_has_next: bool,
    pub gif_next_page: u32,
    pub gif_loading_more: bool,
    pub gif_active_query: String,
    pub gif_categories: Vec<GifCategoryDto>,
    pub gif_categories_loading: bool,
    pub gif_categories_loaded: bool,
    pub gif_categories_error: Option<String>,
    pub gif_favorites: Vec<FavoriteGifDto>,
    pub gif_favorites_loaded: bool,
    gif_previews: GifPreviewCache,
    pub sticker_configured: bool,
    pub sticker_items: Vec<StickerItemDto>,
    pub sticker_loading: bool,
    pub sticker_loading_more: bool,
    pub sticker_has_next: bool,
    pub sticker_next_page: u32,
    pub sticker_error: Option<String>,
    pub sticker_active_query: String,
    avatar_images: AvatarImageCache,
    pub avatar_uploading: bool,
    pub avatar_error: Option<String>,
    pub is_suspended: bool,
    pub active_audio_output: Option<crate::traits::DeviceId>,
    pub media_cache_bytes: u64,
    pub effective_network_mode: rudis_proto::EffectiveNetworkMode,
    pub survival_video_status: crate::ui_contract::SurvivalVideoStatus,
    pub screen_audio_override: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    /// Creates an empty logged-out [`AppState`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            revision: 0,
            auth_phase: AuthPhase::LoggedOut,
            restoring_session: false,
            ws_state: WsConnectionState::Disconnected,
            server_url: String::new(),
            server_info: None,
            auth_error: None,
            status_banner: None,
            status_banner_seq: 0,
            me: None,
            session_id: None,
            directory_users: Vec::new(),
            chats: HashMap::new(),
            chats_loaded: false,
            chat_order: Vec::new(),
            chat_cursors: BTreeMap::new(),
            unread_snapshot_event_seq: HashMap::new(),
            pending_message_mutations: HashMap::new(),
            selected_chat_id: None,
            chat_members: HashMap::new(),
            messages_by_chat: HashMap::new(),
            history_loaded_chats: HashSet::new(),
            has_older_by_chat: HashMap::new(),
            has_newer_by_chat: HashMap::new(),
            outbox: Vec::new(),
            pending_uploads: Vec::new(),
            search_results: Vec::new(),
            around_seq: None,
            decoded_images: DecodedImageLru::default(),
            attachment_states: HashMap::new(),
            link_previews: HashMap::new(),
            link_preview_order: VecDeque::new(),
            attachment_cache: None,
            active_calls_by_chat: HashMap::new(),
            active_call: None,
            incoming_call: None,
            local_muted: false,
            local_deafened: false,
            local_mic_level: 0.0,
            connection_quality: ConnectionQuality::default(),
            call_pipeline_telemetry: CallPipelineTelemetry::default(),
            client_log_path: None,
            diagnostic_report_status: DiagnosticReportStatus::Idle,
            peer_telemetry: HashMap::new(),
            livekit_degraded: false,
            mic_test_active: false,
            camera_preview_active: false,
            settings: ClientSettingsView::default(),
            admin_overview: None,
            admin_telemetry: None,
            admin_telemetry_loading: false,
            admin_telemetry_error: None,
            admin_telemetry_hours: DEFAULT_ADMIN_TELEMETRY_HOURS,
            admin_invites: Vec::new(),
            admin_users: Vec::new(),
            last_created_invite_plaintext: None,
            secret_store_warning: None,
            online_user_ids: HashSet::new(),
            typing_by_chat: HashMap::new(),
            update: UpdateUiState::Idle,
            gif_configured: true,
            gif_loading: false,
            gif_error: None,
            gif_query: String::new(),
            gif_items: Vec::new(),
            gif_has_next: false,
            gif_next_page: 0,
            gif_loading_more: false,
            gif_active_query: String::new(),
            gif_categories: Vec::new(),
            gif_categories_loading: false,
            gif_categories_loaded: false,
            gif_categories_error: None,
            gif_favorites: Vec::new(),
            gif_favorites_loaded: false,
            gif_previews: GifPreviewCache::default(),
            sticker_configured: true,
            sticker_items: Vec::new(),
            sticker_loading: false,
            sticker_loading_more: false,
            sticker_has_next: false,
            sticker_next_page: 0,
            sticker_error: None,
            sticker_active_query: String::new(),
            avatar_images: AvatarImageCache::default(),
            avatar_uploading: false,
            avatar_error: None,
            is_suspended: false,
            active_audio_output: None,
            media_cache_bytes: 0,
            effective_network_mode: rudis_proto::EffectiveNetworkMode::Normal,
            survival_video_status: crate::ui_contract::SurvivalVideoStatus::Inactive,
            screen_audio_override: false,
        }
    }

    /// Bumps the state revision counter.
    pub fn bump_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    /// Updates the transient status banner, bumping `status_banner_seq` on every `Some(_)` so
    /// repeated identical errors remain distinguishable, and bumps the state revision.
    pub fn set_status_banner(&mut self, banner: Option<String>) {
        if banner.is_some() {
            self.status_banner_seq = self.status_banner_seq.wrapping_add(1);
        }
        self.status_banner = banner;
        self.bump_revision();
    }

    /// Returns the user's current microphone mute state (both in-call and outside a call).
    #[must_use]
    pub const fn is_muted(&self) -> bool {
        self.local_muted
    }

    /// Returns the user's current deafen state (both in-call and outside a call).
    #[must_use]
    pub const fn is_deafened(&self) -> bool {
        self.local_deafened
    }

    /// Transitions state to authenticated, initializes the scoped [`AttachmentCache`], and
    /// persists the refresh token into [`SecretStore`].
    ///
    /// If [`SecretStore::save_secret`] fails (e.g. missing OS keyring), authentication still
    /// succeeds in-memory with [`AppState::secret_store_warning`] set and without writing the
    /// secret to [`StateStorage`].
    pub fn on_authenticated(
        &mut self,
        server_url: String,
        auth: AuthResponse,
        secret_store: &dyn SecretStore,
        storage: Arc<dyn StateStorage>,
    ) {
        let user_id = auth.user.id;
        let session_id = auth.tokens.session_id;
        let stored = StoredSession {
            server_url: server_url.clone(),
            user_id,
            session_id,
            refresh_token: auth.tokens.refresh_token.clone(),
        };

        self.server_url = server_url.clone();
        self.me = Some(auth.user);
        self.session_id = Some(session_id);
        self.auth_phase = AuthPhase::Authenticated;
        self.chats_loaded = false;
        self.restoring_session = false;
        self.auth_error = None;
        self.diagnostic_report_status = DiagnosticReportStatus::Idle;
        self.attachment_cache = Some(AttachmentCache::new(storage, &server_url, user_id));

        self.persist_session_secret(&stored, secret_store);
        self.bump_revision();
    }

    /// Persists rotated tokens into [`SecretStore`], degrading to in-memory warning on failure.
    pub fn on_tokens_refreshed(&mut self, tokens: &SessionTokens, secret_store: &dyn SecretStore) {
        let Some(me) = self.me.as_ref() else {
            return;
        };
        let stored = StoredSession {
            server_url: self.server_url.clone(),
            user_id: me.id,
            session_id: tokens.session_id,
            refresh_token: tokens.refresh_token.clone(),
        };
        self.session_id = Some(tokens.session_id);
        self.persist_session_secret(&stored, secret_store);
        self.bump_revision();
    }

    /// Loads a previously persisted session from [`SecretStore`], preserving store errors
    /// (such as [`crate::traits::SecretStoreError::Corrupted`]) for startup handling.
    pub fn load_stored_session_result(
        secret_store: &dyn SecretStore,
    ) -> Result<Option<StoredSession>, crate::traits::SecretStoreError> {
        let Some(bytes) = secret_store.load_secret(SESSION_SECRET_KEY)? else {
            return Ok(None);
        };
        Ok(serde_json::from_slice(&bytes).ok())
    }

    /// Loads a previously persisted session from [`SecretStore`], if available.
    pub fn load_stored_session(secret_store: &dyn SecretStore) -> Option<StoredSession> {
        Self::load_stored_session_result(secret_store)
            .ok()
            .flatten()
    }

    /// Performs full logout: best-effort `POST /auth/logout`, deletes secret, clears outbox,
    /// clears decoded images LRU, and removes the scoped disk cache via `StateStorage::remove_dir_all`.
    pub async fn logout(&mut self, http: &HttpClient, secret_store: &dyn SecretStore) {
        let _ = http.logout().await;
        self.clear_local_session(secret_store);
    }

    /// Clears all local session state, secret, outbox, decoded images, and scoped disk cache.
    pub fn clear_local_session(&mut self, secret_store: &dyn SecretStore) {
        let _ = secret_store.delete_secret(SESSION_SECRET_KEY);
        if let Some(cache) = self.attachment_cache.take() {
            let _ = cache.clear();
        }
        self.auth_phase = AuthPhase::LoggedOut;
        self.restoring_session = false;
        self.ws_state = WsConnectionState::Disconnected;
        self.me = None;
        self.session_id = None;
        self.directory_users.clear();
        self.chats.clear();
        self.chats_loaded = false;
        self.chat_order.clear();
        self.chat_cursors.clear();
        self.unread_snapshot_event_seq.clear();
        self.pending_message_mutations.clear();
        self.selected_chat_id = None;
        self.chat_members.clear();
        self.messages_by_chat.clear();
        self.history_loaded_chats.clear();
        self.has_older_by_chat.clear();
        self.has_newer_by_chat.clear();
        self.outbox.clear();
        if let Some(cache) = self.attachment_cache.as_ref() {
            crate::outbox::DiskOutbox::clear_storage(cache.storage());
        }
        self.pending_uploads.clear();
        self.search_results.clear();
        self.around_seq = None;
        self.decoded_images.clear();
        self.attachment_states.clear();
        self.media_cache_bytes = 0;
        self.link_previews.clear();
        self.link_preview_order.clear();
        self.active_calls_by_chat.clear();
        self.active_call = None;
        self.incoming_call = None;
        self.local_muted = false;
        self.local_deafened = false;
        self.call_pipeline_telemetry = CallPipelineTelemetry::default();
        self.diagnostic_report_status = DiagnosticReportStatus::Idle;
        self.peer_telemetry.clear();
        self.admin_overview = None;
        self.admin_telemetry = None;
        self.admin_telemetry_loading = false;
        self.admin_telemetry_error = None;
        self.admin_telemetry_hours = DEFAULT_ADMIN_TELEMETRY_HOURS;
        self.admin_invites.clear();
        self.admin_users.clear();
        self.last_created_invite_plaintext = None;
        self.secret_store_warning = None;
        self.online_user_ids.clear();
        self.gif_configured = true;
        self.gif_loading = false;
        self.gif_error = None;
        self.gif_query.clear();
        self.gif_items.clear();
        self.gif_has_next = false;
        self.gif_next_page = 0;
        self.gif_loading_more = false;
        self.gif_active_query.clear();
        self.gif_categories.clear();
        self.gif_categories_loading = false;
        self.gif_categories_loaded = false;
        self.gif_categories_error = None;
        self.gif_favorites.clear();
        self.gif_favorites_loaded = false;
        self.gif_previews.clear();
        self.sticker_configured = true;
        self.sticker_items.clear();
        self.sticker_loading = false;
        self.sticker_loading_more = false;
        self.sticker_has_next = false;
        self.sticker_next_page = 0;
        self.sticker_error = None;
        self.sticker_active_query.clear();
        self.avatar_images.clear();
        self.avatar_uploading = false;
        self.avatar_error = None;
        self.typing_by_chat.clear();
        self.bump_revision();
    }

    /// Replaces the local chat list from a `GET /chats` response.
    pub fn replace_chats(&mut self, chats: Vec<ChatDto>) {
        let my_id = self.me.as_ref().map(|u| u.id);
        let server_ids: HashSet<Uuid> = chats.iter().map(|c| c.id).collect();

        self.chats.retain(|id, _| server_ids.contains(id));
        self.chat_cursors.retain(|id, _| server_ids.contains(id));
        self.unread_snapshot_event_seq
            .retain(|id, _| server_ids.contains(id));
        self.pending_message_mutations
            .retain(|id, _| server_ids.contains(id));
        self.chat_members.retain(|id, _| server_ids.contains(id));
        self.messages_by_chat
            .retain(|id, _| server_ids.contains(id));
        self.history_loaded_chats
            .retain(|id| server_ids.contains(id));
        self.active_calls_by_chat
            .retain(|id, _| server_ids.contains(id));
        self.typing_by_chat.retain(|id, _| server_ids.contains(id));
        if let Some(selected) = self.selected_chat_id
            && !server_ids.contains(&selected)
        {
            self.selected_chat_id = None;
        }

        let mut order = Vec::with_capacity(chats.len());
        for chat in chats {
            let chat_id = chat.id;
            order.push(chat_id);
            self.chat_cursors
                .entry(chat_id)
                .or_insert(chat.last_event_seq);
            self.unread_snapshot_event_seq
                .insert(chat_id, chat.last_event_seq);
            self.chat_members.insert(chat_id, chat.members.clone());
            if let Some(call) = chat.active_call.clone() {
                self.active_calls_by_chat.insert(chat_id, call);
            } else {
                self.active_calls_by_chat.remove(&chat_id);
            }
            let summary = chat_dto_to_summary(&chat, my_id, &self.online_user_ids);
            self.chats.insert(chat_id, summary);
        }
        self.chat_order = order;
        self.chats_loaded = true;
        self.bump_revision();
    }

    /// Immediately removes a chat (e.g. offline kick missing from `HelloAck.chats`).
    pub fn remove_chat(&mut self, chat_id: Uuid) {
        self.chats.remove(&chat_id);
        self.chat_order.retain(|&id| id != chat_id);
        self.chat_cursors.remove(&chat_id);
        self.unread_snapshot_event_seq.remove(&chat_id);
        self.pending_message_mutations.remove(&chat_id);
        self.chat_members.remove(&chat_id);
        self.messages_by_chat.remove(&chat_id);
        self.history_loaded_chats.remove(&chat_id);
        self.has_older_by_chat.remove(&chat_id);
        self.has_newer_by_chat.remove(&chat_id);
        self.active_calls_by_chat.remove(&chat_id);
        self.typing_by_chat.remove(&chat_id);
        self.outbox.retain(|entry| entry.chat_id != chat_id);
        if self.selected_chat_id == Some(chat_id) {
            self.selected_chat_id = None;
        }
        self.bump_revision();
    }

    /// Removes a single attachment from `pending_uploads` by ID.
    /// Returns `true` if at least one entry was removed.
    pub fn remove_pending_upload(&mut self, attachment_id: Uuid) -> bool {
        let before = self.pending_uploads.len();
        self.pending_uploads.retain(|att| att.id != attachment_id);
        let removed = self.pending_uploads.len() != before;
        if removed {
            self.bump_revision();
        }
        removed
    }

    /// Replaces the message slice for `chat_id` after `GET /chats/{id}/messages` resync.
    pub fn replace_chat_messages(&mut self, chat_id: Uuid, page: MessagesPageResponse) {
        let mut msgs = page.messages;
        msgs.sort_by_key(|m| m.seq);
        msgs.dedup_by(|a, b| {
            a.id == b.id
                || (a.client_msg_id == b.client_msg_id
                    && a.sender_id == b.sender_id
                    && a.chat_id == b.chat_id)
        });

        if let Some(chat_pending) = self.pending_message_mutations.get_mut(&chat_id) {
            for msg in &mut msgs {
                if let Some(pending) = chat_pending.remove(&msg.id) {
                    apply_pending_mutation_to_message(msg, pending);
                }
            }
            if chat_pending.is_empty() {
                self.pending_message_mutations.remove(&chat_id);
            }
        }

        let my_id = self.me.as_ref().map(|u| u.id);
        let delivered_client_ids: HashSet<Uuid> = msgs
            .iter()
            .filter(|m| my_id.is_none_or(|me| m.sender_id == me))
            .map(|m| m.client_msg_id)
            .collect();
        self.outbox.retain(|entry| {
            !(entry.chat_id == chat_id && delivered_client_ids.contains(&entry.client_msg_id))
        });

        let head_update = self.chats.get(&chat_id).and_then(|chat| {
            let max_seq = msgs.last()?.seq;
            if max_seq <= chat.last_msg_seq {
                return None;
            }
            let added_unread = msgs
                .iter()
                .filter(|m| {
                    m.seq > chat.last_msg_seq
                        && m.seq > chat.last_read_seq
                        && m.deleted_at.is_none()
                        && my_id != Some(m.sender_id)
                })
                .count() as u64;
            let latest_non_deleted = if page.has_more_after {
                None
            } else {
                msgs.iter().rev().find(|m| m.deleted_at.is_none()).cloned()
            };
            Some((max_seq, added_unread, latest_non_deleted))
        });

        let head_preview = head_update.as_ref().and_then(|(_, _, latest)| {
            latest
                .as_ref()
                .map(|m| (self.format_chat_message_preview(chat_id, m), m.created_at))
        });

        if let Some((max_seq, added_unread, _)) = head_update
            && let Some(chat) = self.chats.get_mut(&chat_id)
        {
            chat.last_msg_seq = max_seq;
            chat.unread_count = chat.unread_count.saturating_add(added_unread);
            if let Some((preview, created_at)) = head_preview {
                chat.last_message_preview = Some(preview);
                chat.last_message_at = Some(created_at);
            }
        }

        self.messages_by_chat.insert(chat_id, msgs);
        self.history_loaded_chats.insert(chat_id);
        self.has_older_by_chat.insert(chat_id, page.has_more_before);
        self.has_newer_by_chat.insert(chat_id, page.has_more_after);
        self.bump_revision();
    }

    /// Enqueues an optimistic outbox message if not already present in outbox or timeline.
    pub fn enqueue_outbox(&mut self, entry: OutboxEntry) {
        let my_id = self.me.as_ref().map(|u| u.id);
        let already_in_timeline = self
            .messages_by_chat
            .get(&entry.chat_id)
            .is_some_and(|msgs| {
                msgs.iter().any(|m| {
                    m.client_msg_id == entry.client_msg_id
                        && m.chat_id == entry.chat_id
                        && my_id.is_none_or(|me| m.sender_id == me)
                })
            });
        let already_in_outbox = self
            .outbox
            .iter()
            .any(|o| o.client_msg_id == entry.client_msg_id);

        if !already_in_timeline && !already_in_outbox {
            self.outbox.push(entry);
            self.bump_revision();
        }
    }

    /// Records a confirmed message from HTTP `POST /messages` response, deduplicating against
    /// any WS `MessageCreated` that may have arrived earlier.
    pub fn on_send_message_ack(&mut self, message: MessageDto) {
        self.upsert_message(message.chat_id, None, message);
    }

    /// Marks an outbox entry as failed if it was not already confirmed via WS.
    pub fn on_send_message_failed(&mut self, client_msg_id: Uuid, error: String, retryable: bool) {
        if let Some(entry) = self
            .outbox
            .iter_mut()
            .find(|o| o.client_msg_id == client_msg_id)
        {
            entry.status = OutboxStatus::Failed { error, retryable };
            self.bump_revision();
        }
    }

    /// Returns the next retryable failed outbox entry in FIFO order, if any.
    #[must_use]
    pub fn next_retryable_outbox_entry(&self) -> Option<&OutboxEntry> {
        self.outbox.iter().find(|entry| entry.is_retryable())
    }

    /// Marks an outbox entry as `Sending` and returns a cloned copy for dispatch.
    pub fn mark_outbox_sending(&mut self, client_msg_id: Uuid) -> Option<OutboxEntry> {
        let entry = self
            .outbox
            .iter_mut()
            .find(|o| o.client_msg_id == client_msg_id)?;
        entry.status = OutboxStatus::Sending;
        let cloned = entry.clone();
        self.bump_revision();
        Some(cloned)
    }

    /// Applies custom in-memory cache byte budgets (for example mobile profiles).
    pub fn configure_cache_limits(
        &mut self,
        decoded_image_bytes: usize,
        gif_compact_bytes: usize,
        gif_animated_bytes: usize,
        avatar_image_bytes: usize,
    ) {
        self.decoded_images.set_max_bytes(decoded_image_bytes);
        self.gif_previews
            .set_byte_limits(gif_compact_bytes, gif_animated_bytes);
        self.avatar_images.set_max_bytes(avatar_image_bytes);
    }

    /// Returns the configured byte budget for [`DecodedImageLru`].
    #[must_use]
    pub const fn decoded_image_max_bytes(&self) -> usize {
        self.decoded_images.max_bytes
    }

    /// Releases unpinned in-memory media caches in response to OS memory pressure.
    pub fn trim_memory(
        &mut self,
        level: MemoryTrimLevel,
        pinned_image_ids: &HashSet<Uuid>,
        pinned_avatar_ids: &HashSet<Uuid>,
    ) {
        match level {
            MemoryTrimLevel::Moderate => {
                self.gif_previews.clear_animated();
                self.decoded_images.trim_unpinned(pinned_image_ids);
            }
            MemoryTrimLevel::Critical => {
                self.gif_previews.clear();
                self.decoded_images.trim_unpinned(pinned_image_ids);
                self.avatar_images.trim_unpinned(pinned_avatar_ids);
            }
        }
        self.bump_revision();
    }

    /// Inserts a decoded full-resolution image into the bounded in-memory LRU,
    /// clearing any `is_preview` marker for `attachment_id`.
    /// Returns `false` if the image exceeds the configured byte budget and was not stored.
    pub fn cache_decoded_image(&mut self, attachment_id: Uuid, image: Arc<DecodedRgba>) -> bool {
        let inserted = self.decoded_images.insert(attachment_id, image);
        if inserted {
            self.bump_revision();
        }
        inserted
    }

    /// Inserts a decoded 480 px preview into the bounded in-memory LRU marked as preview-only,
    /// so fullscreen lightbox/media viewer knows to request the original attachment.
    pub fn cache_decoded_image_preview(
        &mut self,
        attachment_id: Uuid,
        image: Arc<DecodedRgba>,
    ) -> bool {
        let inserted = self.decoded_images.insert_preview(attachment_id, image);
        if inserted {
            self.bump_revision();
        }
        inserted
    }

    /// Inserts a static first-frame preview into the decoded image LRU marked as `degraded`,
    /// so UI can render frame 0 immediately while Phase 2 full animation decoding finishes.
    pub fn cache_decoded_image_degraded(
        &mut self,
        attachment_id: Uuid,
        image: Arc<DecodedRgba>,
    ) -> bool {
        let inserted = self.decoded_images.insert_degraded(attachment_id, image);
        if inserted {
            self.bump_revision();
        }
        inserted
    }

    /// Looks up a decoded image in the in-memory LRU, updating its recency.
    pub fn get_decoded_image(&mut self, attachment_id: Uuid) -> Option<Arc<DecodedRgba>> {
        self.decoded_images.get(attachment_id)
    }

    /// Returns `true` when `attachment_id` is present in the decoded image cache (full or degraded).
    #[must_use]
    pub(crate) fn has_decoded_image(&self, attachment_id: Uuid) -> bool {
        self.decoded_images.contains(attachment_id)
    }

    /// Returns `true` when `attachment_id` is present in the decoded image cache and NOT degraded.
    #[must_use]
    pub(crate) fn has_full_decoded_image(&self, attachment_id: Uuid) -> bool {
        self.decoded_images.has_full(attachment_id)
    }

    /// Returns `true` when `attachment_id` is present in the decoded image cache as the full
    /// original (neither degraded nor a 480 px preview).
    #[must_use]
    pub(crate) fn has_full_original_decoded_image(&self, attachment_id: Uuid) -> bool {
        self.decoded_images.has_full_original(attachment_id)
    }

    /// Returns `true` when `attachment_id` is currently cached only as a 480 px preview.
    #[must_use]
    pub fn is_decoded_image_preview(&self, attachment_id: Uuid) -> bool {
        self.decoded_images.is_preview(attachment_id)
    }

    /// Returns the number of cached decoded images.
    #[must_use]
    pub fn decoded_image_count(&self) -> usize {
        self.decoded_images.entries.len()
    }

    /// Looks up the cached GIF/sticker preview state for `key`.
    #[must_use]
    pub fn gif_preview_state(&self, key: &str) -> GifPreviewState {
        self.gif_previews.state(key)
    }

    /// Returns the Level 1 compressed bytes for `key`, if available for animation promotion.
    #[must_use]
    pub fn gif_preview_compressed(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.gif_previews.get_compressed(key)
    }

    /// Marks `key` as `Loading` in the GIF preview cache.
    pub fn set_gif_preview_loading(&mut self, key: String) {
        self.gif_previews.set_loading(key);
        self.bump_revision();
    }

    /// Marks `key` as `Failed` in the GIF preview cache (without overwriting a ready entry).
    pub fn set_gif_preview_failed(&mut self, key: String, message: String) {
        self.gif_previews.set_failed(key, message);
        self.bump_revision();
    }

    /// Inserts a Level 1 compact GIF/sticker preview (compressed bytes + first frame).
    pub fn insert_gif_preview_compact(
        &mut self,
        key: String,
        compressed_bytes: Arc<Vec<u8>>,
        first_frame: Arc<DecodedRgba>,
        is_animated: bool,
    ) {
        self.gif_previews
            .insert_compact(key, compressed_bytes, first_frame, is_animated);
        self.bump_revision();
    }

    /// Inserts a Level 2 fully decoded animated GIF preview.
    pub fn insert_gif_preview_animated(&mut self, key: String, decoded: Arc<DecodedRgba>) {
        self.gif_previews.insert_animated(key, decoded);
        self.bump_revision();
    }

    /// Returns the number of cached GIF preview entries.
    #[must_use]
    pub fn gif_preview_count(&self) -> usize {
        self.gif_previews.len()
    }

    /// Returns `true` if a decoded avatar for `(user_id, avatar_hash)` is cached in memory.
    #[must_use]
    pub fn has_avatar_image(&self, user_id: Uuid, avatar_hash: &str) -> bool {
        self.avatar_images.contains(user_id, avatar_hash)
    }

    /// Inserts a decoded user avatar into the bounded in-memory LRU cache.
    pub fn insert_avatar_image(
        &mut self,
        user_id: Uuid,
        avatar_hash: String,
        image: Arc<DecodedRgba>,
    ) {
        self.avatar_images.insert(user_id, avatar_hash, image);
        self.bump_revision();
    }

    /// Applies an updated `UserDto` for the current user across `me`, `directory_users`,
    /// and all cached `chat_members`.
    pub fn apply_me_updated(&mut self, user: UserDto) {
        if let Some(existing) = self.directory_users.iter_mut().find(|u| u.id == user.id) {
            existing.username = user.username.clone();
            existing.display_name = user.display_name.clone();
            existing.kind = user.kind;
            existing.avatar_hash = user.avatar_hash.clone();
        }
        for members in self.chat_members.values_mut() {
            for member in members {
                if member.user_id == user.id {
                    member.username = user.username.clone();
                    member.display_name = user.display_name.clone();
                    member.kind = user.kind;
                    member.avatar_hash = user.avatar_hash.clone();
                }
            }
        }
        for chat in self.chats.values_mut() {
            if chat.kind == ChatKind::Dm && chat.peer_user_id == Some(user.id) {
                chat.title = user.display_name.clone();
            }
        }
        self.me = Some(user);
        self.bump_revision();
    }

    /// Returns the total unread count across all chats.
    #[must_use]
    pub fn total_unread_count(&self) -> u64 {
        self.chats.values().map(|c| c.unread_count).sum()
    }

    /// Applies an event produced by [`crate::ws_sync::WsSyncClient`].
    pub fn apply_ws_sync_event(&mut self, event: WsSyncEvent) {
        match event {
            WsSyncEvent::StateChanged(ws_state) => {
                let reconnected = ws_state == WsConnectionState::Connected
                    && self.ws_state != WsConnectionState::Connected;
                self.ws_state = ws_state;
                if reconnected {
                    self.attachment_states
                        .retain(|_, st| !matches!(st, AttachmentLoadState::Failed(_)));
                }
                self.bump_revision();
            }
            WsSyncEvent::HelloAck {
                chats,
                online_user_ids,
                active_calls,
                removed_chat_ids,
                resync_chat_ids: _,
            } => {
                let server_ids: HashSet<Uuid> = chats.iter().map(|c| c.chat_id).collect();
                let mut to_remove: HashSet<Uuid> = removed_chat_ids.into_iter().collect();
                for &id in self.chats.keys() {
                    if !server_ids.contains(&id) {
                        to_remove.insert(id);
                    }
                }
                for &id in self.chat_cursors.keys() {
                    if !server_ids.contains(&id) {
                        to_remove.insert(id);
                    }
                }
                for removed in to_remove {
                    self.remove_chat(removed);
                }
                self.online_user_ids = online_user_ids.into_iter().collect();
                self.refresh_dm_presence();

                self.active_calls_by_chat.clear();
                for call in active_calls {
                    self.active_calls_by_chat.insert(call.chat_id, call);
                }

                for summary in chats {
                    self.unread_snapshot_event_seq
                        .insert(summary.chat_id, summary.last_event_seq);
                    if let Some(chat) = self.chats.get_mut(&summary.chat_id) {
                        chat.last_msg_seq = summary.last_msg_seq;
                        chat.unread_count = summary.unread_count;
                        if summary.unread_count == 0 {
                            chat.last_read_seq = chat.last_read_seq.max(summary.last_msg_seq);
                        }
                        chat.active_call_id = self
                            .active_calls_by_chat
                            .get(&summary.chat_id)
                            .map(|c| c.id);
                    }
                }
                self.bump_revision();
            }
            WsSyncEvent::ChatsReloaded(chats) => {
                self.replace_chats(chats);
            }
            WsSyncEvent::MessagesResynced {
                chat_id,
                synced_event_seq,
                page,
            } => {
                self.replace_chat_messages(chat_id, page);
                self.chat_cursors.insert(chat_id, synced_event_seq);
            }
            WsSyncEvent::Frame(frame) => {
                self.apply_server_ws_frame(frame);
            }
            WsSyncEvent::ResyncError(err) | WsSyncEvent::ProtocolError(err) => {
                self.set_status_banner(Some(err));
            }
            WsSyncEvent::AuthFailed(err) => {
                self.auth_error = Some(err);
                self.ws_state = WsConnectionState::Disconnected;
                self.bump_revision();
            }
            WsSyncEvent::PingTimeout => {}
        }
    }

    /// Applies a single decoded [`ServerWsFrame`] to local state.
    pub fn apply_server_ws_frame(&mut self, frame: ServerWsFrame) {
        match frame {
            ServerWsFrame::MessageCreated {
                chat_id,
                event_seq,
                message,
            } => {
                if let Some(users) = self.typing_by_chat.get_mut(&chat_id) {
                    users.remove(&message.sender_id);
                    if users.is_empty() {
                        self.typing_by_chat.remove(&chat_id);
                    }
                }
                self.upsert_message(chat_id, Some(event_seq), *message);
            }
            ServerWsFrame::MessageEdited {
                chat_id,
                event_seq,
                message_id,
                body,
                edited_at,
            } => {
                self.advance_cursor(chat_id, event_seq);
                let at_chat_head = self.is_loaded_at_chat_head(chat_id);
                let mut found = false;
                let updated_latest = if let Some(msgs) = self.messages_by_chat.get_mut(&chat_id)
                    && let Some(msg) = msgs.iter_mut().find(|m| m.id == message_id)
                {
                    found = true;
                    if msg.deleted_at.is_none()
                        && msg.edited_at.is_none_or(|prev| edited_at >= prev)
                    {
                        msg.body = body.clone();
                        msg.edited_at = Some(edited_at);
                        if at_chat_head
                            && msgs
                                .iter()
                                .rev()
                                .find(|m| m.deleted_at.is_none())
                                .is_some_and(|m| m.id == message_id)
                        {
                            msgs.iter().find(|m| m.id == message_id).cloned()
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if !found {
                    self.record_pending_message_edit(chat_id, message_id, body, edited_at);
                }
                if let Some(latest_msg) = updated_latest {
                    let preview = self.format_chat_message_preview(chat_id, &latest_msg);
                    if let Some(chat) = self.chats.get_mut(&chat_id) {
                        chat.last_message_preview = Some(preview);
                    }
                }
                self.bump_revision();
            }
            ServerWsFrame::MessageDeleted {
                chat_id,
                event_seq,
                message_id,
                deleted_at,
            } => {
                self.advance_cursor(chat_id, event_seq);
                let at_chat_head = self.is_loaded_at_chat_head(chat_id);
                let my_id = self.me.as_ref().map(|u| u.id);
                let snapshot_event_seq = self
                    .unread_snapshot_event_seq
                    .get(&chat_id)
                    .copied()
                    .unwrap_or(0);
                let mut found = false;
                let mut deleted_unread_candidate: Option<i64> = None;
                let new_latest = if let Some(msgs) = self.messages_by_chat.get_mut(&chat_id) {
                    let was_latest_non_deleted = msgs
                        .iter()
                        .rev()
                        .find(|m| m.deleted_at.is_none())
                        .is_some_and(|m| m.id == message_id);
                    if let Some(msg) = msgs.iter_mut().find(|m| m.id == message_id) {
                        found = true;
                        let was_deleted = msg.deleted_at.is_some();
                        let is_own = my_id == Some(msg.sender_id);
                        if !was_deleted && !is_own && event_seq > snapshot_event_seq {
                            deleted_unread_candidate = Some(msg.seq);
                        }
                        msg.body.clear();
                        msg.attachments.clear();
                        msg.reactions.clear();
                        if msg.deleted_at.is_none() {
                            msg.deleted_at = Some(deleted_at);
                        }
                        if at_chat_head && was_latest_non_deleted {
                            Some(msgs.iter().rev().find(|m| m.deleted_at.is_none()).cloned())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if !found {
                    self.record_pending_message_delete(chat_id, message_id, deleted_at);
                }
                if let Some(msg_seq) = deleted_unread_candidate
                    && let Some(chat) = self.chats.get_mut(&chat_id)
                    && msg_seq > chat.last_read_seq
                {
                    chat.unread_count = chat.unread_count.saturating_sub(1);
                }
                if let Some(fallback_msg) = new_latest {
                    let next_preview = fallback_msg
                        .as_ref()
                        .map(|m| self.format_chat_message_preview(chat_id, m));
                    let next_at = fallback_msg.as_ref().map(|m| m.created_at);
                    if let Some(chat) = self.chats.get_mut(&chat_id) {
                        chat.last_message_preview = next_preview;
                        chat.last_message_at = next_at;
                    }
                }
                self.bump_revision();
            }
            ServerWsFrame::ReactionAdded {
                chat_id,
                event_seq,
                message_id,
                user_id,
                emoji,
            } => {
                self.advance_cursor(chat_id, event_seq);
                if let Some(msgs) = self.messages_by_chat.get_mut(&chat_id)
                    && let Some(msg) = msgs.iter_mut().find(|m| m.id == message_id)
                {
                    if let Some(reaction) = msg.reactions.iter_mut().find(|r| r.emoji == emoji) {
                        if !reaction.user_ids.contains(&user_id) {
                            reaction.user_ids.push(user_id);
                        }
                    } else {
                        msg.reactions.push(ReactionDto {
                            emoji,
                            user_ids: vec![user_id],
                        });
                    }
                }
                self.bump_revision();
            }
            ServerWsFrame::ReactionRemoved {
                chat_id,
                event_seq,
                message_id,
                user_id,
                emoji,
            } => {
                self.advance_cursor(chat_id, event_seq);
                if let Some(msgs) = self.messages_by_chat.get_mut(&chat_id)
                    && let Some(msg) = msgs.iter_mut().find(|m| m.id == message_id)
                {
                    if let Some(reaction) = msg.reactions.iter_mut().find(|r| r.emoji == emoji) {
                        reaction.user_ids.retain(|&u| u != user_id);
                    }
                    msg.reactions.retain(|r| !r.user_ids.is_empty());
                }
                self.bump_revision();
            }
            ServerWsFrame::ChatUpdated {
                chat_id,
                event_seq,
                title,
            } => {
                self.advance_cursor(chat_id, event_seq);
                if let Some(chat) = self.chats.get_mut(&chat_id) {
                    chat.raw_title = title.clone();
                    if let Some(t) = title {
                        chat.title = t;
                    }
                }
                self.bump_revision();
            }
            ServerWsFrame::ChatMemberChanged {
                chat_id,
                event_seq,
                user_id,
                change,
                role,
            } => {
                self.advance_cursor(chat_id, event_seq);
                let is_me = self.me.as_ref().is_some_and(|u| u.id == user_id);
                match change {
                    ChatMemberChangeKind::Removed | ChatMemberChangeKind::Left => {
                        if is_me {
                            self.remove_chat(chat_id);
                            return;
                        }
                        if let Some(members) = self.chat_members.get_mut(&chat_id) {
                            members.retain(|m| m.user_id != user_id);
                            if let Some(chat) = self.chats.get_mut(&chat_id) {
                                chat.member_count = members.len();
                            }
                        }
                    }
                    ChatMemberChangeKind::RoleChanged => {
                        if let Some(new_role) = role {
                            if let Some(members) = self.chat_members.get_mut(&chat_id)
                                && let Some(member) =
                                    members.iter_mut().find(|m| m.user_id == user_id)
                            {
                                member.role = new_role;
                            }
                            if is_me && let Some(chat) = self.chats.get_mut(&chat_id) {
                                chat.my_role = Some(new_role);
                            }
                        }
                    }
                    ChatMemberChangeKind::Added => {
                        let already_present = self
                            .chat_members
                            .get(&chat_id)
                            .is_some_and(|members| members.iter().any(|m| m.user_id == user_id));
                        if !already_present && let Some(chat) = self.chats.get_mut(&chat_id) {
                            chat.member_count = chat.member_count.saturating_add(1);
                        }
                    }
                }
                self.bump_revision();
            }
            ServerWsFrame::ChatCreated { chat } => {
                let my_id = self.me.as_ref().map(|u| u.id);
                let chat_id = chat.id;
                self.chat_cursors
                    .entry(chat_id)
                    .or_insert(chat.last_event_seq);
                self.unread_snapshot_event_seq
                    .insert(chat_id, chat.last_event_seq);
                self.chat_members.insert(chat_id, chat.members.clone());
                let summary = chat_dto_to_summary(&chat, my_id, &self.online_user_ids);
                self.chats.insert(chat_id, summary);
                if !self.chat_order.contains(&chat_id) {
                    self.chat_order.insert(0, chat_id);
                }
                self.bump_revision();
            }
            ServerWsFrame::ReadReceipt {
                chat_id,
                last_read_seq,
                unread_count,
            } => {
                if let Some(chat) = self.chats.get_mut(&chat_id) {
                    chat.last_read_seq = chat.last_read_seq.max(last_read_seq);
                    chat.unread_count = unread_count;
                }
                self.bump_revision();
            }
            ServerWsFrame::PresenceChanged {
                user_id,
                online,
                last_seen_at,
            } => {
                if online {
                    self.online_user_ids.insert(user_id);
                } else {
                    self.online_user_ids.remove(&user_id);
                }
                for user in &mut self.directory_users {
                    if user.id == user_id {
                        user.online = online;
                        user.last_seen_at = last_seen_at;
                    }
                }
                for members in self.chat_members.values_mut() {
                    for member in members {
                        if member.user_id == user_id {
                            member.online = online;
                            member.last_seen_at = last_seen_at;
                        }
                    }
                }
                self.refresh_dm_presence();
                self.bump_revision();
            }
            ServerWsFrame::CallRinging { call } | ServerWsFrame::CallUpdated { call, .. } => {
                let chat_id = call.chat_id;
                let call_id = call.id;
                self.active_calls_by_chat.insert(chat_id, *call);
                if let Some(chat) = self.chats.get_mut(&chat_id) {
                    chat.active_call_id = Some(call_id);
                }
                self.bump_revision();
            }
            ServerWsFrame::CallEnded { chat_id, .. } => {
                self.active_calls_by_chat.remove(&chat_id);
                if let Some(chat) = self.chats.get_mut(&chat_id) {
                    chat.active_call_id = None;
                }
                self.bump_revision();
            }
            ServerWsFrame::Error { error } => {
                self.set_status_banner(Some(error.to_string()));
            }
            ServerWsFrame::Typing { chat_id, user_id } => {
                self.record_typing_at(chat_id, user_id, Instant::now());
            }
            ServerWsFrame::UserUpdated { user } => {
                if let Some(existing) = self.directory_users.iter_mut().find(|u| u.id == user.id) {
                    *existing = user.clone();
                } else {
                    self.directory_users.push(user.clone());
                }
                for members in self.chat_members.values_mut() {
                    for member in members {
                        if member.user_id == user.id {
                            member.username = user.username.clone();
                            member.display_name = user.display_name.clone();
                            member.kind = user.kind;
                            member.avatar_hash = user.avatar_hash.clone();
                        }
                    }
                }
                for chat in self.chats.values_mut() {
                    if chat.kind == ChatKind::Dm && chat.peer_user_id == Some(user.id) {
                        chat.title = user.display_name.clone();
                    }
                }
                if let Some(me) = self.me.as_mut()
                    && me.id == user.id
                {
                    me.username = user.username.clone();
                    me.display_name = user.display_name.clone();
                    me.kind = user.kind;
                    me.avatar_hash = user.avatar_hash.clone();
                }
                self.bump_revision();
            }
            ServerWsFrame::HelloAck { .. }
            | ServerWsFrame::Pong { .. }
            | ServerWsFrame::SessionRevoked { .. }
            | ServerWsFrame::CallPeerTelemetry { .. }
            | ServerWsFrame::CallRemoteAudioControl { .. } => {}
        }
    }

    /// Merges resolved link previews into the bounded in-memory cache with FIFO eviction.
    /// Returns `true` if at least one preview was inserted or updated.
    pub fn apply_link_previews(&mut self, previews: Vec<LinkPreviewDto>) -> bool {
        let mut changed = false;
        for preview in previews {
            if self.link_previews.get(&preview.url) == Some(&preview) {
                continue;
            }
            if !self.link_previews.contains_key(&preview.url) {
                while self.link_previews.len() >= MAX_LINK_PREVIEW_CACHE_ENTRIES {
                    if let Some(oldest_url) = self.link_preview_order.pop_front() {
                        self.link_previews.remove(&oldest_url);
                    } else {
                        self.link_previews.clear();
                        break;
                    }
                }
                self.link_preview_order.push_back(preview.url.clone());
            }
            self.link_previews.insert(preview.url.clone(), preview);
            changed = true;
        }
        if changed {
            self.bump_revision();
        }
        changed
    }

    /// Records a typing indicator for `user_id` in `chat_id` at `now` (ignoring own user).
    pub fn record_typing_at(&mut self, chat_id: Uuid, user_id: Uuid, now: Instant) {
        if self.me.as_ref().is_some_and(|u| u.id == user_id) {
            return;
        }
        self.typing_by_chat
            .entry(chat_id)
            .or_default()
            .insert(user_id, now);
        self.bump_revision();
    }

    /// Removes typing indicators older than [`TYPING_TTL`].
    /// Returns `true` if any entries were removed.
    pub fn prune_expired_typing(&mut self, now: Instant) -> bool {
        let mut removed = false;
        self.typing_by_chat.retain(|_, users| {
            let before = users.len();
            users.retain(|_, &mut started_at| {
                now.saturating_duration_since(started_at) < TYPING_TTL
            });
            if users.len() != before {
                removed = true;
            }
            !users.is_empty()
        });
        if removed {
            self.bump_revision();
        }
        removed
    }

    /// Returns the earliest [`Instant`] at which an active typing indicator will expire.
    #[must_use]
    pub fn next_typing_expiry(&self) -> Option<Instant> {
        self.typing_by_chat
            .values()
            .flat_map(|users| users.values().copied())
            .min()
            .and_then(|earliest| earliest.checked_add(TYPING_TTL))
    }

    fn resolve_typing_display_name(&self, chat_id: Uuid, user_id: Uuid) -> String {
        self.chat_members
            .get(&chat_id)
            .and_then(|members| members.iter().find(|m| m.user_id == user_id))
            .map(|m| m.display_name.clone())
            .or_else(|| {
                self.directory_users
                    .iter()
                    .find(|u| u.id == user_id)
                    .map(|u| u.display_name.clone())
            })
            .unwrap_or_else(|| "Пользователь".to_string())
    }

    /// Returns the effective local VAD threshold from saved settings.
    #[must_use]
    pub fn effective_vad_threshold_db(&self) -> f32 {
        crate::call_fsm::sanitize_vad_threshold(self.settings.vad_threshold)
    }

    /// Returns the effective local microphone gain from saved settings.
    #[must_use]
    pub fn effective_mic_gain(&self) -> f32 {
        crate::call_fsm::sanitize_audio_gain(self.settings.mic_gain)
    }

    /// Populates `rtt_ms`, `vad_threshold_db`, `mic_gain` (and own `local_volume`) on `participants`
    /// using current local state and [`PEER_TELEMETRY_TTL`]-checked peer telemetry.
    pub fn apply_peer_telemetry_to_participants(
        &self,
        participants: &mut [CallParticipantView],
        now: Instant,
    ) {
        let my_id = self.me.as_ref().map(|u| u.id);
        let local_rtt = self.connection_quality.rtt_ms;
        let eff_vad = self.effective_vad_threshold_db();
        let eff_gain = self.effective_mic_gain();
        apply_telemetry_to_participants_inner(
            my_id,
            local_rtt,
            eff_vad,
            eff_gain,
            &self.peer_telemetry,
            participants,
            now,
        );
    }

    /// Refreshes telemetry fields on `self.active_call.participants` in place.
    pub fn refresh_active_call_participant_telemetry(&mut self, now: Instant) {
        let my_id = self.me.as_ref().map(|u| u.id);
        let local_rtt = self.connection_quality.rtt_ms;
        let eff_vad = self.effective_vad_threshold_db();
        let eff_gain = self.effective_mic_gain();
        if let Some(active) = self.active_call.as_mut() {
            apply_telemetry_to_participants_inner(
                my_id,
                local_rtt,
                eff_vad,
                eff_gain,
                &self.peer_telemetry,
                &mut active.participants,
                now,
            );
        }
    }

    /// Records per-peer telemetry received over WebSocket at `now` and refreshes active call views.
    pub fn record_peer_telemetry_at(
        &mut self,
        user_id: Uuid,
        rtt_ms: Option<u32>,
        vad_threshold_db: Option<f32>,
        mic_gain: Option<f32>,
        now: Instant,
    ) {
        self.peer_telemetry.insert(
            user_id,
            PeerTelemetryEntry {
                rtt_ms,
                vad_threshold_db,
                mic_gain,
                updated_at: now,
            },
        );
        self.refresh_active_call_participant_telemetry(now);
        self.bump_revision();
    }

    /// Optimistically updates a peer's `vad_threshold_db`/`mic_gain` after an admin audio-control call.
    pub fn apply_admin_remote_audio_optimistic(
        &mut self,
        target_user_id: Uuid,
        vad_threshold_db: Option<f32>,
        mic_gain: Option<f32>,
        now: Instant,
    ) {
        let entry = self
            .peer_telemetry
            .entry(target_user_id)
            .or_insert(PeerTelemetryEntry {
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
                updated_at: now,
            });
        if let Some(vad) = vad_threshold_db {
            entry.vad_threshold_db = Some(vad);
        }
        if let Some(gain) = mic_gain {
            entry.mic_gain = Some(gain);
        }
        self.refresh_active_call_participant_telemetry(now);
        self.bump_revision();
    }

    /// Clears stale peer `rtt_ms` entries older than [`PEER_TELEMETRY_TTL`].
    /// Returns `true` if any peer RTT expired.
    pub fn prune_expired_peer_rtt(&mut self, now: Instant) -> bool {
        let mut expired = false;
        for entry in self.peer_telemetry.values_mut() {
            if entry.rtt_ms.is_some()
                && now.saturating_duration_since(entry.updated_at) > PEER_TELEMETRY_TTL
            {
                entry.rtt_ms = None;
                expired = true;
            }
        }
        if expired {
            self.refresh_active_call_participant_telemetry(now);
            self.bump_revision();
        }
        expired
    }

    /// Returns the earliest [`Instant`] at which a peer RTT entry will expire past [`PEER_TELEMETRY_TTL`].
    #[must_use]
    pub fn next_peer_rtt_expiry(&self) -> Option<Instant> {
        self.active_call.as_ref()?;
        self.peer_telemetry
            .values()
            .filter(|entry| entry.rtt_ms.is_some())
            .map(|entry| entry.updated_at)
            .min()
            .and_then(|earliest| {
                earliest.checked_add(PEER_TELEMETRY_TTL + Duration::from_millis(1))
            })
    }

    /// Builds an immutable [`AppStateSnapshot`] for `rudis-ui`.
    #[must_use]
    pub fn snapshot(&self) -> AppStateSnapshot {
        self.snapshot_at(Instant::now())
    }

    /// Builds an immutable [`AppStateSnapshot`] evaluated at monotonic timestamp `now` (for testing).
    #[must_use]
    pub fn snapshot_at(&self, now: Instant) -> AppStateSnapshot {
        let chats: Vec<ChatSummaryView> = self
            .chat_order
            .iter()
            .filter_map(|id| self.chats.get(id).cloned())
            .collect();
        let messages = self
            .selected_chat_id
            .and_then(|id| self.messages_by_chat.get(&id).cloned())
            .unwrap_or_default();
        let has_older_messages = self
            .selected_chat_id
            .and_then(|id| self.has_older_by_chat.get(&id).copied())
            .unwrap_or(false);
        let has_newer_messages = self
            .selected_chat_id
            .and_then(|id| self.has_newer_by_chat.get(&id).copied())
            .unwrap_or(false);
        let outbox = self
            .outbox
            .iter()
            .filter(|o| self.selected_chat_id.is_none_or(|id| o.chat_id == id))
            .map(OutboxEntry::to_view)
            .collect();
        let my_id = self.me.as_ref().map(|u| u.id);
        let mut typing_users: HashMap<Uuid, Vec<String>> = HashMap::new();
        for (&chat_id, users) in &self.typing_by_chat {
            let mut names: Vec<String> = users
                .iter()
                .filter(|&(&uid, &started_at)| {
                    my_id != Some(uid) && now.saturating_duration_since(started_at) < TYPING_TTL
                })
                .map(|(&uid, _)| self.resolve_typing_display_name(chat_id, uid))
                .collect();
            if !names.is_empty() {
                names.sort();
                typing_users.insert(chat_id, names);
            }
        }
        let mut active_call = self.active_call.clone();
        if let Some(active) = active_call.as_mut() {
            self.apply_peer_telemetry_to_participants(&mut active.participants, now);
        }

        AppStateSnapshot {
            revision: self.revision,
            auth_phase: self.auth_phase,
            restoring_session: self.restoring_session,
            ws_state: self.ws_state,
            server_url: self.server_url.clone(),
            server_info: self.server_info.clone(),
            auth_error: self.auth_error.clone(),
            status_banner: self.status_banner.clone(),
            status_banner_seq: self.status_banner_seq,
            me: self.me.clone(),
            directory_users: self.directory_users.clone(),
            chats,
            chats_loaded: self.chats_loaded,
            selected_chat_id: self.selected_chat_id,
            chat_members: self.chat_members.clone(),
            messages,
            has_older_messages,
            has_newer_messages,
            outbox,
            pending_uploads: self.pending_uploads.clone(),
            search_results: self.search_results.clone(),
            around_seq: self.around_seq,
            decoded_images: self.decoded_images.as_map(),
            decoded_image_is_preview: self.decoded_images.preview_ids(),
            attachment_states: self.attachment_states.clone(),
            link_previews: self.link_previews.clone(),
            active_calls_by_chat: self.active_calls_by_chat.clone(),
            active_call,
            incoming_call: self.incoming_call.clone(),
            local_muted: self.local_muted,
            local_deafened: self.local_deafened,
            local_mic_level: self.local_mic_level,
            connection_quality: self.connection_quality.clone(),
            call_pipeline_telemetry: self.call_pipeline_telemetry.clone(),
            client_log_path: self.client_log_path.clone(),
            diagnostic_report_status: self.diagnostic_report_status.clone(),
            livekit_degraded: self.livekit_degraded,
            mic_test_active: self.mic_test_active,
            camera_preview_active: self.camera_preview_active,
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            cameras: Vec::new(),
            screen_sources: Vec::new(),
            screen_audio_sources: Vec::new(),
            global_hotkey_status: crate::traits::GlobalHotkeyBackendStatus::Unavailable,
            settings: self.settings.clone(),
            admin_overview: self.admin_overview.clone(),
            admin_telemetry: self.admin_telemetry.clone(),
            admin_telemetry_loading: self.admin_telemetry_loading,
            admin_telemetry_error: self.admin_telemetry_error.clone(),
            admin_telemetry_hours: self.admin_telemetry_hours,
            admin_invites: self.admin_invites.clone(),
            admin_users: self.admin_users.clone(),
            last_created_invite_plaintext: self.last_created_invite_plaintext.clone(),
            secret_store_warning: self.secret_store_warning.clone(),
            online_user_ids: self.online_user_ids.clone(),
            typing_users,
            update: self.update.clone(),
            gif_configured: self.gif_configured,
            gif_loading: self.gif_loading,
            gif_error: self.gif_error.clone(),
            gif_query: self.gif_query.clone(),
            gif_items: self.gif_items.clone(),
            gif_has_next: self.gif_has_next,
            gif_next_page: self.gif_next_page,
            gif_loading_more: self.gif_loading_more,
            gif_active_query: self.gif_active_query.clone(),
            gif_categories: self.gif_categories.clone(),
            gif_categories_loading: self.gif_categories_loading,
            gif_categories_loaded: self.gif_categories_loaded,
            gif_categories_error: self.gif_categories_error.clone(),
            gif_favorites: self.gif_favorites.clone(),
            gif_favorites_loaded: self.gif_favorites_loaded,
            gif_previews: self.gif_previews.snapshot_map(),
            sticker_configured: self.sticker_configured,
            sticker_items: self.sticker_items.clone(),
            sticker_loading: self.sticker_loading,
            sticker_loading_more: self.sticker_loading_more,
            sticker_has_next: self.sticker_has_next,
            sticker_next_page: self.sticker_next_page,
            sticker_error: self.sticker_error.clone(),
            sticker_active_query: self.sticker_active_query.clone(),
            avatar_images: self.avatar_images.snapshot_map(),
            avatar_uploading: self.avatar_uploading,
            avatar_error: self.avatar_error.clone(),
            is_suspended: self.is_suspended,
            active_audio_output: self.active_audio_output.clone(),
            media_cache_bytes: self.media_cache_bytes,
            network_mode_pref: self.settings.network_mode_pref,
            effective_network_mode: self.effective_network_mode,
            survival_video_status: self.survival_video_status,
            screen_audio_override: self.screen_audio_override,
            hw_h264_disabled: self.settings.hw_h264_disabled,
        }
    }

    fn persist_session_secret(&mut self, stored: &StoredSession, secret_store: &dyn SecretStore) {
        let Ok(bytes) = serde_json::to_vec(stored) else {
            self.secret_store_warning = Some(SECRET_STORE_WARNING.to_string());
            return;
        };
        match secret_store.save_secret(SESSION_SECRET_KEY, &bytes) {
            Ok(()) => {
                self.secret_store_warning = None;
            }
            Err(_) => {
                self.secret_store_warning = Some(SECRET_STORE_WARNING.to_string());
            }
        }
    }

    fn advance_cursor(&mut self, chat_id: Uuid, event_seq: i64) {
        let entry = self.chat_cursors.entry(chat_id).or_insert(0);
        if event_seq > *entry {
            *entry = event_seq;
        }
    }

    fn format_chat_message_preview(&self, chat_id: Uuid, message: &MessageDto) -> String {
        let my_id = self.me.as_ref().map(|u| u.id);
        let is_own = my_id == Some(message.sender_id);
        let chat_kind = self
            .chats
            .get(&chat_id)
            .map_or(ChatKind::Dm, |chat| chat.kind);
        let sender_name = if is_own {
            None
        } else {
            self.chat_members
                .get(&chat_id)
                .and_then(|members| members.iter().find(|m| m.user_id == message.sender_id))
                .map(|m| m.display_name.as_str())
                .or_else(|| {
                    self.directory_users
                        .iter()
                        .find(|u| u.id == message.sender_id)
                        .map(|u| u.display_name.as_str())
                })
        };
        format_last_message_preview(message, chat_kind, my_id, sender_name)
    }

    fn is_loaded_at_chat_head(&self, chat_id: Uuid) -> bool {
        let has_newer = self
            .has_newer_by_chat
            .get(&chat_id)
            .copied()
            .unwrap_or(false);
        if has_newer {
            return false;
        }
        let Some(chat) = self.chats.get(&chat_id) else {
            return false;
        };
        if chat.last_msg_seq == 0 {
            return true;
        }
        self.messages_by_chat
            .get(&chat_id)
            .and_then(|msgs| msgs.last())
            .is_some_and(|last| last.seq >= chat.last_msg_seq)
    }

    fn record_pending_message_edit(
        &mut self,
        chat_id: Uuid,
        message_id: Uuid,
        body: String,
        edited_at: DateTime<Utc>,
    ) {
        let map = self.pending_message_mutations.entry(chat_id).or_default();
        if !map.contains_key(&message_id) && map.len() >= MAX_PENDING_MESSAGE_MUTATIONS_PER_CHAT {
            let evict_id = map.keys().next().copied();
            if let Some(evict_id) = evict_id {
                map.remove(&evict_id);
            }
        }
        let entry = map.entry(message_id).or_default();
        if entry.deleted_at.is_none()
            && entry
                .edited
                .as_ref()
                .is_none_or(|(_, prev_at)| edited_at >= *prev_at)
        {
            entry.edited = Some((body, edited_at));
        }
    }

    fn record_pending_message_delete(
        &mut self,
        chat_id: Uuid,
        message_id: Uuid,
        deleted_at: DateTime<Utc>,
    ) {
        let map = self.pending_message_mutations.entry(chat_id).or_default();
        if !map.contains_key(&message_id) && map.len() >= MAX_PENDING_MESSAGE_MUTATIONS_PER_CHAT {
            let evict_id = map.keys().next().copied();
            if let Some(evict_id) = evict_id {
                map.remove(&evict_id);
            }
        }
        let entry = map.entry(message_id).or_default();
        if entry.deleted_at.is_none() {
            entry.deleted_at = Some(deleted_at);
        }
        entry.edited = None;
    }

    fn upsert_message(&mut self, chat_id: Uuid, event_seq: Option<i64>, mut message: MessageDto) {
        if let Some(seq) = event_seq {
            self.advance_cursor(chat_id, seq);
        }

        if let Some(chat_pending) = self.pending_message_mutations.get_mut(&chat_id)
            && let Some(pending) = chat_pending.remove(&message.id)
        {
            apply_pending_mutation_to_message(&mut message, pending);
            if chat_pending.is_empty() {
                self.pending_message_mutations.remove(&chat_id);
            }
        }

        if self.me.as_ref().is_none_or(|u| u.id == message.sender_id) {
            self.outbox.retain(|entry| {
                !(entry.chat_id == chat_id && entry.client_msg_id == message.client_msg_id)
            });
        }

        let current_last_msg_seq = self.chats.get(&chat_id).map_or(0, |c| c.last_msg_seq);
        let msg_seq = message.seq;
        let msg_sender = message.sender_id;
        let my_id = self.me.as_ref().map(|u| u.id);
        let is_own = my_id == Some(msg_sender);
        let has_newer = self
            .has_newer_by_chat
            .get(&chat_id)
            .copied()
            .unwrap_or(false);

        let (is_new, effective_deleted, preview_source) = {
            let msgs = self.messages_by_chat.entry(chat_id).or_default();
            let existing_idx = msgs.iter().position(|m| {
                m.id == message.id
                    || (m.client_msg_id == message.client_msg_id
                        && m.sender_id == message.sender_id
                        && m.chat_id == message.chat_id)
            });

            if let Some(idx) = existing_idx {
                merge_message_monotonic(&mut msgs[idx], message);
                let deleted = msgs[idx].deleted_at.is_some();
                let preview_msg = if !deleted && msg_seq >= current_last_msg_seq {
                    Some(msgs[idx].clone())
                } else {
                    None
                };
                (false, deleted, preview_msg)
            } else {
                let deleted = message.deleted_at.is_some();
                let preview_msg = if !deleted && msg_seq >= current_last_msg_seq {
                    Some(message.clone())
                } else {
                    None
                };
                if !has_newer || msgs.last().is_some_and(|last| msg_seq <= last.seq) {
                    let insert_pos = msgs
                        .binary_search_by_key(&msg_seq, |m| m.seq)
                        .unwrap_or_else(|pos| pos);
                    msgs.insert(insert_pos, message);
                }
                (true, deleted, preview_msg)
            }
        };

        let msg_preview = preview_source.as_ref().map(|msg| {
            (
                self.format_chat_message_preview(chat_id, msg),
                msg.created_at,
            )
        });

        if let Some(chat) = self.chats.get_mut(&chat_id) {
            let advances_head = msg_seq > chat.last_msg_seq;
            if msg_seq > chat.last_msg_seq {
                chat.last_msg_seq = msg_seq;
            }
            if let Some((preview, created_at)) = msg_preview {
                chat.last_message_preview = Some(preview);
                chat.last_message_at = Some(created_at);
            }
            if is_new
                && !is_own
                && advances_head
                && msg_seq > chat.last_read_seq
                && !effective_deleted
            {
                chat.unread_count = chat.unread_count.saturating_add(1);
            }
        }
        self.bump_revision();
    }

    fn refresh_dm_presence(&mut self) {
        for chat in self.chats.values_mut() {
            if let Some(peer_id) = chat.peer_user_id {
                chat.peer_online = self.online_user_ids.contains(&peer_id);
            }
        }
    }
}

fn apply_pending_mutation_to_message(message: &mut MessageDto, pending: PendingMessageMutation) {
    if let Some(deleted_at) = pending.deleted_at {
        message.body.clear();
        message.attachments.clear();
        message.reactions.clear();
        if message.deleted_at.is_none() {
            message.deleted_at = Some(deleted_at);
        }
        return;
    }
    if message.deleted_at.is_some() {
        return;
    }
    if let Some((body, edited_at)) = pending.edited
        && message.edited_at.is_none_or(|cur| edited_at >= cur)
    {
        message.body = body;
        message.edited_at = Some(edited_at);
    }
}

fn merge_message_monotonic(existing: &mut MessageDto, incoming: MessageDto) {
    if existing.deleted_at.is_some() {
        existing.body.clear();
        existing.attachments.clear();
        existing.reactions.clear();
        return;
    }
    if let Some(deleted_at) = incoming.deleted_at {
        existing.body.clear();
        existing.attachments.clear();
        existing.reactions.clear();
        existing.deleted_at = Some(deleted_at);
        return;
    }

    let incoming_has_newer_or_equal_edit = match (existing.edited_at, incoming.edited_at) {
        (None, _) => true,
        (Some(cur), Some(inc)) => inc >= cur,
        (Some(_), None) => false,
    };
    if incoming_has_newer_or_equal_edit {
        existing.body = incoming.body;
        existing.edited_at = incoming.edited_at;
    }
    if existing.attachments.is_empty() && !incoming.attachments.is_empty() {
        existing.attachments = incoming.attachments;
    }
    if !incoming.reactions.is_empty() {
        existing.reactions = incoming.reactions;
    }
    if existing.reply_to_id.is_none() {
        existing.reply_to_id = incoming.reply_to_id;
    }
}

fn chat_dto_to_summary(
    chat: &ChatDto,
    my_id: Option<Uuid>,
    online_user_ids: &HashSet<Uuid>,
) -> ChatSummaryView {
    let my_role: Option<ChatMemberRole> = my_id.and_then(|me| {
        chat.members
            .iter()
            .find(|m| m.user_id == me)
            .map(|m| m.role)
    });

    let (title, peer_user_id, peer_online) = match chat.kind {
        ChatKind::Dm => {
            let peer = chat.members.iter().find(|m| Some(m.user_id) != my_id);
            match peer {
                Some(p) => (
                    p.display_name.clone(),
                    Some(p.user_id),
                    p.online || online_user_ids.contains(&p.user_id),
                ),
                None => (
                    chat.title.clone().unwrap_or_else(|| "DM".to_string()),
                    None,
                    false,
                ),
            }
        }
        ChatKind::Group => (
            chat.title.clone().unwrap_or_else(|| "Group".to_string()),
            None,
            false,
        ),
    };

    let last_message_preview = chat.last_message.as_ref().map(|m| {
        let sender_name = chat
            .members
            .iter()
            .find(|member| member.user_id == m.sender_id)
            .map(|member| member.display_name.as_str());
        format_last_message_preview(m, chat.kind, my_id, sender_name)
    });

    ChatSummaryView {
        id: chat.id,
        kind: chat.kind,
        title,
        raw_title: chat.title.clone(),
        peer_user_id,
        peer_online,
        member_count: chat.members.len(),
        my_role,
        last_msg_seq: chat.last_msg_seq,
        last_read_seq: chat.last_read_seq,
        unread_count: chat.unread_count,
        muted_until: chat.muted_until,
        last_message_preview,
        last_message_at: chat.last_message.as_ref().map(|m| m.created_at),
        active_call_id: chat.active_call.as_ref().map(|c| c.id),
    }
}

fn format_last_message_preview(
    message: &MessageDto,
    chat_kind: ChatKind,
    my_id: Option<Uuid>,
    sender_display_name: Option<&str>,
) -> String {
    if message.deleted_at.is_some() {
        return "Сообщение удалено".to_string();
    }

    let trimmed_body = message.body.trim();
    let content = if !trimmed_body.is_empty() {
        if trimmed_body.contains(['\n', '\r']) {
            trimmed_body
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            trimmed_body.to_string()
        }
    } else if let Some(first) = message.attachments.first() {
        if first.kind == AttachmentKind::Image || first.mime_type.starts_with("image/") {
            "Фото".to_string()
        } else {
            let name = first.original_filename.trim();
            if name.is_empty() {
                "Файл".to_string()
            } else {
                format!("Файл: {name}")
            }
        }
    } else {
        return String::new();
    };

    if my_id == Some(message.sender_id) {
        format!("Вы: {content}")
    } else if chat_kind == ChatKind::Group
        && let Some(name) = sender_display_name.map(str::trim).filter(|n| !n.is_empty())
    {
        format!("{name}: {content}")
    } else {
        content
    }
}

fn apply_telemetry_to_participants_inner(
    my_id: Option<Uuid>,
    local_rtt: Option<u32>,
    effective_vad_db: f32,
    effective_mic_gain: f32,
    peer_telemetry: &HashMap<Uuid, PeerTelemetryEntry>,
    participants: &mut [CallParticipantView],
    now: Instant,
) {
    for participant in participants {
        if my_id == Some(participant.user_id) {
            participant.rtt_ms = local_rtt;
            participant.vad_threshold_db = Some(effective_vad_db);
            participant.mic_gain = Some(effective_mic_gain);
            participant.local_volume = effective_mic_gain;
        } else if let Some(entry) = peer_telemetry.get(&participant.user_id) {
            let fresh = now.saturating_duration_since(entry.updated_at) <= PEER_TELEMETRY_TTL;
            participant.rtt_ms = if fresh { entry.rtt_ms } else { None };
            participant.vad_threshold_db = entry.vad_threshold_db;
            participant.mic_gain = entry.mic_gain;
        } else {
            participant.rtt_ms = None;
            participant.vad_threshold_db = None;
            participant.mic_gain = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::InMemorySecretStore;
    use chrono::Utc;
    use rudis_proto::UserKind;

    #[test]
    fn gif_preview_cache_evicts_oldest_above_limit() {
        let mut state = AppState::new();
        assert!(state.gif_configured);
        assert_eq!(state.gif_preview_count(), 0);

        for i in 0..(MAX_GIF_PREVIEW_COUNT + 5) {
            state.set_gif_preview_loading(format!("k{i}"));
        }
        assert_eq!(state.gif_preview_count(), MAX_GIF_PREVIEW_COUNT);
        assert_eq!(state.gif_preview_state("k0"), GifPreviewState::Idle);
        assert_eq!(state.gif_preview_state("k4"), GifPreviewState::Idle);
        assert_eq!(state.gif_preview_state("k5"), GifPreviewState::Loading);
        let last_key = format!("k{}", MAX_GIF_PREVIEW_COUNT + 4);
        assert_eq!(state.gif_preview_state(&last_key), GifPreviewState::Loading);

        let snap = state.snapshot();
        assert_eq!(snap.gif_previews.len(), MAX_GIF_PREVIEW_COUNT);
        assert!(snap.gif_configured);

        // Updating an existing key refreshes its recency and keeps size bounded.
        state.set_gif_preview_failed("k5".to_string(), "err".into());
        state.set_gif_preview_loading("k_extra".to_string());
        assert_eq!(state.gif_preview_count(), MAX_GIF_PREVIEW_COUNT);
        assert_eq!(
            state.gif_preview_state("k5"),
            GifPreviewState::Failed("err".into())
        );
        assert_eq!(state.gif_preview_state("k6"), GifPreviewState::Idle);

        // Logout resets GIF, sticker, and avatar state and preview cache.
        state.gif_configured = false;
        state.gif_query = "cats".to_string();
        state.gif_active_query = "cats".to_string();
        state.gif_favorites_loaded = true;
        state.sticker_configured = false;
        state.avatar_uploading = true;
        let secrets = InMemorySecretStore::new();
        state.clear_local_session(&secrets);
        assert!(state.gif_configured);
        assert!(state.sticker_configured);
        assert!(state.gif_query.is_empty());
        assert!(state.gif_active_query.is_empty());
        assert!(!state.gif_favorites_loaded);
        assert!(!state.avatar_uploading);
        assert_eq!(state.gif_preview_count(), 0);
    }

    fn make_user(id: Uuid, display_name: &str) -> UserDto {
        UserDto {
            id,
            username: Some(display_name.to_lowercase()),
            display_name: display_name.to_string(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    fn make_member(user_id: Uuid, display_name: &str) -> ChatMemberDto {
        ChatMemberDto {
            user_id,
            username: Some(display_name.to_lowercase()),
            display_name: display_name.to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Member,
            online: true,
            joined_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    #[test]
    fn typing_records_other_users_and_sorts_names() {
        let mut state = AppState::new();
        let me_id = Uuid::new_v4();
        let alice_id = Uuid::new_v4();
        let bob_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();

        state.me = Some(make_user(me_id, "Me"));
        state.chat_members.insert(
            chat_id,
            vec![
                make_member(me_id, "Me"),
                make_member(bob_id, "Боб"),
                make_member(alice_id, "Алиса"),
            ],
        );

        state.apply_server_ws_frame(ServerWsFrame::Typing {
            chat_id,
            user_id: bob_id,
        });
        state.apply_server_ws_frame(ServerWsFrame::Typing {
            chat_id,
            user_id: alice_id,
        });

        let snap = state.snapshot();
        assert_eq!(
            snap.typing_users.get(&chat_id),
            Some(&vec!["Алиса".to_string(), "Боб".to_string()])
        );
    }

    #[test]
    fn typing_ignores_own_user_id() {
        let mut state = AppState::new();
        let me_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();

        state.me = Some(make_user(me_id, "Me"));
        state
            .chat_members
            .insert(chat_id, vec![make_member(me_id, "Me")]);

        let rev_before = state.revision;
        state.apply_server_ws_frame(ServerWsFrame::Typing {
            chat_id,
            user_id: me_id,
        });

        assert_eq!(state.revision, rev_before);
        assert!(state.typing_by_chat.is_empty());
        assert!(state.snapshot().typing_users.is_empty());
    }

    #[test]
    fn typing_cleared_when_message_created() {
        let mut state = AppState::new();
        let me_id = Uuid::new_v4();
        let alice_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();

        state.me = Some(make_user(me_id, "Me"));
        state.chat_members.insert(
            chat_id,
            vec![make_member(me_id, "Me"), make_member(alice_id, "Алиса")],
        );

        state.apply_server_ws_frame(ServerWsFrame::Typing {
            chat_id,
            user_id: alice_id,
        });
        assert!(state.snapshot().typing_users.contains_key(&chat_id));

        let msg = MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq: 1,
            sender_id: alice_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: "Привет!".to_string(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: None,
        };
        state.apply_server_ws_frame(ServerWsFrame::MessageCreated {
            chat_id,
            event_seq: 1,
            message: Box::new(msg),
        });

        assert!(!state.typing_by_chat.contains_key(&chat_id));
        assert!(!state.snapshot().typing_users.contains_key(&chat_id));
    }

    #[test]
    fn typing_expires_after_ttl() {
        let mut state = AppState::new();
        let alice_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let t0 = Instant::now();

        state.record_typing_at(chat_id, alice_id, t0);
        assert!(state.next_typing_expiry().is_some());
        assert!(!state.prune_expired_typing(t0 + Duration::from_secs(4)));
        assert!(state.typing_by_chat.contains_key(&chat_id));

        assert!(state.prune_expired_typing(t0 + TYPING_TTL));
        assert!(state.typing_by_chat.is_empty());
        assert!(state.next_typing_expiry().is_none());
    }

    #[test]
    fn user_updated_refreshes_directory_members_dm_and_me() {
        let mut state = AppState::new();
        let me_id = Uuid::new_v4();
        let peer_id = Uuid::new_v4();
        let dm_id = Uuid::new_v4();

        state.me = Some(UserDto {
            id: me_id,
            username: None,
            display_name: "Гость".to_string(),
            kind: UserKind::Guest,
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        });
        state.directory_users = vec![
            UserSummaryDto {
                id: me_id,
                username: None,
                display_name: "Гость".to_string(),
                kind: UserKind::Guest,
                online: true,
                last_seen_at: None,
                avatar_hash: None,
            },
            UserSummaryDto {
                id: peer_id,
                username: None,
                display_name: "Гость 2".to_string(),
                kind: UserKind::Guest,
                online: true,
                last_seen_at: None,
                avatar_hash: None,
            },
        ];
        state.chat_members.insert(
            dm_id,
            vec![
                ChatMemberDto {
                    user_id: me_id,
                    username: None,
                    display_name: "Гость".to_string(),
                    kind: UserKind::Guest,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                ChatMemberDto {
                    user_id: peer_id,
                    username: None,
                    display_name: "Гость 2".to_string(),
                    kind: UserKind::Guest,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
            ],
        );
        state.chats.insert(
            dm_id,
            ChatSummaryView {
                id: dm_id,
                kind: ChatKind::Dm,
                title: "Гость 2".to_string(),
                raw_title: None,
                peer_user_id: Some(peer_id),
                peer_online: true,
                member_count: 2,
                my_role: Some(ChatMemberRole::Member),
                last_msg_seq: 0,
                last_read_seq: 0,
                unread_count: 0,
                muted_until: None,
                last_message_preview: None,
                last_message_at: None,
                active_call_id: None,
            },
        );
        state.chat_order.push(dm_id);

        state.apply_server_ws_frame(ServerWsFrame::UserUpdated {
            user: UserSummaryDto {
                id: me_id,
                username: Some("sergey".to_string()),
                display_name: "Сергей".to_string(),
                kind: UserKind::Registered,
                online: true,
                last_seen_at: None,
                avatar_hash: Some("aabbccdd".to_string()),
            },
        });
        state.apply_server_ws_frame(ServerWsFrame::UserUpdated {
            user: UserSummaryDto {
                id: peer_id,
                username: Some("alice".to_string()),
                display_name: "Алиса".to_string(),
                kind: UserKind::Registered,
                online: true,
                last_seen_at: None,
                avatar_hash: Some("11223344".to_string()),
            },
        });

        let me = state.me.as_ref().expect("me must remain set");
        assert_eq!(me.kind, UserKind::Registered);
        assert_eq!(me.username.as_deref(), Some("sergey"));
        assert_eq!(me.display_name, "Сергей");
        assert_eq!(me.avatar_hash.as_deref(), Some("aabbccdd"));

        let dir_me = state
            .directory_users
            .iter()
            .find(|u| u.id == me_id)
            .expect("me in directory");
        assert_eq!(dir_me.kind, UserKind::Registered);
        assert_eq!(dir_me.username.as_deref(), Some("sergey"));
        assert_eq!(dir_me.avatar_hash.as_deref(), Some("aabbccdd"));

        let members = state.chat_members.get(&dm_id).expect("dm members");
        let me_member = members
            .iter()
            .find(|m| m.user_id == me_id)
            .expect("me member");
        assert_eq!(me_member.kind, UserKind::Registered);
        assert_eq!(me_member.username.as_deref(), Some("sergey"));
        assert_eq!(me_member.display_name, "Сергей");
        assert_eq!(me_member.avatar_hash.as_deref(), Some("aabbccdd"));
        let peer_member = members
            .iter()
            .find(|m| m.user_id == peer_id)
            .expect("peer member");
        assert_eq!(peer_member.avatar_hash.as_deref(), Some("11223344"));

        let dm = state.chats.get(&dm_id).expect("dm summary");
        assert_eq!(dm.title, "Алиса");
    }

    #[test]
    fn apply_link_previews_stores_and_exposes_in_snapshot() {
        let mut state = AppState::new();
        let preview = LinkPreviewDto {
            url: "https://example.com/article".to_string(),
            site_name: Some("Example".to_string()),
            title: Some("Example Title".to_string()),
            description: Some("Short description".to_string()),
        };

        assert!(state.apply_link_previews(vec![preview.clone()]));
        assert!(!state.apply_link_previews(vec![preview.clone()]));

        let snap = state.snapshot();
        assert_eq!(
            snap.link_previews.get("https://example.com/article"),
            Some(&preview)
        );
    }

    #[test]
    fn apply_link_previews_evicts_oldest_entries_fifo() {
        let mut state = AppState::new();
        let batch: Vec<LinkPreviewDto> = (0..(MAX_LINK_PREVIEW_CACHE_ENTRIES + 2))
            .map(|i| LinkPreviewDto {
                url: format!("https://example.com/{i}"),
                site_name: None,
                title: Some(format!("Title {i}")),
                description: None,
            })
            .collect();

        assert!(state.apply_link_previews(batch));
        assert_eq!(state.link_previews.len(), MAX_LINK_PREVIEW_CACHE_ENTRIES);
        assert!(!state.link_previews.contains_key("https://example.com/0"));
        assert!(!state.link_previews.contains_key("https://example.com/1"));
        assert!(state.link_previews.contains_key("https://example.com/2"));
        assert!(state.link_previews.contains_key(&format!(
            "https://example.com/{}",
            MAX_LINK_PREVIEW_CACHE_ENTRIES + 1
        )));
    }

    #[tokio::test]
    async fn attachment_cache_preview_respects_budget_and_clear() {
        let storage = Arc::new(crate::traits::InMemoryStorage::new());
        let cache = AttachmentCache::with_budget_bytes(
            storage,
            "https://chat.example.com",
            Uuid::new_v4(),
            100,
        );
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let id3 = Uuid::new_v4();

        cache
            .put_preview_background(id1, vec![1u8; 60])
            .await
            .expect("put preview 1");
        assert_eq!(
            cache.get_preview(id1).expect("get 1").map(|v| v.len()),
            Some(60)
        );
        assert_eq!(cache.total_bytes().expect("total 1"), 60);

        // Second preview pushes total over 100-byte budget and evicts oldest preview (id1).
        cache
            .put_preview_background(id2, vec![2u8; 60])
            .await
            .expect("put preview 2");
        assert!(
            cache
                .get_preview(id1)
                .expect("get 1 after eviction")
                .is_none(),
            "oldest preview must be evicted when budget is exceeded"
        );
        assert_eq!(
            cache.get_preview(id2).expect("get 2").map(|v| v.len()),
            Some(60)
        );
        assert_eq!(cache.total_bytes().expect("total 2"), 60);

        // Removing preview drops it from disk and budget.
        cache
            .remove_preview_background(id2)
            .await
            .expect("remove preview 2");
        assert!(
            cache
                .get_preview(id2)
                .expect("get 2 after remove")
                .is_none()
        );
        assert_eq!(cache.total_bytes().expect("total after remove"), 0);

        // After `clear()` (logout), preview writes are rejected and do not repopulate storage.
        cache.clear().expect("clear cache");
        assert!(
            cache
                .put_preview_background(id3, vec![3u8; 32])
                .await
                .is_err(),
            "put_preview_background must fail after clear()"
        );
        assert!(cache.get_preview(id3).expect("get 3 after clear").is_none());
        assert_eq!(cache.total_bytes().expect("total after clear"), 0);
    }
}
