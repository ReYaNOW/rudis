//! Resumable chunked attachment uploads (`init`, `chunk`, `complete`, `delete`),
//! `UploadLockMap`, per-user chunk rate limiting, and background GC + `.resumable/*.part` sweep.

use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rudis_proto::{
    AttachmentDto, AttachmentKind, AttachmentUploadMode, ErrorCode, MAX_IMAGE_UPLOAD_BYTES,
    ResumableUploadChunkResponse, ResumableUploadConflict, ResumableUploadInitRequest,
    ResumableUploadInitResponse, ResumableUploadStatus, sanitize_filename,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{ApiJson, AppError, AuthUser, RATE_LIMIT_MAX_ENTRIES, UserRateScope};
use crate::routes_attachments::{
    FinalizedAttachment, StagedAttachmentInput, TempFileGuard, finalize_staged_attachment,
    hex_encode, sanitize_file_mime,
};
use crate::routes_chats::{lock_chat_sequences, require_active_member};

/// Subdirectory under `storage_dir` for in-progress resumable `.part` files
/// (isolated from `storage_dir/.tmp` so 6-hour `.tmp` GC never deletes 24-hour uploads).
pub const RESUMABLE_DIR_NAME: &str = ".resumable";

/// Default chunk size advertised to clients on `init` (256 KiB).
pub const DEFAULT_RESUMABLE_CHUNK_SIZE: u32 = 256 * 1024;

/// Maximum bytes allowed per single `PUT /chunk` request (256 KiB).
pub const MAX_CHUNK_BYTES: usize = 256 * 1024;

/// Maximum concurrent active (`uploading` and unexpired) resumable uploads per user.
pub const MAX_ACTIVE_UPLOADS_PER_USER: i64 = 4;

/// Lifetime of a resumable upload before expiration (24 hours).
pub const UPLOAD_TTL_HOURS: i64 = 24;

/// Per-user rate limit for `PUT /api/v1/uploads/{upload_id}/chunk` (requests per minute).
pub const CHUNK_UPLOAD_RPM: u32 = 240;

/// Minimum age of an orphan `.resumable/*.part` file before disk sweep removes it (5 minutes).
pub const RESUMABLE_ORPHAN_MIN_AGE: Duration = Duration::from_secs(5 * 60);

const CHUNK_RATE_WINDOW: Duration = Duration::from_secs(60);
const CHUNK_RATE_ENTRY_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Copy, Debug)]
struct ChunkRateBucket {
    window_start: Instant,
    last_seen: Instant,
    count: u32,
}

/// In-process per-`upload_id` mutex map (`Weak<tokio::sync::Mutex<()>>`) with safe dead-entry
/// pruning under the map lock, plus a bounded per-user rate limiter for `PUT /chunk`.
#[derive(Default)]
pub struct UploadLockMap {
    locks: StdMutex<HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>>,
    chunk_rates: StdMutex<HashMap<Uuid, ChunkRateBucket>>,
}

impl UploadLockMap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the existing live mutex for `upload_id` or inserts a new one,
    /// guaranteeing two distinct mutexes are never handed out concurrently for the same ID.
    #[must_use]
    pub fn get_or_create(&self, upload_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&upload_id).and_then(Weak::upgrade) {
            return existing;
        }
        if map.len() >= 64 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(upload_id, Arc::downgrade(&mutex));
        mutex
    }

    /// Removes all dead `Weak` entries (`strong_count == 0`) under the map lock.
    pub fn prune_dead(&self) -> usize {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        let before = map.len();
        map.retain(|_, weak| weak.strong_count() > 0);
        before.saturating_sub(map.len())
    }

    /// Enforces the per-user `CHUNK_UPLOAD_RPM` (240 req/min) limit for `PUT /chunk`.
    pub fn check_chunk_rate_limit(&self, user_id: Uuid) -> Result<(), AppError> {
        self.check_chunk_rate_limit_at(user_id, Instant::now())
    }

    fn check_chunk_rate_limit_at(&self, user_id: Uuid, now: Instant) -> Result<(), AppError> {
        let mut map = self.chunk_rates.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= RATE_LIMIT_MAX_ENTRIES {
            map.retain(|_, b| now.saturating_duration_since(b.last_seen) < CHUNK_RATE_ENTRY_TTL);
            if map.len() >= RATE_LIMIT_MAX_ENTRIES
                && let Some((&oldest_key, _)) = map.iter().min_by_key(|(_, b)| b.last_seen)
            {
                map.remove(&oldest_key);
            }
        }

        let bucket = map.entry(user_id).or_insert(ChunkRateBucket {
            window_start: now,
            last_seen: now,
            count: 0,
        });
        bucket.last_seen = now;
        if now.saturating_duration_since(bucket.window_start) >= CHUNK_RATE_WINDOW {
            bucket.window_start = now;
            bucket.count = 0;
        }
        if bucket.count >= CHUNK_UPLOAD_RPM {
            return Err(AppError::new(
                ErrorCode::RateLimited,
                "chunk upload rate limit exceeded",
            ));
        }
        bucket.count = bucket.count.saturating_add(1);
        Ok(())
    }
}

