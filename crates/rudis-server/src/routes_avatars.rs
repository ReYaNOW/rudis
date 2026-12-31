//! User avatar upload (`PUT /api/v1/me/avatar`), removal (`DELETE /api/v1/me/avatar`),
//! and ETag-cached serving (`GET /api/v1/users/{user_id}/avatar`).

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rudis_media::process_avatar_image;
use rudis_proto::{ErrorCode, UserDto};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AppError, AuthUser, UserRateScope};
use crate::routes_attachments::{TempFileGuard, hex_encode, map_media_error};
use crate::routes_auth::{broadcast_user_updated, row_to_user_dto};

/// Maximum raw upload size accepted for a user avatar (8 MiB).
pub const MAX_AVATAR_UPLOAD_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum processed avatar size read from disk when serving (1 MiB).
const MAX_AVATAR_SERVE_BYTES: usize = 1024 * 1024;

const AVATAR_CACHE_CONTROL: &str = "private, max-age=86400";

fn etag_matches(if_none_match: &str, avatar_hash: &str) -> bool {
    for raw_tag in if_none_match.split(',') {
        let trimmed = raw_tag.trim();
        if trimmed == "*" {
            return true;
        }
        let without_weak = trimmed
            .strip_prefix("W/")
            .or_else(|| trimmed.strip_prefix("w/"))
            .unwrap_or(trimmed);
        let unquoted = without_weak
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(without_weak);
        if unquoted == avatar_hash {
            return true;
        }
    }
    false
}

