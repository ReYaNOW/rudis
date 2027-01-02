//! Streaming attachment upload (WebP image transcoding + raw file), authorized download,
//! orphan attachment GC, and 7-day `chat_events` pruning.

use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    ETAG, IF_RANGE, RANGE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use rudis_media::{
    ImageFormat, MediaError, detect_image_format, transcode_to_webp, validate_gif_and_thumbhash,
};
use rudis_proto::{
    AttachmentDto, AttachmentKind, AttachmentUploadMode, AttachmentUploadQuery, ErrorCode,
    MAX_IMAGE_UPLOAD_BYTES, MAX_UPLOAD_IMAGE_DIM, MAX_UPLOAD_IMAGE_PIXELS, sanitize_filename,
};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AppError, AuthUser, UserRateScope};
use crate::routes_chats::{lock_chat_sequences, require_active_member};

/// Maximum longest-side dimension for transcoded WebP images.
pub const TARGET_IMAGE_MAX_DIM: u32 = 2560;

/// Maximum longest-side dimension for server-generated inline chat image previews (`?variant=preview`).
pub const PREVIEW_IMAGE_MAX_DIM: u32 = 480;

/// Size threshold (40 KiB): images already `<= PREVIEW_IMAGE_MAX_DIM` on both sides and
/// `<= PREVIEW_SMALL_FILE_BYTES` are served directly as originals without generating a preview.
pub const PREVIEW_SMALL_FILE_BYTES: u64 = 40_960;

/// Maximum longest-side dimension for uploaded GIFs (stored verbatim without resizing).
pub const MAX_GIF_UPLOAD_DIM: u32 = 2560;

/// Maximum pixel count for uploaded GIFs (strictly within client decode limits).
pub const MAX_GIF_UPLOAD_PIXELS: u64 = 4_194_304;

/// Maximum concurrent image transcode jobs on the blocking pool.
pub const IMAGE_TRANSCODE_CONCURRENCY: usize = 2;

/// Maximum time a request waits for an image transcoding permit before failing with 503.
pub const IMAGE_TRANSCODE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum age of stale temporary upload files under `storage_dir/.tmp` before GC removes them.
const STALE_TMP_UPLOAD_MAX_AGE: Duration = Duration::from_secs(6 * 3600);

/// Response header indicating which attachment representation was actually served
/// (`"preview"` for a generated `_p480.webp` preview, `"original"` otherwise).
pub const X_RUDIS_VARIANT: HeaderName = HeaderName::from_static("x-rudis-variant");

/// In-process per-`attachment_id` single-flight mutex map (`Weak<tokio::sync::Mutex<()>>`)
/// used by [`ensure_preview_file`] to serialize concurrent `?variant=preview` transcodes
/// for the same attachment.
#[derive(Default)]
pub struct PreviewLockMap {
    locks: StdMutex<HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>>,
}

impl PreviewLockMap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the existing live mutex for `attachment_id` or inserts a new one,
    /// guaranteeing two distinct mutexes are never handed out concurrently for the same ID.
    #[must_use]
    pub fn get_or_create(&self, attachment_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&attachment_id).and_then(Weak::upgrade) {
            return existing;
        }
        if map.len() >= 64 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(attachment_id, Arc::downgrade(&mutex));
        mutex
    }
}

/// Acquires an owned permit from the image transcoding semaphore within `timeout`,
/// returning `503 Service Unavailable` if the wait times out or the semaphore is closed.
pub(crate) async fn acquire_transcode_permit(
    sem: &Arc<tokio::sync::Semaphore>,
    timeout: Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, AppError> {
    match tokio::time::timeout(timeout, Arc::clone(sem).acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => Err(AppError::new(
            ErrorCode::ServiceUnavailable,
            "image transcoder unavailable",
        )),
        Err(_) => Err(AppError::new(
            ErrorCode::ServiceUnavailable,
            "image transcoder busy, try again later",
        )),
    }
}

/// Background maintenance interval (orphan GC + 7-day `chat_events` pruning).
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Maximum number of orphan rows processed per GC sweep.
const ORPHAN_GC_BATCH_LIMIT: i64 = 200;

/// Best-effort RAII guard that removes a temporary file if not disarmed.
pub(crate) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }

    pub(crate) async fn cleanup(mut self) {
        if let Some(path) = self.path.take() {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0F)]));
    }
    out
}

/// Validates a client-provided MIME type for `mode=file`, falling back to
/// `application/octet-stream` for empty, malformed, or active-content types.
pub fn sanitize_file_mime(raw: Option<&str>) -> String {
    let Some(candidate) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "application/octet-stream".to_owned();
    };
    if candidate.len() > 128
        || candidate
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7F || b == b';')
    {
        return "application/octet-stream".to_owned();
    }
    let Some((major, minor)) = candidate.split_once('/') else {
        return "application/octet-stream".to_owned();
    };
    if major.is_empty()
        || minor.is_empty()
        || minor.contains('/')
        || !major
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))
        || !minor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))
    {
        return "application/octet-stream".to_owned();
    }
    let lower = candidate.to_ascii_lowercase();
    if lower.starts_with("text/html") || lower == "image/svg+xml" || lower.contains("javascript") {
        return "application/octet-stream".to_owned();
    }
    lower
}

/// Formats a safe `Content-Disposition: attachment` header value with an ASCII
/// fallback and RFC 5987 `filename*=UTF-8''...` encoding.
pub fn format_content_disposition(filename: &str) -> String {
    let mut ascii_fallback = String::with_capacity(filename.len());
    for ch in filename.chars() {
        if ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | ';') {
            ascii_fallback.push(ch);
        } else if ch == ' ' {
            ascii_fallback.push(' ');
        } else {
            ascii_fallback.push('_');
        }
    }
    let ascii_fallback = ascii_fallback.trim();
    let ascii_fallback = if ascii_fallback.is_empty() {
        "download.bin"
    } else {
        ascii_fallback
    };

    let mut rfc5987 = String::with_capacity(filename.len());
    for &b in filename.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            rfc5987.push(char::from(b));
        } else {
            rfc5987.push('%');
            rfc5987.push_str(&hex_encode(&[b]).to_ascii_uppercase());
        }
    }

    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{rfc5987}")
}

pub(crate) fn storage_relative_path(attachment_id: Uuid, ext: &str) -> String {
    let simple = attachment_id.simple().to_string();
    let aa = &simple[0..2];
    let bb = &simple[2..4];
    format!("{aa}/{bb}/{attachment_id}.{ext}")
}

pub(crate) fn map_media_error(err: MediaError) -> AppError {
    match err {
        MediaError::TooLarge => AppError::new(
            ErrorCode::PayloadTooLarge,
            "image dimensions or pixel count exceed upload limits",
        ),
        MediaError::InvalidInput | MediaError::DecodeFailed => AppError::new(
            ErrorCode::AttachmentInvalid,
            "invalid or corrupted image payload",
        ),
    }
}

/// Result of validating, optionally transcoding, and persisting a staged attachment file.
pub(crate) struct FinalizedAttachment {
    pub kind: AttachmentKind,
    pub kind_str: &'static str,
    pub mime_type: String,
    pub size_bytes: i64,
    pub storage_rel_path: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub thumbhash: Option<Vec<u8>>,
    pub sha256_bytes: Vec<u8>,
    pub final_path: PathBuf,
}

/// Input parameters for [`finalize_staged_attachment`].
pub(crate) struct StagedAttachmentInput<'a> {
    pub source_path: &'a Path,
    pub mode: AttachmentUploadMode,
    pub attachment_id: Uuid,
    pub total_bytes: u64,
    pub magic_prefix: &'a [u8],
    pub raw_sha256_bytes: Vec<u8>,
    pub raw_mime: Option<&'a str>,
    pub storage_dir: &'a Path,
    pub image_transcode_sem: &'a Arc<tokio::sync::Semaphore>,
    pub move_source: bool,
}