/// Returns the canonical path `storage_dir/.resumable/<upload_id>.part`.
#[must_use]
pub fn resumable_part_path(storage_dir: &Path, upload_id: Uuid) -> PathBuf {
    storage_dir
        .join(RESUMABLE_DIR_NAME)
        .join(format!("{upload_id}.part"))
}

fn gone_response(message: &str) -> Response {
    (
        StatusCode::GONE,
        Json(serde_json::json!({
            "code": "GONE",
            "message": message,
        })),
    )
        .into_response()
}

fn mode_to_str(mode: AttachmentUploadMode) -> &'static str {
    match mode {
        AttachmentUploadMode::Image => "image",
        AttachmentUploadMode::File => "file",
    }
}

fn str_to_mode(raw: &str) -> Option<AttachmentUploadMode> {
    match raw {
        "image" => Some(AttachmentUploadMode::Image),
        "file" => Some(AttachmentUploadMode::File),
        _ => None,
    }
}

pub(crate) fn validate_chunk_bounds(offset: u64, chunk_len: usize) -> Result<(u64, i64), AppError> {
    if chunk_len == 0 {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "empty chunk is not allowed",
        ));
    }
    if chunk_len > MAX_CHUNK_BYTES {
        return Err(AppError::new(
            ErrorCode::PayloadTooLarge,
            "chunk exceeds maximum allowed size",
        ));
    }
    let chunk_len_u64 = u64::try_from(chunk_len)
        .map_err(|_| AppError::new(ErrorCode::BadRequest, "chunk length overflow"))?;
    let end_offset = offset
        .checked_add(chunk_len_u64)
        .ok_or_else(|| AppError::new(ErrorCode::BadRequest, "chunk offset overflow"))?;
    let end_offset_i64 = i64::try_from(end_offset)
        .map_err(|_| AppError::new(ErrorCode::BadRequest, "chunk offset overflow"))?;
    Ok((end_offset, end_offset_i64))
}

pub(crate) fn validate_sha256_expected(raw: Option<&str>) -> Result<Option<String>, AppError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "sha256_expected must be a 64-character hex string",
        ));
    }
    Ok(Some(trimmed.to_ascii_lowercase()))
}

async fn load_attachment_dto(
    pool: &PgPool,
    attachment_id: Uuid,
) -> Result<Option<AttachmentDto>, AppError> {
    let Some(row) = sqlx::query(
        "SELECT id, chat_id, uploader_id, kind, original_filename, mime_type, \
                size_bytes, width, height, thumbhash, sha256, source_gif_key, created_at \
         FROM attachments \
         WHERE id = $1",
    )
    .bind(attachment_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };

    let kind_str: String = row.try_get("kind")?;
    let kind = if kind_str == "image" {
        AttachmentKind::Image
    } else {
        AttachmentKind::File
    };
    let width: Option<i32> = row.try_get("width")?;
    let height: Option<i32> = row.try_get("height")?;
    let sha256: Vec<u8> = row.try_get("sha256")?;

    Ok(Some(AttachmentDto {
        id: row.try_get("id")?,
        chat_id: row.try_get("chat_id")?,
        uploader_id: row.try_get("uploader_id")?,
        kind,
        original_filename: row.try_get("original_filename")?,
        mime_type: row.try_get("mime_type")?,
        size_bytes: row.try_get("size_bytes")?,
        width: width.and_then(|v| u32::try_from(v).ok()),
        height: height.and_then(|v| u32::try_from(v).ok()),
        thumbhash: row.try_get("thumbhash")?,
        sha256: Some(hex_encode(&sha256)),
        source_gif_key: row.try_get("source_gif_key")?,
        created_at: row.try_get("created_at")?,
    }))
}

struct ExistingInitRow {
    id: Uuid,
    mode: String,
    total_bytes: i64,
    received_bytes: i64,
    status: String,
    attachment_id: Option<Uuid>,
    expires_at: DateTime<Utc>,
}

async fn fetch_existing_init<'e, E>(
    executor: E,
    owner_id: Uuid,
    chat_id: Uuid,
    client_upload_id: Uuid,
) -> Result<Option<ExistingInitRow>, AppError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let Some(row) = sqlx::query(
        "SELECT id, mode, total_bytes, received_bytes, status, attachment_id, expires_at \
         FROM resumable_uploads \
         WHERE owner_id = $1 AND chat_id = $2 AND client_upload_id = $3",
    )
    .bind(owner_id)
    .bind(chat_id)
    .bind(client_upload_id)
    .fetch_optional(executor)
    .await?
    else {
        return Ok(None);
    };

    Ok(Some(ExistingInitRow {
        id: row.try_get("id")?,
        mode: row.try_get("mode")?,
        total_bytes: row.try_get("total_bytes")?,
        received_bytes: row.try_get("received_bytes")?,
        status: row.try_get("status")?,
        attachment_id: row.try_get("attachment_id")?,
        expires_at: row.try_get("expires_at")?,
    }))
}