/// `PUT /api/v1/me/avatar` — uploads, center-crops, resizes (<=256px), and stores a WebP avatar.
pub async fn put_my_avatar(
    State(state): State<AppState>,
    auth: AuthUser,
    mut multipart: Multipart,
) -> Result<Json<UserDto>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::AttachmentUpload)?;

    let mut field = loop {
        match multipart.next_field().await {
            Ok(Some(f)) => {
                if f.name() == Some("file") || f.file_name().is_some() {
                    break f;
                }
            }
            Ok(None) => {
                return Err(AppError::new(
                    ErrorCode::ValidationError,
                    "multipart payload is missing a file field",
                ));
            }
            Err(err) => {
                if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    return Err(AppError::new(
                        ErrorCode::PayloadTooLarge,
                        "avatar exceeds 8 MiB limit",
                    ));
                }
                return Err(AppError::new(
                    ErrorCode::BadRequest,
                    format!("invalid multipart upload: {err}"),
                ));
            }
        }
    };

    let mut raw_bytes = Vec::new();
    let mut total_bytes: u64 = 0;
    while let Some(chunk) = field.chunk().await.map_err(|err| {
        if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
            AppError::new(ErrorCode::PayloadTooLarge, "avatar exceeds 8 MiB limit")
        } else {
            AppError::new(
                ErrorCode::BadRequest,
                format!("failed to read multipart stream: {err}"),
            )
        }
    })? {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > MAX_AVATAR_UPLOAD_BYTES {
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "avatar exceeds 8 MiB limit",
            ));
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    if raw_bytes.is_empty() {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "avatar file is empty",
        ));
    }

    let permit = state
        .image_transcode_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| {
            AppError::new(
                ErrorCode::ServiceUnavailable,
                "image transcoder unavailable",
            )
        })?;

    let processed = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        process_avatar_image(&raw_bytes)
    })
    .await
    .map_err(|err| {
        tracing::error!(error = %err, "avatar processing task panicked");
        AppError::new(ErrorCode::InternalError, "avatar processing failed")
    })?
    .map_err(map_media_error)?;

    let avatar_hash = hex_encode(&Sha256::digest(&processed.webp_bytes));
    let hash_prefix = avatar_hash.get(..16).unwrap_or(&avatar_hash);
    let upload_id = Uuid::new_v4();
    let new_rel_path = format!(
        "avatars/{}_{}_{}.webp",
        auth.user_id, hash_prefix, upload_id
    );

    let tmp_dir = state.config.storage_dir.join(".tmp");
    tokio::fs::create_dir_all(&tmp_dir).await.map_err(|err| {
        tracing::error!(error = %err, dir = %tmp_dir.display(), "failed to create avatar temp dir");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;

    let tmp_path = tmp_dir.join(format!("avatar-{}.part", Uuid::new_v4()));
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
    let mut tmp_file = File::create(&tmp_path).await.map_err(|err| {
        tracing::error!(error = %err, path = %tmp_path.display(), "failed to create temp avatar file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    tmp_file
        .write_all(&processed.webp_bytes)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "failed to write temp avatar bytes");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
    tmp_file.sync_all().await.map_err(|err| {
        tracing::error!(error = %err, "failed to sync temp avatar file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    drop(tmp_file);

    let avatars_dir = state.config.storage_dir.join("avatars");
    tokio::fs::create_dir_all(&avatars_dir)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, dir = %avatars_dir.display(), "failed to create avatars dir");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;

    let dest_path = state.config.storage_dir.join(&new_rel_path);
    tokio::fs::rename(&tmp_path, &dest_path)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "failed to move avatar into storage");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
    tmp_guard.disarm();

    let mut observed_old_rel: Option<String> = None;
    let db_result: Result<UserDto, AppError> = async {
        let mut tx = state.pool.begin().await?;
        let old_row = sqlx::query(
            "SELECT avatar_rel_path FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(auth.user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "user not found"))?;
        observed_old_rel = old_row.try_get("avatar_rel_path")?;

        let updated_row = sqlx::query(
            "UPDATE users \
             SET avatar_rel_path = $2, avatar_hash = $3 \
             WHERE id = $1 AND deleted_at IS NULL \
             RETURNING id, username, display_name, kind, is_admin, disabled_at, \
                       created_at, last_seen_at, avatar_hash",
        )
        .bind(auth.user_id)
        .bind(&new_rel_path)
        .bind(&avatar_hash)
        .fetch_one(&mut *tx)
        .await?;

        let user = row_to_user_dto(&updated_row)?;
        tx.commit().await?;
        Ok(user)
    }
    .await;

    let user = match db_result {
        Ok(user) => user,
        Err(err) => {
            if observed_old_rel.as_deref() != Some(new_rel_path.as_str()) {
                let _ = tokio::fs::remove_file(&dest_path).await;
            }
            return Err(err);
        }
    };

    if let Some(old_rel) = observed_old_rel
        && !old_rel.is_empty()
        && old_rel != new_rel_path
    {
        let _ = tokio::fs::remove_file(state.config.storage_dir.join(&old_rel)).await;
    }

    broadcast_user_updated(&state, &user).await;
    Ok(Json(user))
}

/// `DELETE /api/v1/me/avatar` — clears the authenticated user's avatar.
pub async fn delete_my_avatar(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<UserDto>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::AttachmentUpload)?;

    let mut tx = state.pool.begin().await?;
    let old_row = sqlx::query(
        "SELECT id, username, display_name, kind, is_admin, disabled_at, \
                created_at, last_seen_at, avatar_rel_path, avatar_hash \
         FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(auth.user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "user not found"))?;
    let old_rel_path: Option<String> = old_row.try_get("avatar_rel_path")?;
    let old_hash: Option<String> = old_row.try_get("avatar_hash")?;

    if old_rel_path.is_none() && old_hash.is_none() {
        let user = row_to_user_dto(&old_row)?;
        tx.commit().await?;
        return Ok(Json(user));
    }

    let updated_row = sqlx::query(
        "UPDATE users \
         SET avatar_rel_path = NULL, avatar_hash = NULL \
         WHERE id = $1 AND deleted_at IS NULL \
         RETURNING id, username, display_name, kind, is_admin, disabled_at, \
                   created_at, last_seen_at, avatar_hash",
    )
    .bind(auth.user_id)
    .fetch_one(&mut *tx)
    .await?;

    let user = row_to_user_dto(&updated_row)?;
    tx.commit().await?;

    if let Some(old_rel) = old_rel_path
        && !old_rel.is_empty()
    {
        let _ = tokio::fs::remove_file(state.config.storage_dir.join(&old_rel)).await;
    }

    broadcast_user_updated(&state, &user).await;
    Ok(Json(user))
}

/// `GET /api/v1/users/{user_id}/avatar` — serves a user's WebP avatar with ETag / 304 support.
pub async fn get_user_avatar(
    State(state): State<AppState>,
    _auth: AuthUser,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<Uuid>,
) -> Result<Response, AppError> {
    let row = sqlx::query(
        "SELECT avatar_rel_path, avatar_hash \
         FROM users \
         WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "avatar not found"))?;

    let rel_path: Option<String> = row.try_get("avatar_rel_path")?;
    let avatar_hash: Option<String> = row.try_get("avatar_hash")?;

    let Some(rel_path) = rel_path.filter(|s| !s.is_empty()) else {
        return Err(AppError::new(ErrorCode::NotFound, "avatar not found"));
    };
    let Some(avatar_hash) = avatar_hash.filter(|s| !s.is_empty()) else {
        return Err(AppError::new(ErrorCode::NotFound, "avatar not found"));
    };

    let etag_val = format!("\"{avatar_hash}\"");

    let not_modified = headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|raw| etag_matches(raw, &avatar_hash));

    if not_modified {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        let resp_headers = resp.headers_mut();
        if let Ok(val) = HeaderValue::from_str(&etag_val) {
            resp_headers.insert(ETAG, val);
        }
        resp_headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static(AVATAR_CACHE_CONTROL),
        );
        resp_headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        return Ok(resp);
    }

    let full_path = state.config.storage_dir.join(&rel_path);
    let file = File::open(&full_path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            AppError::new(ErrorCode::NotFound, "avatar not found")
        } else {
            tracing::error!(error = %err, path = %full_path.display(), "failed to open avatar");
            AppError::new(ErrorCode::InternalError, "storage error")
        }
    })?;

    let mut bytes = Vec::new();
    file.take((MAX_AVATAR_SERVE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, path = %full_path.display(), "failed to read avatar");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;

    if bytes.is_empty() || bytes.len() > MAX_AVATAR_SERVE_BYTES {
        tracing::error!(
            len = bytes.len(),
            path = %full_path.display(),
            "stored avatar file has invalid size"
        );
        return Err(AppError::new(ErrorCode::InternalError, "storage error"));
    }

    let len = bytes.len();
    let mut resp = Body::from(bytes).into_response();
    let resp_headers = resp.headers_mut();
    resp_headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/webp"));
    if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
        resp_headers.insert(CONTENT_LENGTH, val);
    }
    if let Ok(val) = HeaderValue::from_str(&etag_val) {
        resp_headers.insert(ETAG, val);
    }
    resp_headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(AVATAR_CACHE_CONTROL),
    );
    resp_headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));

    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etag_matching_handles_quoted_unquoted_weak_and_lists() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(etag_matches(&format!("\"{hash}\""), hash));
        assert!(etag_matches(hash, hash));
        assert!(etag_matches(&format!("W/\"{hash}\""), hash));
        assert!(etag_matches(&format!("\"other\", \"{hash}\""), hash));
        assert!(etag_matches("*", hash));
        assert!(!etag_matches("\"different\"", hash));
        assert!(!etag_matches("", hash));
    }
}