/// Validates and finalizes a staged upload file on disk (from multipart or resumable upload)
/// into its sharded storage destination, outside any DB transaction.
///
/// When `move_source` is `true`, `source_path` is moved via `rename` (or removed after WebP
/// transcoding). When `move_source` is `false`, `source_path` is left intact (using `hard_link`
/// with a `copy` fallback for GIF/file) so the caller can remove it only after the DB transaction
/// commits.
pub(crate) async fn finalize_staged_attachment(
    input: StagedAttachmentInput<'_>,
) -> Result<FinalizedAttachment, AppError> {
    let StagedAttachmentInput {
        source_path,
        mode,
        attachment_id,
        total_bytes,
        magic_prefix,
        raw_sha256_bytes,
        raw_mime,
        storage_dir,
        image_transcode_sem,
        move_source,
    } = input;
    match mode {
        AttachmentUploadMode::Image => {
            let Some(detected_fmt) = detect_image_format(magic_prefix) else {
                return Err(AppError::new(
                    ErrorCode::AttachmentInvalid,
                    "unsupported image format",
                ));
            };

            let raw_bytes = tokio::fs::read(source_path).await.map_err(|err| {
                tracing::error!(error = %err, "failed to read uploaded image temp file");
                AppError::new(ErrorCode::InternalError, "storage error")
            })?;

            let permit =
                acquire_transcode_permit(image_transcode_sem, IMAGE_TRANSCODE_ACQUIRE_TIMEOUT)
                    .await?;

            if detected_fmt == ImageFormat::Gif {
                let validated = match tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    validate_gif_and_thumbhash(
                        &raw_bytes,
                        MAX_GIF_UPLOAD_DIM,
                        MAX_GIF_UPLOAD_PIXELS,
                    )
                })
                .await
                {
                    Ok(Ok(v)) => v,
                    Ok(Err(err)) => return Err(map_media_error(err)),
                    Err(err) => {
                        tracing::error!(error = %err, "gif validation task panicked");
                        return Err(AppError::new(
                            ErrorCode::InternalError,
                            "gif validation failed",
                        ));
                    }
                };

                let gif_len = i64::try_from(total_bytes).map_err(|_| {
                    AppError::new(ErrorCode::PayloadTooLarge, "attachment too large")
                })?;

                let rel_path = storage_relative_path(attachment_id, "gif");
                let dest_path = storage_dir.join(&rel_path);
                if let Some(parent) = dest_path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|err| {
                        tracing::error!(error = %err, "failed to create attachment shard dir");
                        AppError::new(ErrorCode::InternalError, "storage error")
                    })?;
                }

                place_staged_file(source_path, &dest_path, move_source).await?;

                Ok(FinalizedAttachment {
                    kind: AttachmentKind::Image,
                    kind_str: "image",
                    mime_type: "image/gif".to_owned(),
                    size_bytes: gif_len,
                    storage_rel_path: rel_path,
                    width: Some(validated.width),
                    height: Some(validated.height),
                    thumbhash: Some(validated.thumbhash),
                    sha256_bytes: raw_sha256_bytes,
                    final_path: dest_path,
                })
            } else {
                let processed = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    transcode_to_webp(
                        &raw_bytes,
                        MAX_UPLOAD_IMAGE_DIM,
                        MAX_UPLOAD_IMAGE_PIXELS,
                        TARGET_IMAGE_MAX_DIM,
                    )
                })
                .await
                .map_err(|err| {
                    tracing::error!(error = %err, "image transcode task panicked");
                    AppError::new(ErrorCode::InternalError, "image transcoding failed")
                })?
                .map_err(map_media_error)?;

                let webp_len = i64::try_from(processed.webp_bytes.len()).map_err(|_| {
                    AppError::new(ErrorCode::PayloadTooLarge, "transcoded image too large")
                })?;
                let webp_sha256: Vec<u8> = Sha256::digest(&processed.webp_bytes).to_vec();

                let rel_path = storage_relative_path(attachment_id, "webp");
                let dest_path = storage_dir.join(&rel_path);
                if let Some(parent) = dest_path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|err| {
                        tracing::error!(error = %err, "failed to create attachment shard dir");
                        AppError::new(ErrorCode::InternalError, "storage error")
                    })?;
                }

                let tmp_dir = storage_dir.join(".tmp");
                tokio::fs::create_dir_all(&tmp_dir).await.map_err(|err| {
                    tracing::error!(error = %err, dir = %tmp_dir.display(), "failed to create attachment temp dir");
                    AppError::new(ErrorCode::InternalError, "storage error")
                })?;

                let webp_tmp = tmp_dir.join(format!("webp-{attachment_id}.part"));
                let mut webp_guard = TempFileGuard::new(webp_tmp.clone());
                let mut out_file = File::create(&webp_tmp).await.map_err(|err| {
                    tracing::error!(error = %err, "failed to create temp webp file");
                    AppError::new(ErrorCode::InternalError, "storage error")
                })?;
                out_file
                    .write_all(&processed.webp_bytes)
                    .await
                    .map_err(|err| {
                        tracing::error!(error = %err, "failed to write webp bytes");
                        AppError::new(ErrorCode::InternalError, "storage error")
                    })?;
                out_file.sync_all().await.map_err(|err| {
                    tracing::error!(error = %err, "failed to sync webp file");
                    AppError::new(ErrorCode::InternalError, "storage error")
                })?;
                drop(out_file);

                tokio::fs::rename(&webp_tmp, &dest_path)
                    .await
                    .map_err(|err| {
                        tracing::error!(error = %err, "failed to move webp file into storage");
                        AppError::new(ErrorCode::InternalError, "storage error")
                    })?;
                webp_guard.disarm();

                Ok(FinalizedAttachment {
                    kind: AttachmentKind::Image,
                    kind_str: "image",
                    mime_type: "image/webp".to_owned(),
                    size_bytes: webp_len,
                    storage_rel_path: rel_path,
                    width: Some(processed.width),
                    height: Some(processed.height),
                    thumbhash: Some(processed.thumbhash),
                    sha256_bytes: webp_sha256,
                    final_path: dest_path,
                })
            }
        }
        AttachmentUploadMode::File => {
            let file_len = i64::try_from(total_bytes)
                .map_err(|_| AppError::new(ErrorCode::PayloadTooLarge, "attachment too large"))?;
            let mime = sanitize_file_mime(raw_mime);
            let rel_path = storage_relative_path(attachment_id, "bin");
            let dest_path = storage_dir.join(&rel_path);
            if let Some(parent) = dest_path.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|err| {
                    tracing::error!(error = %err, "failed to create attachment shard dir");
                    AppError::new(ErrorCode::InternalError, "storage error")
                })?;
            }

            place_staged_file(source_path, &dest_path, move_source).await?;

            Ok(FinalizedAttachment {
                kind: AttachmentKind::File,
                kind_str: "file",
                mime_type: mime,
                size_bytes: file_len,
                storage_rel_path: rel_path,
                width: None,
                height: None,
                thumbhash: None,
                sha256_bytes: raw_sha256_bytes,
                final_path: dest_path,
            })
        }
    }
}

async fn place_staged_file(
    source_path: &Path,
    dest_path: &Path,
    move_source: bool,
) -> Result<(), AppError> {
    if move_source {
        tokio::fs::rename(source_path, dest_path)
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "failed to move uploaded file into storage");
                AppError::new(ErrorCode::InternalError, "storage error")
            })?;
    } else if tokio::fs::hard_link(source_path, dest_path).await.is_err() {
        tokio::fs::copy(source_path, dest_path)
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "failed to copy uploaded file into storage");
                AppError::new(ErrorCode::InternalError, "storage error")
            })?;
    }
    Ok(())
}