async fn resolve_existing_init(
    pool: &PgPool,
    existing: ExistingInitRow,
    expected_mode: &str,
    expected_total_bytes: i64,
) -> Result<Response, AppError> {
    if existing.mode != expected_mode || existing.total_bytes != expected_total_bytes {
        return Err(AppError::new(
            ErrorCode::Conflict,
            "client_upload_id already exists with different mode or total_bytes",
        ));
    }

    match existing.status.as_str() {
        "aborted" => Ok(gone_response("upload was aborted")),
        "completed" => {
            let Some(att_id) = existing.attachment_id else {
                return Ok(gone_response("completed attachment no longer exists"));
            };
            let Some(dto) = load_attachment_dto(pool, att_id).await? else {
                return Ok(gone_response("completed attachment no longer exists"));
            };
            let resp = ResumableUploadInitResponse {
                upload_id: existing.id,
                chunk_size: DEFAULT_RESUMABLE_CHUNK_SIZE,
                received_bytes: existing.received_bytes,
                status: ResumableUploadStatus::Completed,
                attachment: Some(dto),
            };
            Ok((StatusCode::OK, Json(resp)).into_response())
        }
        "uploading" => {
            if existing.expires_at <= Utc::now() {
                return Ok(gone_response("upload has expired"));
            }
            let resp = ResumableUploadInitResponse {
                upload_id: existing.id,
                chunk_size: DEFAULT_RESUMABLE_CHUNK_SIZE,
                received_bytes: existing.received_bytes,
                status: ResumableUploadStatus::Uploading,
                attachment: None,
            };
            Ok((StatusCode::OK, Json(resp)).into_response())
        }
        _ => Ok(gone_response("upload is no longer active")),
    }
}