/// `POST /api/v1/chats/{chat_id}/attachments?mode=image|file` — streaming attachment upload.
pub async fn upload_attachment(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(chat_id): AxumPath<Uuid>,
    Query(query): Query<AttachmentUploadQuery>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<AttachmentDto>), AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::AttachmentUpload)?;

    {
        let mut conn = state.pool.acquire().await?;
        let _membership = require_active_member(&mut conn, chat_id, auth.user_id).await?;
    }

    let max_attachment_bytes: i64 =
        sqlx::query_scalar("SELECT max_attachment_bytes FROM server_settings WHERE id = 1")
            .fetch_one(&state.pool)
            .await?;

    let max_setting_u64 = u64::try_from(max_attachment_bytes).unwrap_or(0);
    let effective_limit = match query.mode {
        AttachmentUploadMode::Image => max_setting_u64.min(MAX_IMAGE_UPLOAD_BYTES),
        AttachmentUploadMode::File => max_setting_u64,
    };

    let mut field = loop {
        match multipart.next_field().await {
            Ok(Some(f)) => {
                if f.name() == Some("file") || f.file_name().is_some() {
                    break f;
                }
            }
            Ok(None) => {
                return Err(AppError::new(
                    ErrorCode::BadRequest,
                    "multipart payload is missing a file field",
                ));
            }
            Err(err) => {
                return Err(AppError::new(
                    ErrorCode::BadRequest,
                    format!("invalid multipart upload: {err}"),
                ));
            }
        }
    };

    let raw_filename = field.file_name().map(str::to_owned);
    let original_filename = match raw_filename {
        Some(raw) => sanitize_filename(&raw)?,
        None => "upload.bin".to_owned(),
    };
    let field_content_type = field.content_type().map(str::to_owned);

    let tmp_dir = state.config.storage_dir.join(".tmp");
    tokio::fs::create_dir_all(&tmp_dir).await.map_err(|err| {
        tracing::error!(error = %err, dir = %tmp_dir.display(), "failed to create attachment temp dir");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;

    let tmp_path = tmp_dir.join(format!("upload-{}.part", Uuid::new_v4()));
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
    let mut tmp_file = File::create(&tmp_path).await.map_err(|err| {
        tracing::error!(error = %err, path = %tmp_path.display(), "failed to create temp attachment file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;

    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut magic_prefix: Vec<u8> = Vec::with_capacity(32);

    while let Some(chunk) = field.chunk().await.map_err(|err| {
        AppError::new(
            ErrorCode::BadRequest,
            format!("failed to read multipart stream: {err}"),
        )
    })? {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > effective_limit {
            drop(tmp_file);
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "attachment exceeds maximum allowed size",
            ));
        }

        if magic_prefix.len() < 32 {
            let need = 32 - magic_prefix.len();
            let take = need.min(chunk.len());
            magic_prefix.extend_from_slice(&chunk[..take]);
        }

        hasher.update(&chunk);
        tmp_file.write_all(&chunk).await.map_err(|err| {
            tracing::error!(error = %err, "failed to write temp attachment chunk");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
    }

    if total_bytes == 0 {
        drop(tmp_file);
        tmp_guard.cleanup().await;
        return Err(AppError::new(
            ErrorCode::AttachmentInvalid,
            "empty attachment is not allowed",
        ));
    }

    tmp_file.flush().await.map_err(|err| {
        tracing::error!(error = %err, "failed to flush temp attachment file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    tmp_file.sync_all().await.map_err(|err| {
        tracing::error!(error = %err, "failed to sync temp attachment file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    drop(tmp_file);

    let attachment_id = Uuid::new_v4();
    let raw_sha256_bytes: Vec<u8> = hasher.finalize().to_vec();

    let finalized = match finalize_staged_attachment(StagedAttachmentInput {
        source_path: &tmp_path,
        mode: query.mode,
        attachment_id,
        total_bytes,
        magic_prefix: &magic_prefix,
        raw_sha256_bytes,
        raw_mime: field_content_type.as_deref(),
        storage_dir: &state.config.storage_dir,
        image_transcode_sem: &state.image_transcode_sem,
        move_source: true,
    })
    .await
    {
        Ok(f) => {
            if f.mime_type == "image/webp" {
                tmp_guard.cleanup().await;
            } else {
                tmp_guard.disarm();
            }
            f
        }
        Err(err) => {
            tmp_guard.cleanup().await;
            return Err(err);
        }
    };

    let FinalizedAttachment {
        kind,
        kind_str,
        mime_type,
        size_bytes,
        storage_rel_path,
        width,
        height,
        thumbhash,
        sha256_bytes,
        final_path,
    } = finalized;

    let width_i32 = width.and_then(|v| i32::try_from(v).ok());
    let height_i32 = height.and_then(|v| i32::try_from(v).ok());

    let insert_res: Result<DateTime<Utc>, AppError> = async {
        let mut tx = state.pool.begin().await?;
        let _ = lock_chat_sequences(&mut tx, chat_id).await?;
        let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;
        let ts = sqlx::query_scalar::<_, DateTime<Utc>>(
            "INSERT INTO attachments \
                (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
                 size_bytes, storage_rel_path, width, height, thumbhash, sha256, orphan_since) \
             VALUES ($1, $2, $3, NULL, $4, $5, $6, $7, $8, $9, $10, $11, $12, now()) \
             RETURNING created_at",
        )
        .bind(attachment_id)
        .bind(chat_id)
        .bind(auth.user_id)
        .bind(kind_str)
        .bind(&original_filename)
        .bind(&mime_type)
        .bind(size_bytes)
        .bind(&storage_rel_path)
        .bind(width_i32)
        .bind(height_i32)
        .bind(thumbhash.as_deref())
        .bind(&sha256_bytes)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ts)
    }
    .await;

    let created_at = match insert_res {
        Ok(ts) => ts,
        Err(err) => {
            let _ = tokio::fs::remove_file(&final_path).await;
            return Err(err);
        }
    };

    let dto = AttachmentDto {
        id: attachment_id,
        chat_id,
        uploader_id: auth.user_id,
        kind,
        original_filename,
        mime_type,
        size_bytes,
        width,
        height,
        thumbhash,
        sha256: Some(hex_encode(&sha256_bytes)),
        source_gif_key: None,
        created_at,
    };

    Ok((StatusCode::CREATED, Json(dto)))
}

/// Result of parsing a `Range` HTTP request header for a single byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParsedRange {
    Satisfiable { start: u64, end: u64 },
    Unsatisfiable,
    Ignore,
}

pub(crate) fn parse_single_byte_range(raw_header: &str, total_bytes: u64) -> ParsedRange {
    let trimmed = raw_header.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes=") {
        return ParsedRange::Unsatisfiable;
    }
    let spec = trimmed[6..].trim();
    if spec.contains(',') {
        return ParsedRange::Ignore;
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return ParsedRange::Unsatisfiable;
    };
    if end_str.contains('-') {
        return ParsedRange::Unsatisfiable;
    }
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if total_bytes == 0 {
        return ParsedRange::Unsatisfiable;
    }

    if start_str.is_empty() {
        // Suffix byte range: `bytes=-N`
        if end_str.is_empty() || !end_str.bytes().all(|b| b.is_ascii_digit()) {
            return ParsedRange::Unsatisfiable;
        }
        let Ok(suffix) = end_str.parse::<u64>() else {
            return ParsedRange::Unsatisfiable;
        };
        if suffix == 0 {
            return ParsedRange::Unsatisfiable;
        }
        let len = suffix.min(total_bytes);
        return ParsedRange::Satisfiable {
            start: total_bytes - len,
            end: total_bytes - 1,
        };
    }

    if !start_str.bytes().all(|b| b.is_ascii_digit()) {
        return ParsedRange::Unsatisfiable;
    }
    let Ok(start) = start_str.parse::<u64>() else {
        return ParsedRange::Unsatisfiable;
    };
    if start >= total_bytes {
        return ParsedRange::Unsatisfiable;
    }

    if end_str.is_empty() {
        // Open-ended range: `bytes=S-`
        return ParsedRange::Satisfiable {
            start,
            end: total_bytes - 1,
        };
    }

    if !end_str.bytes().all(|b| b.is_ascii_digit()) {
        return ParsedRange::Unsatisfiable;
    }
    let Ok(end) = end_str.parse::<u64>() else {
        return ParsedRange::Unsatisfiable;
    };
    if start > end {
        return ParsedRange::Unsatisfiable;
    }

    ParsedRange::Satisfiable {
        start,
        end: end.min(total_bytes - 1),
    }
}

/// RFC 9110 strong comparison for `If-Range`: weak ETags (`W/"..."`) and mismatches return `false`.
pub(crate) fn if_range_matches_strong(raw_if_range: &str, strong_etag: &str) -> bool {
    let trimmed = raw_if_range.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("W/")
        || trimmed.starts_with("w/")
        || !trimmed.starts_with('"')
        || !trimmed.ends_with('"')
    {
        return false;
    }
    trimmed == strong_etag
}

/// Optional query parameters for `GET /api/v1/attachments/{attachment_id}`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct AttachmentDownloadQuery {
    #[serde(default)]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachmentVariant {
    Original,
    Preview,
}

impl AttachmentVariant {
    pub(crate) fn as_header_value(self) -> HeaderValue {
        match self {
            Self::Original => HeaderValue::from_static("original"),
            Self::Preview => HeaderValue::from_static("preview"),
        }
    }
}

pub(crate) fn parse_attachment_variant(raw: Option<&str>) -> Result<AttachmentVariant, AppError> {
    match raw {
        None | Some("original") => Ok(AttachmentVariant::Original),
        Some("preview") => Ok(AttachmentVariant::Preview),
        Some(_) => Err(AppError::new(
            ErrorCode::BadRequest,
            "invalid attachment variant",
        )),
    }
}

pub(crate) fn should_generate_preview(
    kind_str: &str,
    mime_type: &str,
    width: Option<u32>,
    height: Option<u32>,
    size_bytes: u64,
) -> bool {
    if kind_str != "image" {
        return false;
    }
    if mime_type.eq_ignore_ascii_case("image/gif") {
        return false;
    }
    if let (Some(w), Some(h)) = (width, height)
        && w.max(h) <= PREVIEW_IMAGE_MAX_DIM
        && size_bytes <= PREVIEW_SMALL_FILE_BYTES
    {
        return false;
    }
    true
}

pub(crate) fn preview_disk_path(original_path: &Path, attachment_id: Uuid) -> PathBuf {
    let filename = format!("{attachment_id}_p{PREVIEW_IMAGE_MAX_DIM}.webp");
    match original_path.parent() {
        Some(parent) => parent.join(filename),
        None => PathBuf::from(filename),
    }
}

pub(crate) fn preview_etag_for_sha256(orig_sha256: &[u8]) -> String {
    format!("\"p{PREVIEW_IMAGE_MAX_DIM}-{}\"", hex_encode(orig_sha256))
}

pub(crate) fn generate_preview_bytes(
    orig_bytes: &[u8],
) -> Result<rudis_media::ProcessedImage, MediaError> {
    transcode_to_webp(
        orig_bytes,
        MAX_UPLOAD_IMAGE_DIM,
        MAX_UPLOAD_IMAGE_PIXELS,
        PREVIEW_IMAGE_MAX_DIM,
    )
}

async fn open_original_attachment(
    full_path: &Path,
    size_bytes: i64,
) -> Result<(File, u64), AppError> {
    let file = File::open(full_path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            AppError::new(ErrorCode::NotFound, "attachment not found")
        } else {
            tracing::error!(error = %err, path = %full_path.display(), "failed to open attachment");
            AppError::new(ErrorCode::InternalError, "storage error")
        }
    })?;
    let total_bytes = file
        .metadata()
        .await
        .map(|m| m.len())
        .unwrap_or_else(|_| u64::try_from(size_bytes).unwrap_or(0));
    Ok((file, total_bytes))
}

/// Lazily generates and atomically caches `<id>_p480.webp` beside `original_path`.
/// Uses a per-`attachment_id` single-flight lock to avoid duplicate concurrent transcodes
/// and writes temporary files under `storage_dir/.tmp` so crash orphans are swept by GC.
/// Returns `None` on any decode/transcode/IO failure so callers can gracefully fall back
/// to serving the original attachment.
pub(crate) async fn ensure_preview_file(
    storage_dir: &Path,
    original_path: &Path,
    attachment_id: Uuid,
    image_transcode_sem: &Arc<tokio::sync::Semaphore>,
    preview_locks: &PreviewLockMap,
) -> Option<(File, u64)> {
    let preview_path = preview_disk_path(original_path, attachment_id);
    if let Ok(file) = File::open(&preview_path).await
        && let Ok(meta) = file.metadata().await
        && meta.len() > 0
    {
        return Some((file, meta.len()));
    }

    let lock = preview_locks.get_or_create(attachment_id);
    let _single_flight = lock.lock().await;

    // Double-checked disk lookup under the per-attachment lock before acquiring a
    // transcode semaphore permit.
    if let Ok(file) = File::open(&preview_path).await
        && let Ok(meta) = file.metadata().await
        && meta.len() > 0
    {
        return Some((file, meta.len()));
    }

    let permit = match acquire_transcode_permit(
        image_transcode_sem,
        IMAGE_TRANSCODE_ACQUIRE_TIMEOUT,
    )
    .await
    {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(
                %attachment_id,
                error = ?err,
                "preview transcode permit unavailable, falling back to original"
            );
            return None;
        }
    };

    let orig_bytes = match tokio::fs::read(original_path).await {
        Ok(bytes) => bytes,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    %attachment_id,
                    path = %original_path.display(),
                    error = %err,
                    "failed to read original for preview generation"
                );
            }
            return None;
        }
    };

    let processed = match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        generate_preview_bytes(&orig_bytes)
    })
    .await
    {
        Ok(Ok(processed)) if !processed.webp_bytes.is_empty() => processed,
        Ok(Ok(_)) => return None,
        Ok(Err(err)) => {
            tracing::warn!(
                %attachment_id,
                error = %err,
                "preview transcode failed, falling back to original"
            );
            return None;
        }
        Err(err) => {
            tracing::warn!(
                %attachment_id,
                error = %err,
                "preview transcode task panicked, falling back to original"
            );
            return None;
        }
    };

    let tmp_dir = storage_dir.join(".tmp");
    if let Err(err) = tokio::fs::create_dir_all(&tmp_dir).await {
        tracing::warn!(
            %attachment_id,
            dir = %tmp_dir.display(),
            error = %err,
            "failed to create preview temp dir"
        );
        return None;
    }

    let tmp_name = format!(
        "preview-{attachment_id}_p{PREVIEW_IMAGE_MAX_DIM}.{}.tmp",
        Uuid::new_v4()
    );
    let tmp_path = tmp_dir.join(tmp_name);
    let mut guard = TempFileGuard::new(tmp_path.clone());
    let mut out_file = match File::create(&tmp_path).await {
        Ok(f) => f,
        Err(err) => {
            tracing::warn!(%attachment_id, error = %err, "failed to create preview temp file");
            return None;
        }
    };
    if let Err(err) = out_file.write_all(&processed.webp_bytes).await {
        tracing::warn!(%attachment_id, error = %err, "failed to write preview temp file");
        return None;
    }
    if let Err(err) = out_file.sync_all().await {
        tracing::warn!(%attachment_id, error = %err, "failed to sync preview temp file");
        return None;
    }
    drop(out_file);

    if let Err(err) = tokio::fs::rename(&tmp_path, &preview_path).await {
        tracing::warn!(%attachment_id, error = %err, "failed to rename preview temp file");
        return None;
    }
    guard.disarm();

    let file = match File::open(&preview_path).await {
        Ok(f) => f,
        Err(err) => {
            tracing::warn!(%attachment_id, error = %err, "failed to open generated preview file");
            return None;
        }
    };
    let len = file
        .metadata()
        .await
        .map(|m| m.len())
        .unwrap_or_else(|_| processed.webp_bytes.len() as u64);
    Some((file, len))
}