/// `POST /api/v1/chats/{chat_id}/uploads/init` — initializes or resumes a chunked upload.
pub async fn init_upload(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(chat_id): AxumPath<Uuid>,
    ApiJson(req): ApiJson<ResumableUploadInitRequest>,
) -> Result<Response, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::AttachmentUpload)?;

    {
        let mut conn = state.pool.acquire().await?;
        let _membership = require_active_member(&mut conn, chat_id, auth.user_id).await?;
    }

    let original_filename = sanitize_filename(&req.filename)?;
    let sanitized_mime = sanitize_file_mime(Some(&req.mime_type));
    let sha256_expected = validate_sha256_expected(req.sha256_expected.as_deref())?;

    if req.total_bytes <= 0 {
        return Err(AppError::new(
            ErrorCode::AttachmentInvalid,
            "empty attachment is not allowed",
        ));
    }
    let total_bytes_u64 = u64::try_from(req.total_bytes)
        .map_err(|_| AppError::new(ErrorCode::AttachmentInvalid, "invalid total_bytes"))?;

    let max_attachment_bytes: i64 =
        sqlx::query_scalar("SELECT max_attachment_bytes FROM server_settings WHERE id = 1")
            .fetch_one(&state.pool)
            .await?;
    let max_setting_u64 = u64::try_from(max_attachment_bytes).unwrap_or(0);
    let effective_limit = match req.mode {
        AttachmentUploadMode::Image => max_setting_u64.min(MAX_IMAGE_UPLOAD_BYTES),
        AttachmentUploadMode::File => max_setting_u64,
    };
    if total_bytes_u64 > effective_limit {
        return Err(AppError::new(
            ErrorCode::PayloadTooLarge,
            "attachment exceeds maximum allowed size",
        ));
    }

    let mode_str = mode_to_str(req.mode);

    if let Some(existing) =
        fetch_existing_init(&state.pool, auth.user_id, chat_id, req.client_upload_id).await?
    {
        return resolve_existing_init(&state.pool, existing, mode_str, req.total_bytes).await;
    }

    let upload_id = Uuid::new_v4();
    let now = Utc::now();
    let expires_at = now + ChronoDuration::hours(UPLOAD_TTL_HOURS);

    // Prepare `.resumable/<upload_id>.part` under TempFileGuard BEFORE opening the DB transaction
    // so no disk I/O runs while holding the `users FOR UPDATE` row lock.
    let resumable_dir = state.config.storage_dir.join(RESUMABLE_DIR_NAME);
    tokio::fs::create_dir_all(&resumable_dir)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, dir = %resumable_dir.display(), "failed to create .resumable dir");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;

    let part_path = resumable_part_path(&state.config.storage_dir, upload_id);
    let mut part_guard = TempFileGuard::new(part_path.clone());
    File::create(&part_path).await.map_err(|err| {
        tracing::error!(error = %err, path = %part_path.display(), "failed to create resumable part file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;

    enum InitTxOutcome {
        Created,
        Existing(ExistingInitRow),
        QuotaExceeded,
        Conflict,
    }

    let tx_outcome = {
        let mut tx = state.pool.begin().await?;
        let _locked_user: Uuid =
            sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR UPDATE")
                .bind(auth.user_id)
                .fetch_one(&mut *tx)
                .await?;

        if let Some(existing) =
            fetch_existing_init(&mut *tx, auth.user_id, chat_id, req.client_upload_id).await?
        {
            tx.rollback().await?;
            InitTxOutcome::Existing(existing)
        } else {
            let active_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) \
                 FROM resumable_uploads \
                 WHERE owner_id = $1 AND status = 'uploading' AND expires_at > now()",
            )
            .bind(auth.user_id)
            .fetch_one(&mut *tx)
            .await?;

            if active_count >= MAX_ACTIVE_UPLOADS_PER_USER {
                tx.rollback().await?;
                InitTxOutcome::QuotaExceeded
            } else {
                let inserted_id: Option<Uuid> = sqlx::query_scalar(
                    "INSERT INTO resumable_uploads \
                        (id, owner_id, chat_id, client_upload_id, mode, filename, mime_type, \
                         total_bytes, received_bytes, sha256_expected, status, created_at, expires_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 0, $9, 'uploading', $10, $11) \
                     ON CONFLICT (owner_id, chat_id, client_upload_id) DO NOTHING \
                     RETURNING id",
                )
                .bind(upload_id)
                .bind(auth.user_id)
                .bind(chat_id)
                .bind(req.client_upload_id)
                .bind(mode_str)
                .bind(&original_filename)
                .bind(&sanitized_mime)
                .bind(req.total_bytes)
                .bind(sha256_expected.as_deref())
                .bind(now)
                .bind(expires_at)
                .fetch_optional(&mut *tx)
                .await?;

                if inserted_id.is_some() {
                    tx.commit().await?;
                    InitTxOutcome::Created
                } else {
                    let existing =
                        fetch_existing_init(&mut *tx, auth.user_id, chat_id, req.client_upload_id)
                            .await?;
                    tx.rollback().await?;
                    match existing {
                        Some(row) => InitTxOutcome::Existing(row),
                        None => InitTxOutcome::Conflict,
                    }
                }
            }
        }
    };

    match tx_outcome {
        InitTxOutcome::Created => {
            part_guard.disarm();
            let resp = ResumableUploadInitResponse {
                upload_id,
                chunk_size: DEFAULT_RESUMABLE_CHUNK_SIZE,
                received_bytes: 0,
                status: ResumableUploadStatus::Uploading,
                attachment: None,
            };
            Ok((StatusCode::CREATED, Json(resp)).into_response())
        }
        InitTxOutcome::Existing(existing) => {
            part_guard.cleanup().await;
            resolve_existing_init(&state.pool, existing, mode_str, req.total_bytes).await
        }
        InitTxOutcome::QuotaExceeded => {
            part_guard.cleanup().await;
            Err(AppError::new(
                ErrorCode::RateLimited,
                "too many active resumable uploads",
            ))
        }
        InitTxOutcome::Conflict => {
            part_guard.cleanup().await;
            Err(AppError::new(
                ErrorCode::Conflict,
                "concurrent upload initialization conflict",
            ))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ChunkUploadQuery {
    pub offset: u64,
}

/// `PUT /api/v1/uploads/{upload_id}/chunk?offset=<N>` — writes one chunk at `offset`.
pub async fn upload_chunk(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(upload_id): AxumPath<Uuid>,
    Query(query): Query<ChunkUploadQuery>,
    body: Bytes,
) -> Result<Response, AppError> {
    state.upload_locks.check_chunk_rate_limit(auth.user_id)?;

    // Validate body size and checked_add overflow BEFORE acquiring per-upload mutex.
    let (end_offset, end_offset_i64) = validate_chunk_bounds(query.offset, body.len())?;

    let lock = state.upload_locks.get_or_create(upload_id);
    let _guard = lock.lock().await;

    let Some(row) = sqlx::query(
        "SELECT owner_id, chat_id, total_bytes, received_bytes, status, expires_at \
         FROM resumable_uploads \
         WHERE id = $1",
    )
    .bind(upload_id)
    .fetch_optional(&state.pool)
    .await?
    else {
        return Err(AppError::new(ErrorCode::NotFound, "upload not found"));
    };

    let owner_id: Uuid = row.try_get("owner_id")?;
    if owner_id != auth.user_id {
        return Err(AppError::new(ErrorCode::NotFound, "upload not found"));
    }

    let chat_id: Uuid = row.try_get("chat_id")?;
    {
        let mut conn = state.pool.acquire().await?;
        let _membership = require_active_member(&mut conn, chat_id, auth.user_id).await?;
    }

    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    if expires_at <= Utc::now() {
        return Ok(gone_response("upload has expired"));
    }

    let status: String = row.try_get("status")?;
    if status != "uploading" {
        return Err(AppError::new(
            ErrorCode::Conflict,
            "upload is not in uploading state",
        ));
    }

    let total_bytes: i64 = row.try_get("total_bytes")?;
    let total_bytes_u64 = u64::try_from(total_bytes).unwrap_or(0);
    if end_offset > total_bytes_u64 {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "chunk exceeds declared total_bytes",
        ));
    }

    let received_bytes: i64 = row.try_get("received_bytes")?;
    let received_u64 = u64::try_from(received_bytes).unwrap_or(0);
    if query.offset != received_u64 {
        return Ok((
            StatusCode::CONFLICT,
            Json(ResumableUploadConflict { received_bytes }),
        )
            .into_response());
    }

    let part_path = resumable_part_path(&state.config.storage_dir, upload_id);
    let mut file = OpenOptions::new()
        .create(received_u64 == 0)
        .read(true)
        .write(true)
        .open(&part_path)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, path = %part_path.display(), "failed to open resumable part file");
            AppError::new(ErrorCode::InternalError, "upload part file integrity error")
        })?;

    let part_len = file
        .metadata()
        .await
        .map_err(|err| {
            tracing::error!(error = %err, path = %part_path.display(), "failed to stat resumable part file");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?
        .len();

    if part_len < received_u64 {
        tracing::error!(
            upload_id = %upload_id,
            part_len,
            received_u64,
            "resumable part file shorter than DB received_bytes"
        );
        return Err(AppError::new(
            ErrorCode::InternalError,
            "upload part file integrity error",
        ));
    }

    file.seek(SeekFrom::Start(query.offset))
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "failed to seek resumable part file");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
    file.write_all(&body).await.map_err(|err| {
        tracing::error!(error = %err, "failed to write resumable chunk");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    file.set_len(end_offset).await.map_err(|err| {
        tracing::error!(error = %err, "failed to truncate resumable part file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    file.flush().await.map_err(|err| {
        tracing::error!(error = %err, "failed to flush resumable part file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    drop(file);

    let updated = sqlx::query(
        "UPDATE resumable_uploads \
         SET received_bytes = $1 \
         WHERE id = $2 \
           AND status = 'uploading' \
           AND received_bytes = $3 \
           AND expires_at > now()",
    )
    .bind(end_offset_i64)
    .bind(upload_id)
    .bind(received_bytes)
    .execute(&state.pool)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(gone_response("upload expired or aborted"));
    }

    Ok((
        StatusCode::OK,
        Json(ResumableUploadChunkResponse {
            upload_id,
            received_bytes: end_offset_i64,
            total_bytes,
        }),
    )
        .into_response())
}

fn is_terminal_complete_validation_error(err: &AppError) -> bool {
    matches!(
        err.0.code,
        ErrorCode::AttachmentInvalid | ErrorCode::PayloadTooLarge | ErrorCode::ValidationError
    )
}

async fn abort_failed_upload(pool: &PgPool, storage_dir: &Path, upload_id: Uuid) {
    if let Err(err) = sqlx::query(
        "UPDATE resumable_uploads \
         SET status = 'aborted' \
         WHERE id = $1 AND status = 'uploading'",
    )
    .bind(upload_id)
    .execute(pool)
    .await
    {
        tracing::warn!(
            upload_id = %upload_id,
            error = %err,
            "failed to mark terminally invalid resumable upload as aborted"
        );
    }

    let part_path = resumable_part_path(storage_dir, upload_id);
    if let Err(err) = tokio::fs::remove_file(&part_path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            upload_id = %upload_id,
            path = %part_path.display(),
            error = %err,
            "failed to remove terminally invalid upload part file"
        );
    }
}

/// `POST /api/v1/uploads/{upload_id}/complete` — validates, finalizes, and commits an attachment.
pub async fn complete_upload(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(upload_id): AxumPath<Uuid>,
) -> Result<Response, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::AttachmentUpload)?;

    let lock = state.upload_locks.get_or_create(upload_id);
    let _guard = lock.lock().await;

    let Some(row) = sqlx::query(
        "SELECT owner_id, chat_id, mode, filename, mime_type, total_bytes, \
                received_bytes, sha256_expected, status, attachment_id, expires_at \
         FROM resumable_uploads \
         WHERE id = $1",
    )
    .bind(upload_id)
    .fetch_optional(&state.pool)
    .await?
    else {
        return Err(AppError::new(ErrorCode::NotFound, "upload not found"));
    };

    let owner_id: Uuid = row.try_get("owner_id")?;
    if owner_id != auth.user_id {
        return Err(AppError::new(ErrorCode::NotFound, "upload not found"));
    }

    let status: String = row.try_get("status")?;
    // Review Focus #1: reject `aborted` (410 Gone) BEFORE inspecting or validating `.part`.
    if status == "aborted" {
        return Ok(gone_response("upload was aborted"));
    }

    let chat_id: Uuid = row.try_get("chat_id")?;
    {
        let mut conn = state.pool.acquire().await?;
        let _membership = require_active_member(&mut conn, chat_id, auth.user_id).await?;
    }

    if status == "completed" {
        let attachment_id: Option<Uuid> = row.try_get("attachment_id")?;
        let Some(att_id) = attachment_id else {
            return Ok(gone_response("completed attachment no longer exists"));
        };
        let Some(dto) = load_attachment_dto(&state.pool, att_id).await? else {
            return Ok(gone_response("completed attachment no longer exists"));
        };
        return Ok((StatusCode::OK, Json(dto)).into_response());
    }

    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    if expires_at <= Utc::now() {
        return Ok(gone_response("upload has expired"));
    }

    let total_bytes: i64 = row.try_get("total_bytes")?;
    let received_bytes: i64 = row.try_get("received_bytes")?;
    if received_bytes != total_bytes {
        return Err(AppError::new(ErrorCode::BadRequest, "upload is incomplete"));
    }

    let mode_str: String = row.try_get("mode")?;
    let mode = str_to_mode(&mode_str)
        .ok_or_else(|| AppError::new(ErrorCode::InternalError, "invalid upload mode"))?;
    let original_filename: String = row.try_get("filename")?;
    let mime_type_hint: String = row.try_get("mime_type")?;
    let sha256_expected: Option<String> = row.try_get("sha256_expected")?;
    let total_bytes_u64 = u64::try_from(total_bytes)
        .map_err(|_| AppError::new(ErrorCode::AttachmentInvalid, "invalid total_bytes"))?;

    let part_path = resumable_part_path(&state.config.storage_dir, upload_id);
    let mut part_file = match File::open(&part_path).await {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(gone_response("upload part file missing"));
        }
        Err(err) => {
            tracing::error!(error = %err, path = %part_path.display(), "failed to open part file for complete");
            return Err(AppError::new(ErrorCode::InternalError, "storage error"));
        }
    };

    let mut hasher = Sha256::new();
    let mut magic_prefix: Vec<u8> = Vec::with_capacity(32);
    let mut actual_len: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];

    loop {
        let n = part_file.read(&mut buf).await.map_err(|err| {
            tracing::error!(error = %err, "failed to read part file during complete");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        actual_len = actual_len.saturating_add(n as u64);
        if magic_prefix.len() < 32 {
            let take = (32 - magic_prefix.len()).min(n);
            magic_prefix.extend_from_slice(&slice[..take]);
        }
        hasher.update(slice);
    }
    drop(part_file);

    if actual_len != total_bytes_u64 {
        abort_failed_upload(&state.pool, &state.config.storage_dir, upload_id).await;
        return Err(AppError::new(
            ErrorCode::AttachmentInvalid,
            "uploaded file size does not match declared total_bytes",
        ));
    }

    let raw_sha256_bytes: Vec<u8> = hasher.finalize().to_vec();
    if let Some(expected_hex) = sha256_expected.as_deref() {
        let actual_hex = hex_encode(&raw_sha256_bytes);
        if actual_hex != expected_hex.to_ascii_lowercase() {
            abort_failed_upload(&state.pool, &state.config.storage_dir, upload_id).await;
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "sha256 mismatch",
            ));
        }
    }

    let attachment_id = Uuid::new_v4();
    let finalized = match finalize_staged_attachment(StagedAttachmentInput {
        source_path: &part_path,
        mode,
        attachment_id,
        total_bytes: total_bytes_u64,
        magic_prefix: &magic_prefix,
        raw_sha256_bytes,
        raw_mime: Some(&mime_type_hint),
        storage_dir: &state.config.storage_dir,
        image_transcode_sem: &state.image_transcode_sem,
        move_source: false,
    })
    .await
    {
        Ok(finalized) => finalized,
        Err(err) => {
            if is_terminal_complete_validation_error(&err) {
                abort_failed_upload(&state.pool, &state.config.storage_dir, upload_id).await;
            }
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

    enum CommitOutcome {
        Committed(DateTime<Utc>),
        Gone,
    }

    let commit_res: Result<CommitOutcome, AppError> = async {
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

        let updated = sqlx::query(
            "UPDATE resumable_uploads \
             SET status = 'completed', attachment_id = $1 \
             WHERE id = $2 AND status = 'uploading' AND expires_at > now()",
        )
        .bind(attachment_id)
        .bind(upload_id)
        .execute(&mut *tx)
        .await?;

        if updated.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(CommitOutcome::Gone);
        }

        tx.commit().await?;
        Ok(CommitOutcome::Committed(ts))
    }
    .await;

    let created_at = match commit_res {
        Ok(CommitOutcome::Committed(ts)) => ts,
        Ok(CommitOutcome::Gone) => {
            let _ = tokio::fs::remove_file(&final_path).await;
            return Ok(gone_response("upload expired or aborted"));
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&final_path).await;
            return Err(err);
        }
    };

    let _ = tokio::fs::remove_file(&part_path).await;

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

    Ok((StatusCode::CREATED, Json(dto)).into_response())
}

/// `DELETE /api/v1/uploads/{upload_id}` — aborts an active upload and deletes its `.part` file.
pub async fn delete_upload(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(upload_id): AxumPath<Uuid>,
) -> Result<StatusCode, AppError> {
    let lock = state.upload_locks.get_or_create(upload_id);
    let _guard = lock.lock().await;

    let Some(row) = sqlx::query("SELECT owner_id, status FROM resumable_uploads WHERE id = $1")
        .bind(upload_id)
        .fetch_optional(&state.pool)
        .await?
    else {
        return Err(AppError::new(ErrorCode::NotFound, "upload not found"));
    };

    let owner_id: Uuid = row.try_get("owner_id")?;
    if owner_id != auth.user_id {
        return Err(AppError::new(ErrorCode::NotFound, "upload not found"));
    }

    let status: String = row.try_get("status")?;
    if status == "completed" {
        return Err(AppError::new(
            ErrorCode::Conflict,
            "cannot abort a completed upload",
        ));
    }

    sqlx::query(
        "UPDATE resumable_uploads \
         SET status = 'aborted' \
         WHERE id = $1 AND status = 'uploading'",
    )
    .bind(upload_id)
    .execute(&state.pool)
    .await?;

    let part_path = resumable_part_path(&state.config.storage_dir, upload_id);
    if let Err(err) = tokio::fs::remove_file(&part_path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            upload_id = %upload_id,
            path = %part_path.display(),
            error = %err,
            "failed to remove aborted upload part file"
        );
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Runs one pass of resumable upload GC:
/// (a) deletes expired or aborted `resumable_uploads` rows and unlinks their `.part` files;
/// (b) sweeps orphan `.resumable/*.part` files older than `RESUMABLE_ORPHAN_MIN_AGE` that have
///     no active `uploading` row in Postgres.
pub async fn run_resumable_upload_gc_once(
    pool: &PgPool,
    storage_dir: &Path,
) -> Result<(u64, usize), AppError> {
    let deleted_ids: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM resumable_uploads \
         WHERE expires_at < now() OR status = 'aborted' \
         RETURNING id",
    )
    .fetch_all(pool)
    .await?;

    let deleted_rows = u64::try_from(deleted_ids.len()).unwrap_or(0);
    for id in deleted_ids {
        let part_path = resumable_part_path(storage_dir, id);
        if let Err(err) = tokio::fs::remove_file(&part_path).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                upload_id = %id,
                path = %part_path.display(),
                error = %err,
                "failed to remove expired/aborted resumable part file"
            );
        }
    }

    let swept_parts =
        sweep_orphan_resumable_parts(pool, storage_dir, RESUMABLE_ORPHAN_MIN_AGE).await?;
    Ok((deleted_rows, swept_parts))
}