/// `GET /api/v1/attachments/{attachment_id}` — authorized streaming download with HTTP Range support.
pub async fn download_attachment(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(attachment_id): AxumPath<Uuid>,
    Query(query): Query<AttachmentDownloadQuery>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let row = sqlx::query(
        "SELECT a.chat_id, a.uploader_id, a.message_id, a.kind, a.original_filename, \
                a.mime_type, a.size_bytes, a.storage_rel_path, a.sha256, \
                a.width, a.height, \
                m.deleted_at AS msg_deleted_at, \
                EXISTS( \
                    SELECT 1 FROM chat_members cm \
                    WHERE cm.chat_id = a.chat_id \
                      AND cm.user_id = $2 \
                      AND cm.left_at IS NULL \
                ) AS is_active_member \
         FROM attachments a \
         LEFT JOIN messages m ON m.id = a.message_id \
         WHERE a.id = $1",
    )
    .bind(attachment_id)
    .bind(auth.user_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "attachment not found"))?;

    let is_active_member: bool = row.try_get("is_active_member")?;
    let uploader_id: Uuid = row.try_get("uploader_id")?;
    let message_id: Option<Uuid> = row.try_get("message_id")?;
    let msg_deleted_at: Option<DateTime<Utc>> = row.try_get("msg_deleted_at")?;

    // Per RBAC matrix §4.3: any unauthorized or deleted attachment returns 404 Not Found.
    // RBAC runs strictly before variant parsing or any preview disk read/generation.
    if !is_active_member {
        return Err(AppError::new(ErrorCode::NotFound, "attachment not found"));
    }
    if message_id.is_none() && uploader_id != auth.user_id {
        return Err(AppError::new(ErrorCode::NotFound, "attachment not found"));
    }
    if message_id.is_some() && msg_deleted_at.is_some() {
        return Err(AppError::new(ErrorCode::NotFound, "attachment not found"));
    }

    let variant = parse_attachment_variant(query.variant.as_deref())?;

    let kind_str: String = row.try_get("kind")?;
    let original_filename: String = row.try_get("original_filename")?;
    let mime_type: String = row.try_get("mime_type")?;
    let size_bytes: i64 = row.try_get("size_bytes")?;
    let storage_rel_path: String = row.try_get("storage_rel_path")?;
    let sha256: Vec<u8> = row.try_get("sha256")?;
    let width: Option<i32> = row.try_get("width")?;
    let height: Option<i32> = row.try_get("height")?;

    let meta = AttachmentDownloadMeta {
        attachment_id,
        variant,
        kind_str: &kind_str,
        original_filename: &original_filename,
        mime_type,
        size_bytes,
        storage_rel_path: &storage_rel_path,
        sha256: &sha256,
        width,
        height,
    };

    build_attachment_download_response(
        &state.config.storage_dir,
        &state.image_transcode_sem,
        &state.preview_locks,
        meta,
        &req_headers,
    )
    .await
}

pub(crate) struct AttachmentDownloadMeta<'a> {
    pub(crate) attachment_id: Uuid,
    pub(crate) variant: AttachmentVariant,
    pub(crate) kind_str: &'a str,
    pub(crate) original_filename: &'a str,
    pub(crate) mime_type: String,
    pub(crate) size_bytes: i64,
    pub(crate) storage_rel_path: &'a str,
    pub(crate) sha256: &'a [u8],
    pub(crate) width: Option<i32>,
    pub(crate) height: Option<i32>,
}

pub(crate) async fn build_attachment_download_response(
    storage_dir: &Path,
    image_transcode_sem: &Arc<tokio::sync::Semaphore>,
    preview_locks: &PreviewLockMap,
    meta: AttachmentDownloadMeta<'_>,
    req_headers: &HeaderMap,
) -> Result<Response, AppError> {
    let orig_etag_val = format!("\"{}\"", hex_encode(meta.sha256));
    let full_path = storage_dir.join(meta.storage_rel_path);

    let use_preview = meta.variant == AttachmentVariant::Preview
        && should_generate_preview(
            meta.kind_str,
            &meta.mime_type,
            meta.width.and_then(|w| u32::try_from(w).ok()),
            meta.height.and_then(|h| u32::try_from(h).ok()),
            u64::try_from(meta.size_bytes).unwrap_or(0),
        );

    let (mut file, total_bytes, serve_mime_type, etag_val, served_variant) = if use_preview {
        match ensure_preview_file(
            storage_dir,
            &full_path,
            meta.attachment_id,
            image_transcode_sem,
            preview_locks,
        )
        .await
        {
            Some((preview_file, preview_len)) => (
                preview_file,
                preview_len,
                "image/webp".to_owned(),
                preview_etag_for_sha256(meta.sha256),
                AttachmentVariant::Preview,
            ),
            None => {
                let (orig_file, orig_len) =
                    open_original_attachment(&full_path, meta.size_bytes).await?;
                (
                    orig_file,
                    orig_len,
                    meta.mime_type,
                    orig_etag_val,
                    AttachmentVariant::Original,
                )
            }
        }
    } else {
        let (orig_file, orig_len) = open_original_attachment(&full_path, meta.size_bytes).await?;
        (
            orig_file,
            orig_len,
            meta.mime_type,
            orig_etag_val,
            AttachmentVariant::Original,
        )
    };

    let if_range_ok = match req_headers.get(IF_RANGE) {
        None => true,
        Some(val) => val
            .to_str()
            .is_ok_and(|raw| if_range_matches_strong(raw, &etag_val)),
    };

    let range_decision = if if_range_ok {
        match req_headers.get(RANGE) {
            None => ParsedRange::Ignore,
            Some(val) => match val.to_str() {
                Ok(raw) => parse_single_byte_range(raw, total_bytes),
                Err(_) => ParsedRange::Unsatisfiable,
            },
        }
    } else {
        ParsedRange::Ignore
    };

    match range_decision {
        ParsedRange::Unsatisfiable => {
            let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            let headers = resp.headers_mut();
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            headers.insert(X_RUDIS_VARIANT, served_variant.as_header_value());
            if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total_bytes}")) {
                headers.insert(CONTENT_RANGE, val);
            }
            if let Ok(val) = HeaderValue::from_str(&etag_val) {
                headers.insert(ETAG, val);
            }
            Ok(resp)
        }
        ParsedRange::Satisfiable { start, end } => {
            let range_len = end.saturating_sub(start).saturating_add(1);
            file.seek(SeekFrom::Start(start)).await.map_err(|err| {
                tracing::error!(error = %err, path = %full_path.display(), start, "failed to seek attachment");
                AppError::new(ErrorCode::InternalError, "storage error")
            })?;
            let stream = ReaderStream::new(file.take(range_len));
            let body = Body::from_stream(stream);
            let mut resp = (StatusCode::PARTIAL_CONTENT, body).into_response();
            let headers = resp.headers_mut();
            apply_attachment_download_headers(
                headers,
                &serve_mime_type,
                range_len,
                &etag_val,
                meta.kind_str,
                meta.original_filename,
                served_variant,
            );
            if let Ok(val) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total_bytes}")) {
                headers.insert(CONTENT_RANGE, val);
            }
            Ok(resp)
        }
        ParsedRange::Ignore => {
            let stream = ReaderStream::new(file);
            let body = Body::from_stream(stream);
            let mut resp = body.into_response();
            apply_attachment_download_headers(
                resp.headers_mut(),
                &serve_mime_type,
                total_bytes,
                &etag_val,
                meta.kind_str,
                meta.original_filename,
                served_variant,
            );
            Ok(resp)
        }
    }
}

fn apply_attachment_download_headers(
    headers: &mut HeaderMap,
    mime_type: &str,
    content_length: u64,
    etag_val: &str,
    kind_str: &str,
    original_filename: &str,
    served_variant: AttachmentVariant,
) {
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(val) = HeaderValue::from_str(mime_type) {
        headers.insert(CONTENT_TYPE, val);
    } else {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
    }
    if let Ok(val) = HeaderValue::from_str(&content_length.to_string()) {
        headers.insert(CONTENT_LENGTH, val);
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_RUDIS_VARIANT, served_variant.as_header_value());
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=604800"),
    );
    if let Ok(val) = HeaderValue::from_str(etag_val) {
        headers.insert(ETAG, val);
    }
    if kind_str == "file" {
        let disp = format_content_disposition(original_filename);
        if let Ok(val) = HeaderValue::from_str(&disp) {
            headers.insert(CONTENT_DISPOSITION, val);
        }
    }
}

/// Runs one pass of the orphan attachment GC.
///
/// Atomically deletes each eligible DB row (`orphan_since < now() - interval '1 hour'`)
/// via `DELETE ... RETURNING storage_rel_path` BEFORE unlinking the file on disk.
pub async fn run_orphan_gc_once(pool: &PgPool, storage_dir: &Path) -> Result<u64, AppError> {
    let candidate_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id \
         FROM attachments \
         WHERE orphan_since IS NOT NULL \
           AND orphan_since < now() - interval '1 hour' \
         ORDER BY orphan_since ASC \
         LIMIT $1",
    )
    .bind(ORPHAN_GC_BATCH_LIMIT)
    .fetch_all(pool)
    .await?;

    let mut deleted_count: u64 = 0;

    for att_id in candidate_ids {
        // Atomic DB delete BEFORE file unlink so a concurrent link (orphan_since = NULL)
        // causes 0 rows affected and never deletes a live file.
        let rel_path: Option<String> = sqlx::query_scalar(
            "DELETE FROM attachments \
             WHERE id = $1 \
               AND orphan_since IS NOT NULL \
               AND orphan_since < now() - interval '1 hour' \
             RETURNING storage_rel_path",
        )
        .bind(att_id)
        .fetch_optional(pool)
        .await?;

        if let Some(rel_path) = rel_path {
            deleted_count = deleted_count.saturating_add(1);
            let full_path = storage_dir.join(&rel_path);
            if let Err(err) = tokio::fs::remove_file(&full_path).await
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    attachment_id = %att_id,
                    path = %full_path.display(),
                    error = %err,
                    "failed to unlink orphan attachment file"
                );
            }
            let preview_path = preview_disk_path(&full_path, att_id);
            if let Err(err) = tokio::fs::remove_file(&preview_path).await
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    attachment_id = %att_id,
                    path = %preview_path.display(),
                    error = %err,
                    "failed to unlink orphan attachment preview file"
                );
            }
        }
    }

    Ok(deleted_count)
}

/// Prunes `chat_events` older than 7 days.
pub async fn prune_old_chat_events_once(pool: &PgPool) -> Result<u64, AppError> {
    let res = sqlx::query("DELETE FROM chat_events WHERE created_at < now() - interval '7 days'")
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Prunes up to 500 expired `link_previews` cache entries in one batch.
pub async fn prune_expired_link_previews_once(pool: &PgPool) -> Result<u64, AppError> {
    let res = sqlx::query(
        "DELETE FROM link_previews \
         WHERE url_hash IN (SELECT url_hash FROM link_previews WHERE expires_at < now() LIMIT 500)",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Removes stale regular files inside `storage_dir/.tmp` whose `modified` timestamp
/// is older than `max_age`. Subdirectories, symlinks, fresh files, and missing `.tmp`
/// directories are safely ignored without panicking.
pub fn sweep_stale_tmp_uploads(storage_dir: &Path, max_age: Duration) -> usize {
    sweep_stale_tmp_uploads_at(storage_dir, max_age, SystemTime::now())
}

fn sweep_stale_tmp_uploads_at(storage_dir: &Path, max_age: Duration, now: SystemTime) -> usize {
    let tmp_dir = storage_dir.join(".tmp");
    let entries = match std::fs::read_dir(&tmp_dir) {
        Ok(entries) => entries,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    dir = %tmp_dir.display(),
                    error = %err,
                    "failed to read temp upload directory during GC"
                );
            }
            return 0;
        }
    };

    let mut removed: usize = 0;
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age < max_age {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                removed = removed.saturating_add(1);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to remove stale temp upload file"
                );
            }
        }
    }
    removed
}