/// Sweeps `.resumable/*.part` files older than `min_age` whose upload ID has no active
/// `uploading` row in `resumable_uploads` (including orphans left after `ON DELETE CASCADE`).
pub async fn sweep_orphan_resumable_parts(
    pool: &PgPool,
    storage_dir: &Path,
    min_age: Duration,
) -> Result<usize, AppError> {
    let dir = storage_dir.join(RESUMABLE_DIR_NAME);
    let now = SystemTime::now();

    let candidates: Vec<(Option<Uuid>, PathBuf)> = tokio::task::spawn_blocking(move || {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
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
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".part") else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            if age < min_age {
                continue;
            }
            out.push((Uuid::parse_str(stem).ok(), path));
        }
        out
    })
    .await
    .map_err(|err| {
        tracing::error!(error = %err, "resumable part scan task panicked");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;

    if candidates.is_empty() {
        return Ok(0);
    }

    let candidate_uuids: Vec<Uuid> = candidates.iter().filter_map(|(id, _)| *id).collect();
    let active_ids: HashSet<Uuid> = if candidate_uuids.is_empty() {
        HashSet::new()
    } else {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM resumable_uploads \
             WHERE status = 'uploading' AND id = ANY($1)",
        )
        .bind(&candidate_uuids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect()
    };

    let mut removed: usize = 0;
    for (maybe_id, path) in candidates {
        let is_active = maybe_id.is_some_and(|id| active_ids.contains(&id));
        if is_active {
            continue;
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                removed = removed.saturating_add(1);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to remove orphan resumable part file"
                );
            }
        }
    }

    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_lock_map_returns_same_arc_while_alive_and_prunes_dead_entries() {
        let map = UploadLockMap::new();
        let id = Uuid::new_v4();

        let lock1 = map.get_or_create(id);
        let lock2 = map.get_or_create(id);
        assert!(
            Arc::ptr_eq(&lock1, &lock2),
            "must return the exact same mutex while alive"
        );
        assert_eq!(map.prune_dead(), 0, "live lock must not be pruned");

        drop(lock1);
        drop(lock2);

        assert_eq!(map.prune_dead(), 1, "dead Weak entry must be pruned");
        let lock3 = map.get_or_create(id);
        let lock4 = map.get_or_create(id);
        assert!(Arc::ptr_eq(&lock3, &lock4));
    }

    #[test]
    fn upload_lock_map_auto_prunes_dead_entries_without_evicting_live_locks() {
        let map = UploadLockMap::new();
        let live_id = Uuid::new_v4();
        let live_lock = map.get_or_create(live_id);

        for _ in 0..80 {
            let dead_id = Uuid::new_v4();
            let _ = map.get_or_create(dead_id);
        }

        // Live lock must still be the exact same Arc after auto-pruning.
        let live_again = map.get_or_create(live_id);
        assert!(Arc::ptr_eq(&live_lock, &live_again));
        assert!(map.locks.lock().unwrap().len() <= 65);
    }

    #[test]
    fn chunk_rate_limiter_enforces_240_rpm_and_resets_after_window() {
        let map = UploadLockMap::new();
        let user_id = Uuid::new_v4();
        let t0 = Instant::now();

        for _ in 0..CHUNK_UPLOAD_RPM {
            map.check_chunk_rate_limit_at(user_id, t0)
                .expect("within limit");
        }
        let err = map
            .check_chunk_rate_limit_at(user_id, t0)
            .expect_err("241st request in same minute must fail");
        assert_eq!(err.0.code, ErrorCode::RateLimited);

        // Next window resets cleanly
        map.check_chunk_rate_limit_at(user_id, t0 + CHUNK_RATE_WINDOW)
            .expect("window reset");
    }

    #[test]
    fn chunk_bounds_rejects_empty_oversized_and_overflow() {
        assert_eq!(validate_chunk_bounds(0, 100).unwrap(), (100, 100));
        assert_eq!(
            validate_chunk_bounds(1024, MAX_CHUNK_BYTES).unwrap(),
            (
                1024 + MAX_CHUNK_BYTES as u64,
                (1024 + MAX_CHUNK_BYTES) as i64
            )
        );

        // Empty chunk -> 400
        assert_eq!(
            validate_chunk_bounds(0, 0).unwrap_err().0.code,
            ErrorCode::BadRequest
        );
        // Oversized chunk -> 413
        assert_eq!(
            validate_chunk_bounds(0, MAX_CHUNK_BYTES + 1)
                .unwrap_err()
                .0
                .code,
            ErrorCode::PayloadTooLarge
        );
        // u64 wrap-around overflow -> 400
        assert_eq!(
            validate_chunk_bounds(u64::MAX - 5, 16).unwrap_err().0.code,
            ErrorCode::BadRequest
        );
        // i64::MAX overflow -> 400
        assert_eq!(
            validate_chunk_bounds(i64::MAX as u64, 1)
                .unwrap_err()
                .0
                .code,
            ErrorCode::BadRequest
        );
    }

    #[test]
    fn validate_sha256_expected_accepts_64_hex_and_rejects_malformed() {
        assert_eq!(validate_sha256_expected(None).unwrap(), None);
        let upper = "A".repeat(64);
        assert_eq!(
            validate_sha256_expected(Some(&upper)).unwrap(),
            Some("a".repeat(64))
        );
        assert!(validate_sha256_expected(Some("not-hex")).is_err());
        assert!(validate_sha256_expected(Some(&"a".repeat(63))).is_err());
        assert!(validate_sha256_expected(Some(&"g".repeat(64))).is_err());
    }

    #[test]
    fn resumable_part_path_is_isolated_under_dot_resumable() {
        let id = Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap();
        let path = resumable_part_path(Path::new("/var/lib/rudis"), id);
        assert_eq!(
            path,
            PathBuf::from("/var/lib/rudis/.resumable/11111111-2222-4333-8444-555555555555.part")
        );
    }
}