/// Spawns the background maintenance worker that runs orphan attachment GC,
/// stale `.tmp` upload sweeping, 7-day `chat_events` pruning, and expired `link_previews` GC periodically.
pub fn spawn_background_maintenance(
    pool: PgPool,
    storage_dir: PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(MAINTENANCE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match run_orphan_gc_once(&pool, &storage_dir).await {
                Ok(n) if n > 0 => {
                    tracing::info!(deleted = n, "orphan attachment GC sweep completed");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = ?err, "orphan attachment GC sweep failed");
                }
            }
            let sweep_dir = storage_dir.clone();
            match tokio::task::spawn_blocking(move || {
                sweep_stale_tmp_uploads(&sweep_dir, STALE_TMP_UPLOAD_MAX_AGE)
            })
            .await
            {
                Ok(n) if n > 0 => {
                    tracing::info!(removed = n, "stale temp upload GC sweep completed");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "stale temp upload GC task panicked");
                }
            }
            match prune_old_chat_events_once(&pool).await {
                Ok(n) if n > 0 => {
                    tracing::info!(pruned = n, "pruned expired chat_events");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = ?err, "chat_events pruning failed");
                }
            }
            match crate::routes_telemetry::prune_old_telemetry_events(&pool).await {
                Ok(n) if n > 0 => {
                    tracing::info!(pruned = n, "pruned expired client_telemetry_events");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = ?err, "client_telemetry_events pruning failed");
                }
            }
            match crate::routes_diagnostics::prune_old_diagnostic_reports(&pool).await {
                Ok(n) if n > 0 => {
                    tracing::info!(pruned = n, "pruned expired client_diagnostic_reports");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = ?err, "client_diagnostic_reports pruning failed");
                }
            }
            match prune_expired_link_previews_once(&pool).await {
                Ok(n) if n > 0 => {
                    tracing::info!(pruned = n, "pruned expired link_previews");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = ?err, "link_previews pruning failed");
                }
            }
            match crate::routes_uploads::run_resumable_upload_gc_once(&pool, &storage_dir).await {
                Ok((deleted_rows, swept_parts)) if deleted_rows > 0 || swept_parts > 0 => {
                    tracing::info!(
                        deleted_rows,
                        swept_parts,
                        "resumable upload GC sweep completed"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = ?err, "resumable upload GC sweep failed");
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_escapes_quotes_and_encodes_utf8() {
        let simple = format_content_disposition("report-2026.pdf");
        assert_eq!(
            simple,
            "attachment; filename=\"report-2026.pdf\"; filename*=UTF-8''report-2026.pdf"
        );

        let tricky = format_content_disposition("my \"weird\";\\file.txt");
        assert!(
            tricky.starts_with("attachment; filename=\"my _weird___file.txt\"; filename*=UTF-8''")
        );
        assert!(!tricky.contains('\r'));
        assert!(!tricky.contains('\n'));

        let unicode = format_content_disposition("отчёт.txt");
        assert!(unicode.contains("filename*=UTF-8''%D0%BE%D1%82%D1%87%D1%91%D1%82.txt"));
    }

    #[test]
    fn sanitize_file_mime_blocks_active_and_malformed_types() {
        assert_eq!(sanitize_file_mime(None), "application/octet-stream");
        assert_eq!(
            sanitize_file_mime(Some("application/pdf")),
            "application/pdf"
        );
        assert_eq!(
            sanitize_file_mime(Some("text/html; charset=utf-8")),
            "application/octet-stream"
        );
        assert_eq!(
            sanitize_file_mime(Some("image/svg+xml")),
            "application/octet-stream"
        );
        assert_eq!(
            sanitize_file_mime(Some("text/javascript")),
            "application/octet-stream"
        );
        assert_eq!(
            sanitize_file_mime(Some("text/plain\r\nX-Evil: 1")),
            "application/octet-stream"
        );
    }

    #[test]
    fn filename_sanitization_blocks_path_traversal() {
        assert_eq!(sanitize_filename("../../../etc/passwd").unwrap(), "passwd");
        assert_eq!(
            sanitize_filename("..\\..\\windows\\system.ini").unwrap(),
            "system.ini"
        );
        assert!(sanitize_filename("../../..").is_err());
        assert!(sanitize_filename("///").is_err());
    }

    #[test]
    fn magic_bytes_rejects_non_images() {
        assert!(detect_image_format(b"hello world plain text").is_none());
        assert!(detect_image_format(b"<svg xmlns='http://www.w3.org/2000/svg'/>").is_none());
        assert!(detect_image_format(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).is_some());
        assert!(detect_image_format(&[0xFF, 0xD8, 0xFF, 0xE0]).is_some());
        assert_eq!(detect_image_format(b"GIF87a123456"), Some(ImageFormat::Gif));
        assert_eq!(detect_image_format(b"GIF89a123456"), Some(ImageFormat::Gif));
    }

    #[test]
    fn storage_relative_path_uses_two_level_hex_shards() {
        let id = Uuid::parse_str("a1b2c3d4-e5f6-4789-abcd-0123456789ef").unwrap();
        assert_eq!(
            storage_relative_path(id, "webp"),
            "a1/b2/a1b2c3d4-e5f6-4789-abcd-0123456789ef.webp"
        );
        assert_eq!(
            storage_relative_path(id, "gif"),
            "a1/b2/a1b2c3d4-e5f6-4789-abcd-0123456789ef.gif"
        );
        assert_eq!(
            storage_relative_path(id, "bin"),
            "a1/b2/a1b2c3d4-e5f6-4789-abcd-0123456789ef.bin"
        );
    }

    #[test]
    fn gif_validation_accepts_minimal_gif_and_rejects_corrupt() {
        // Valid 1x1 GIF89a with a single transparent pixel.
        let minimal_gif: &[u8] = &[
            b'G', b'I', b'F', b'8', b'9', b'a', 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00,
            0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x21, 0xF9, 0x04, 0x01, 0x0A, 0x00, 0x00, 0x00, 0x2C,
            0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00,
            0x3B,
        ];
        assert_eq!(detect_image_format(minimal_gif), Some(ImageFormat::Gif));
        let validated =
            validate_gif_and_thumbhash(minimal_gif, MAX_GIF_UPLOAD_DIM, MAX_GIF_UPLOAD_PIXELS)
                .expect("minimal gif validates");
        assert_eq!((validated.width, validated.height), (1, 1));
        assert_eq!(validated.frame_count, 1);
        assert!(!validated.thumbhash.is_empty());

        let err = validate_gif_and_thumbhash(
            b"GIF89a\x01\x00",
            MAX_GIF_UPLOAD_DIM,
            MAX_GIF_UPLOAD_PIXELS,
        )
        .expect_err("truncated gif must fail");
        assert_eq!(map_media_error(err).0.code, ErrorCode::AttachmentInvalid);

        // Server GIF upload limits stay strictly within client decode limits and reject oversized headers.
        const {
            assert!(MAX_GIF_UPLOAD_DIM <= rudis_media::MAX_IMAGE_DIM);
            assert!(MAX_GIF_UPLOAD_PIXELS <= rudis_media::MAX_IMAGE_PIXELS);
        }
        let mut oversized_gif = b"GIF89a".to_vec();
        oversized_gif.extend_from_slice(&((MAX_GIF_UPLOAD_DIM + 1) as u16).to_le_bytes());
        oversized_gif.extend_from_slice(&1u16.to_le_bytes());
        let err =
            validate_gif_and_thumbhash(&oversized_gif, MAX_GIF_UPLOAD_DIM, MAX_GIF_UPLOAD_PIXELS)
                .expect_err("oversized gif header must fail");
        assert_eq!(map_media_error(err).0.code, ErrorCode::PayloadTooLarge);
    }

    #[tokio::test]
    async fn acquire_transcode_permit_times_out_when_exhausted_and_succeeds_after_release() {
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let held = acquire_transcode_permit(&sem, Duration::from_millis(50))
            .await
            .expect("initial permit should be acquired");

        let err = acquire_transcode_permit(&sem, Duration::from_millis(20))
            .await
            .expect_err("exhausted semaphore should time out");
        assert_eq!(err.0.code, ErrorCode::ServiceUnavailable);
        assert_eq!(
            err.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        drop(held);

        let reacquired = acquire_transcode_permit(&sem, Duration::from_millis(50))
            .await
            .expect("permit should succeed after release");
        drop(reacquired);

        sem.close();
        let closed_err = acquire_transcode_permit(&sem, Duration::from_millis(50))
            .await
            .expect_err("closed semaphore should fail");
        assert_eq!(closed_err.0.code, ErrorCode::ServiceUnavailable);
        assert_eq!(
            closed_err.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn sweep_stale_tmp_uploads_removes_expired_files_and_keeps_fresh_and_dirs() {
        let base = std::env::temp_dir().join(format!("rudis-tmp-sweep-test-{}", Uuid::new_v4()));
        // Missing `.tmp` directory must not panic and must return 0.
        assert_eq!(sweep_stale_tmp_uploads(&base, Duration::ZERO), 0);

        let tmp_dir = base.join(".tmp");
        let nested_dir = tmp_dir.join("nested");
        std::fs::create_dir_all(&nested_dir).expect("create nested temp dir");

        let stale_file = tmp_dir.join("upload-stale.part");
        let nested_file = nested_dir.join("keep.part");
        std::fs::write(&stale_file, b"stale").expect("write stale file");
        std::fs::write(&nested_file, b"nested").expect("write nested file");

        // Fresh check: simulated `now` is only 10s ahead, below a 1-hour threshold.
        let near_future = SystemTime::now() + Duration::from_secs(10);
        assert_eq!(
            sweep_stale_tmp_uploads_at(&base, Duration::from_secs(3600), near_future),
            0
        );
        assert!(stale_file.exists());
        assert!(nested_file.exists());

        // Stale check: simulated `now` is 2 hours ahead, exceeding the 1-hour threshold.
        let far_future = SystemTime::now() + Duration::from_secs(2 * 3600);
        assert_eq!(
            sweep_stale_tmp_uploads_at(&base, Duration::from_secs(3600), far_future),
            1
        );
        assert!(!stale_file.exists());
        assert!(nested_dir.is_dir());
        assert!(nested_file.exists());

        // Public entry point with Duration::ZERO removes newly created files immediately.
        let zero_age_file = tmp_dir.join("upload-zero.part");
        std::fs::write(&zero_age_file, b"zero").expect("write zero-age file");
        assert_eq!(sweep_stale_tmp_uploads(&base, Duration::ZERO), 1);
        assert!(!zero_age_file.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn range_parser_single_suffix_invalid_zero_byte_and_multirange() {
        // Normal single byte ranges on 1000-byte file
        assert_eq!(
            parse_single_byte_range("bytes=0-99", 1000),
            ParsedRange::Satisfiable { start: 0, end: 99 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=500-", 1000),
            ParsedRange::Satisfiable {
                start: 500,
                end: 999
            }
        );
        assert_eq!(
            parse_single_byte_range("bytes=900-5000", 1000),
            ParsedRange::Satisfiable {
                start: 900,
                end: 999
            }
        );
        // Suffix ranges
        assert_eq!(
            parse_single_byte_range("bytes=-100", 1000),
            ParsedRange::Satisfiable {
                start: 900,
                end: 999
            }
        );
        assert_eq!(
            parse_single_byte_range("bytes=-5000", 1000),
            ParsedRange::Satisfiable { start: 0, end: 999 }
        );
        // Case-insensitive unit
        assert_eq!(
            parse_single_byte_range("BYTES=10-19", 100),
            ParsedRange::Satisfiable { start: 10, end: 19 }
        );

        // Multi-range -> ignore (serve 200 OK)
        assert_eq!(
            parse_single_byte_range("bytes=0-9, 20-29", 1000),
            ParsedRange::Ignore
        );

        // Zero-byte attachment -> 416
        assert_eq!(
            parse_single_byte_range("bytes=0-0", 0),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=0-", 0),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=-10", 0),
            ParsedRange::Unsatisfiable
        );

        // Invalid / unsatisfiable ranges -> 416
        assert_eq!(
            parse_single_byte_range("bytes=1000-1005", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=50-10", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=-0", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=-", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=abc-def", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("items=0-5", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("garbage", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=0-1-2", 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=+0-5", 1000),
            ParsedRange::Unsatisfiable
        );
    }

    #[test]
    fn if_range_strong_comparison_rejects_weak_etag() {
        let etag = "\"0123456789abcdef\"";
        assert!(if_range_matches_strong(etag, etag));
        assert!(if_range_matches_strong("  \"0123456789abcdef\"  ", etag));

        // Weak ETag must fail strong comparison (RFC 9110)
        assert!(!if_range_matches_strong("W/\"0123456789abcdef\"", etag));
        assert!(!if_range_matches_strong("w/\"0123456789abcdef\"", etag));

        // Mismatched, unquoted, empty, wildcard, HTTP-date -> false (serve 200 OK)
        assert!(!if_range_matches_strong("\"deadbeef\"", etag));
        assert!(!if_range_matches_strong("0123456789abcdef", etag));
        assert!(!if_range_matches_strong("*", etag));
        assert!(!if_range_matches_strong("", etag));
        assert!(!if_range_matches_strong(
            "Wed, 21 Oct 2015 07:28:00 GMT",
            etag
        ));
    }

    /// Minimal uncompressed RGBA8 PNG encoder for unit tests (no extra crate dependencies).
    fn encode_test_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }

        fn adler32(data: &[u8]) -> u32 {
            const MOD: u32 = 65_521;
            let mut s1: u32 = 1;
            let mut s2: u32 = 0;
            for &b in data {
                s1 = (s1 + u32::from(b)) % MOD;
                s2 = (s2 + s1) % MOD;
            }
            (s2 << 16) | s1
        }

        fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(chunk_type);
            out.extend_from_slice(data);
            let crc = crc32(&out[start..]);
            out.extend_from_slice(&crc.to_be_bytes());
        }

        let row_bytes = (width as usize) * 4;
        assert_eq!(rgba.len(), row_bytes * (height as usize));

        let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
        for y in 0..(height as usize) {
            raw.push(0); // filter type None
            raw.extend_from_slice(&rgba[y * row_bytes..(y + 1) * row_bytes]);
        }

        let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65_535 + 1) * 5 + 6);
        zlib.extend_from_slice(&[0x78, 0x01]);
        let mut offset = 0;
        while offset < raw.len() {
            let end = (offset + 65_535).min(raw.len());
            let is_last = u8::from(end == raw.len());
            let len = (end - offset) as u16;
            zlib.push(is_last);
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&(!len).to_le_bytes());
            zlib.extend_from_slice(&raw[offset..end]);
            offset = end;
        }
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut out, b"IHDR", &ihdr);
        push_chunk(&mut out, b"IDAT", &zlib);
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn parse_attachment_variant_validates_and_rejects_invalid() {
        assert_eq!(
            parse_attachment_variant(None).unwrap(),
            AttachmentVariant::Original
        );
        assert_eq!(
            parse_attachment_variant(Some("original")).unwrap(),
            AttachmentVariant::Original
        );
        assert_eq!(
            parse_attachment_variant(Some("preview")).unwrap(),
            AttachmentVariant::Preview
        );

        for invalid in ["", "thumb", "PREVIEW", "../etc/passwd", "preview/../../x"] {
            let err = parse_attachment_variant(Some(invalid)).expect_err("must reject invalid");
            assert_eq!(err.0.code, ErrorCode::BadRequest);
            assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn should_generate_preview_skips_non_images_gifs_and_small_images() {
        assert!(!should_generate_preview(
            "file",
            "application/pdf",
            None,
            None,
            500_000
        ));
        assert!(!should_generate_preview(
            "image",
            "image/gif",
            Some(1200),
            Some(900),
            800_000
        ));
        assert!(!should_generate_preview(
            "image",
            "image/webp",
            Some(480),
            Some(320),
            PREVIEW_SMALL_FILE_BYTES
        ));
        assert!(should_generate_preview(
            "image",
            "image/webp",
            Some(480),
            Some(480),
            PREVIEW_SMALL_FILE_BYTES + 1
        ));
        assert!(should_generate_preview(
            "image",
            "image/webp",
            Some(1280),
            Some(720),
            20_000
        ));
        assert!(should_generate_preview(
            "image",
            "image/png",
            None,
            None,
            10_000
        ));
    }

    #[test]
    fn preview_etag_is_distinct_with_p480_prefix_and_strong_if_range() {
        let sha = [0xab_u8; 32];
        let orig_etag = format!("\"{}\"", hex_encode(&sha));
        let prev_etag = preview_etag_for_sha256(&sha);

        assert_ne!(prev_etag, orig_etag);
        assert!(prev_etag.starts_with("\"p480-"));
        assert!(prev_etag.ends_with('"'));
        assert!(if_range_matches_strong(&prev_etag, &prev_etag));
        assert!(!if_range_matches_strong(&orig_etag, &prev_etag));
        assert!(!if_range_matches_strong(
            &format!("W/{prev_etag}"),
            &prev_etag
        ));
    }

    #[tokio::test]
    async fn ensure_preview_file_generates_opaque_and_transparent_previews_and_caches() {
        let base = std::env::temp_dir().join(format!("rudis-preview-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).expect("create temp dir");
        let sem = Arc::new(tokio::sync::Semaphore::new(2));
        let preview_locks = PreviewLockMap::new();

        // 1. Large opaque 960x640 image -> <= 480px preview, much smaller than original.
        let (ow, oh) = (960u32, 640u32);
        let mut opaque_rgba = vec![0u8; (ow * oh * 4) as usize];
        for y in 0..oh {
            for x in 0..ow {
                let idx = ((y * ow + x) * 4) as usize;
                opaque_rgba[idx] = ((x * 255) / ow) as u8;
                opaque_rgba[idx + 1] = ((y * 255) / oh) as u8;
                opaque_rgba[idx + 2] = (((x ^ y) * 3) & 0xFF) as u8;
                opaque_rgba[idx + 3] = 255;
            }
        }
        let opaque_png = encode_test_png_rgba(ow, oh, &opaque_rgba);
        let opaque_id = Uuid::new_v4();
        let opaque_path = base.join(format!("{opaque_id}.png"));
        std::fs::write(&opaque_path, &opaque_png).expect("write opaque png");

        let (mut file, len) =
            ensure_preview_file(&base, &opaque_path, opaque_id, &sem, &preview_locks)
                .await
                .expect("opaque preview should succeed");
        let mut preview_bytes = Vec::new();
        file.read_to_end(&mut preview_bytes)
            .await
            .expect("read preview bytes");
        assert_eq!(preview_bytes.len() as u64, len);
        assert!(
            preview_bytes.len() < opaque_png.len() / 5,
            "preview ({} B) should be much smaller than original ({} B)",
            preview_bytes.len(),
            opaque_png.len()
        );
        let decoded = rudis_media::decode_image_premul(
            &preview_bytes,
            rudis_media::MAX_IMAGE_DIM,
            rudis_media::MAX_IMAGE_PIXELS,
        )
        .expect("decode opaque preview");
        assert!(decoded.w.max(decoded.h) <= PREVIEW_IMAGE_MAX_DIM);
        assert!(!decoded.has_alpha);

        // Disk cache hit: preview file exists beside original and is reused even if original changes.
        let cached_path = preview_disk_path(&opaque_path, opaque_id);
        assert!(cached_path.is_file());
        let (_cached_file, cached_len) =
            ensure_preview_file(&base, &opaque_path, opaque_id, &sem, &preview_locks)
                .await
                .expect("second call hits disk cache");
        assert_eq!(cached_len, len);

        // 2. Large transparent 800x600 PNG -> <= 480px preview preserving alpha < 255.
        let (tw, th) = (800u32, 600u32);
        let mut alpha_rgba = vec![0u8; (tw * th * 4) as usize];
        for y in 0..th {
            for x in 0..tw {
                let idx = ((y * tw + x) * 4) as usize;
                alpha_rgba[idx] = 200;
                alpha_rgba[idx + 1] = 100;
                alpha_rgba[idx + 2] = 50;
                alpha_rgba[idx + 3] = if x < tw / 2 { 128 } else { 255 };
            }
        }
        let alpha_png = encode_test_png_rgba(tw, th, &alpha_rgba);
        let alpha_id = Uuid::new_v4();
        let alpha_path = base.join(format!("{alpha_id}.png"));
        std::fs::write(&alpha_path, &alpha_png).expect("write alpha png");

        let (mut alpha_file, _) =
            ensure_preview_file(&base, &alpha_path, alpha_id, &sem, &preview_locks)
                .await
                .expect("transparent preview should succeed");
        let mut alpha_preview = Vec::new();
        alpha_file
            .read_to_end(&mut alpha_preview)
            .await
            .expect("read alpha preview");
        let decoded_alpha = rudis_media::decode_image_premul(
            &alpha_preview,
            rudis_media::MAX_IMAGE_DIM,
            rudis_media::MAX_IMAGE_PIXELS,
        )
        .expect("decode alpha preview");
        assert!(decoded_alpha.w.max(decoded_alpha.h) <= PREVIEW_IMAGE_MAX_DIM);
        assert!(decoded_alpha.has_alpha, "transparent PNG must retain alpha");

        // 3. Corrupt input -> graceful None fallback (not error/panic).
        let corrupt_id = Uuid::new_v4();
        let corrupt_path = base.join(format!("{corrupt_id}.webp"));
        std::fs::write(&corrupt_path, b"not a valid image").expect("write corrupt file");
        assert!(
            ensure_preview_file(&base, &corrupt_path, corrupt_id, &sem, &preview_locks)
                .await
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ensure_preview_file_concurrent_calls_single_flight_and_no_leftover_tmp() {
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-preview-race-test-{}", Uuid::new_v4()));
        let shard_dir = storage_dir.join("aa").join("bb");
        std::fs::create_dir_all(&shard_dir).expect("create shard dir");

        let (ow, oh) = (960u32, 640u32);
        let mut rgba = vec![0u8; (ow * oh * 4) as usize];
        for y in 0..oh {
            for x in 0..ow {
                let idx = ((y * ow + x) * 4) as usize;
                rgba[idx] = ((x * 255) / ow) as u8;
                rgba[idx + 1] = ((y * 255) / oh) as u8;
                rgba[idx + 2] = 90;
                rgba[idx + 3] = 255;
            }
        }
        let png_bytes = encode_test_png_rgba(ow, oh, &rgba);
        let att_id = Uuid::new_v4();
        let orig_path = shard_dir.join(format!("{att_id}.png"));
        std::fs::write(&orig_path, &png_bytes).expect("write original png");

        let sem = Arc::new(tokio::sync::Semaphore::new(IMAGE_TRANSCODE_CONCURRENCY));
        let preview_locks = Arc::new(PreviewLockMap::new());

        let mut handles = Vec::new();
        for _ in 0..6 {
            let s_dir = storage_dir.clone();
            let o_path = orig_path.clone();
            let sem_c = Arc::clone(&sem);
            let locks_c = Arc::clone(&preview_locks);
            handles.push(tokio::spawn(async move {
                let (mut file, len) =
                    ensure_preview_file(&s_dir, &o_path, att_id, &sem_c, &locks_c)
                        .await
                        .expect("concurrent preview call must succeed");
                let mut buf = Vec::new();
                file.read_to_end(&mut buf).await.expect("read preview");
                assert_eq!(buf.len() as u64, len);
                buf
            }));
        }

        let mut first_bytes: Option<Vec<u8>> = None;
        for handle in handles {
            let bytes = handle.await.expect("join preview task");
            assert!(!bytes.is_empty());
            if let Some(ref expected) = first_bytes {
                assert_eq!(&bytes, expected);
            } else {
                first_bytes = Some(bytes);
            }
        }

        // No temp files left in storage_dir/.tmp or in the shard directory.
        let tmp_dir = storage_dir.join(".tmp");
        assert!(tmp_dir.is_dir(), ".tmp dir should exist under storage_dir");
        let tmp_entries: Vec<_> = std::fs::read_dir(&tmp_dir)
            .expect("read .tmp dir")
            .collect();
        assert!(
            tmp_entries.is_empty(),
            "no leftover preview temp files in .tmp"
        );

        let shard_files: Vec<String> = std::fs::read_dir(&shard_dir)
            .expect("read shard dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(shard_files.len(), 2);
        assert!(shard_files.iter().all(|name| !name.ends_with(".tmp")));

        // Simulated crash orphan in storage_dir/.tmp is cleaned by sweep_stale_tmp_uploads.
        let orphan_tmp = tmp_dir.join(format!("preview-{att_id}_p480.{}.tmp", Uuid::new_v4()));
        std::fs::write(&orphan_tmp, b"partial").expect("write orphan preview tmp");
        assert_eq!(sweep_stale_tmp_uploads(&storage_dir, Duration::ZERO), 1);
        assert!(!orphan_tmp.exists());

        let _ = std::fs::remove_dir_all(&storage_dir);
    }

    #[tokio::test]
    async fn download_response_sets_x_rudis_variant_header_for_preview_small_and_original() {
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-variant-hdr-test-{}", Uuid::new_v4()));
        let shard_dir = storage_dir.join("12").join("34");
        std::fs::create_dir_all(&shard_dir).expect("create shard dir");

        let sem = Arc::new(tokio::sync::Semaphore::new(IMAGE_TRANSCODE_CONCURRENCY));
        let preview_locks = PreviewLockMap::new();

        // 1. Large image (960x640) -> ?variant=preview serves preview on 200, 206, and 416;
        //    default (Original) serves original.
        let (lw, lh) = (960u32, 640u32);
        let mut large_rgba = vec![0u8; (lw * lh * 4) as usize];
        for y in 0..lh {
            for x in 0..lw {
                let idx = ((y * lw + x) * 4) as usize;
                large_rgba[idx] = ((x * 255) / lw) as u8;
                large_rgba[idx + 1] = ((y * 255) / lh) as u8;
                large_rgba[idx + 2] = 180;
                large_rgba[idx + 3] = 255;
            }
        }
        let large_png = encode_test_png_rgba(lw, lh, &large_rgba);
        let large_id = Uuid::new_v4();
        let large_rel = format!("12/34/{large_id}.png");
        std::fs::write(storage_dir.join(&large_rel), &large_png).expect("write large png");
        let large_sha = [0x11_u8; 32];

        let resp_preview_200 = build_attachment_download_response(
            &storage_dir,
            &sem,
            &preview_locks,
            AttachmentDownloadMeta {
                attachment_id: large_id,
                variant: AttachmentVariant::Preview,
                kind_str: "image",
                original_filename: "large.png",
                mime_type: "image/png".to_owned(),
                size_bytes: large_png.len() as i64,
                storage_rel_path: &large_rel,
                sha256: &large_sha,
                width: Some(lw as i32),
                height: Some(lh as i32),
            },
            &HeaderMap::new(),
        )
        .await
        .expect("large preview 200");
        assert_eq!(resp_preview_200.status(), StatusCode::OK);
        assert_eq!(
            resp_preview_200
                .headers()
                .get(&X_RUDIS_VARIANT)
                .and_then(|v| v.to_str().ok()),
            Some("preview")
        );
        assert_eq!(
            resp_preview_200
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/webp")
        );

        let mut range_headers = HeaderMap::new();
        range_headers.insert(RANGE, HeaderValue::from_static("bytes=0-15"));
        let resp_preview_206 = build_attachment_download_response(
            &storage_dir,
            &sem,
            &preview_locks,
            AttachmentDownloadMeta {
                attachment_id: large_id,
                variant: AttachmentVariant::Preview,
                kind_str: "image",
                original_filename: "large.png",
                mime_type: "image/png".to_owned(),
                size_bytes: large_png.len() as i64,
                storage_rel_path: &large_rel,
                sha256: &large_sha,
                width: Some(lw as i32),
                height: Some(lh as i32),
            },
            &range_headers,
        )
        .await
        .expect("large preview 206");
        assert_eq!(resp_preview_206.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp_preview_206
                .headers()
                .get(&X_RUDIS_VARIANT)
                .and_then(|v| v.to_str().ok()),
            Some("preview")
        );

        let mut bad_range_headers = HeaderMap::new();
        bad_range_headers.insert(RANGE, HeaderValue::from_static("bytes=99999999-"));
        let resp_preview_416 = build_attachment_download_response(
            &storage_dir,
            &sem,
            &preview_locks,
            AttachmentDownloadMeta {
                attachment_id: large_id,
                variant: AttachmentVariant::Preview,
                kind_str: "image",
                original_filename: "large.png",
                mime_type: "image/png".to_owned(),
                size_bytes: large_png.len() as i64,
                storage_rel_path: &large_rel,
                sha256: &large_sha,
                width: Some(lw as i32),
                height: Some(lh as i32),
            },
            &bad_range_headers,
        )
        .await
        .expect("large preview 416");
        assert_eq!(resp_preview_416.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            resp_preview_416
                .headers()
                .get(&X_RUDIS_VARIANT)
                .and_then(|v| v.to_str().ok()),
            Some("preview")
        );

        let resp_original = build_attachment_download_response(
            &storage_dir,
            &sem,
            &preview_locks,
            AttachmentDownloadMeta {
                attachment_id: large_id,
                variant: AttachmentVariant::Original,
                kind_str: "image",
                original_filename: "large.png",
                mime_type: "image/png".to_owned(),
                size_bytes: large_png.len() as i64,
                storage_rel_path: &large_rel,
                sha256: &large_sha,
                width: Some(lw as i32),
                height: Some(lh as i32),
            },
            &HeaderMap::new(),
        )
        .await
        .expect("large original 200");
        assert_eq!(resp_original.status(), StatusCode::OK);
        assert_eq!(
            resp_original
                .headers()
                .get(&X_RUDIS_VARIANT)
                .and_then(|v| v.to_str().ok()),
            Some("original")
        );

        // 2. Small image (<=480px, <=40 KiB) with ?variant=preview -> serves original.
        let (sw, sh) = (64u32, 64u32);
        let small_rgba = vec![120u8; (sw * sh * 4) as usize];
        let small_png = encode_test_png_rgba(sw, sh, &small_rgba);
        assert!(small_png.len() as u64 <= PREVIEW_SMALL_FILE_BYTES);
        let small_id = Uuid::new_v4();
        let small_rel = format!("12/34/{small_id}.png");
        std::fs::write(storage_dir.join(&small_rel), &small_png).expect("write small png");
        let small_sha = [0x22_u8; 32];

        let resp_small = build_attachment_download_response(
            &storage_dir,
            &sem,
            &preview_locks,
            AttachmentDownloadMeta {
                attachment_id: small_id,
                variant: AttachmentVariant::Preview,
                kind_str: "image",
                original_filename: "small.png",
                mime_type: "image/png".to_owned(),
                size_bytes: small_png.len() as i64,
                storage_rel_path: &small_rel,
                sha256: &small_sha,
                width: Some(sw as i32),
                height: Some(sh as i32),
            },
            &HeaderMap::new(),
        )
        .await
        .expect("small image preview request 200");
        assert_eq!(resp_small.status(), StatusCode::OK);
        assert_eq!(
            resp_small
                .headers()
                .get(&X_RUDIS_VARIANT)
                .and_then(|v| v.to_str().ok()),
            Some("original")
        );
        assert_eq!(
            resp_small
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );

        // 3. Corrupt image with ?variant=preview -> falls back to original with header "original".
        let corrupt_id = Uuid::new_v4();
        let corrupt_rel = format!("12/34/{corrupt_id}.webp");
        let corrupt_bytes = b"not a valid webp";
        std::fs::write(storage_dir.join(&corrupt_rel), corrupt_bytes).expect("write corrupt");
        let corrupt_sha = [0x33_u8; 32];

        let resp_corrupt = build_attachment_download_response(
            &storage_dir,
            &sem,
            &preview_locks,
            AttachmentDownloadMeta {
                attachment_id: corrupt_id,
                variant: AttachmentVariant::Preview,
                kind_str: "image",
                original_filename: "corrupt.webp",
                mime_type: "image/webp".to_owned(),
                size_bytes: corrupt_bytes.len() as i64,
                storage_rel_path: &corrupt_rel,
                sha256: &corrupt_sha,
                width: Some(1024),
                height: Some(768),
            },
            &HeaderMap::new(),
        )
        .await
        .expect("corrupt fallback 200");
        assert_eq!(resp_corrupt.status(), StatusCode::OK);
        assert_eq!(
            resp_corrupt
                .headers()
                .get(&X_RUDIS_VARIANT)
                .and_then(|v| v.to_str().ok()),
            Some("original")
        );

        let _ = std::fs::remove_dir_all(&storage_dir);
    }
}
