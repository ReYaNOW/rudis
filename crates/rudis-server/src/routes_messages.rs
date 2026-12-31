//! Message history, idempotent send, edit/delete, reactions, and search endpoints.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use rudis_proto::{
    AttachmentDto, AttachmentKind, ChatKind, ChatMemberRole, EditMessageRequest, ErrorCode,
    MAX_REACTIONS_PER_MSG, MessageDto, MessagesPageResponse, MessagesQuery, ReactionDto,
    SearchMessagesQuery, SearchMessagesResponse, SendMessageRequest, ServerWsFrame,
    is_single_emoji_cluster, validate_message_body,
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{ApiJson, AppError, AuthUser};
use crate::routes_chats::{insert_chat_event, lock_chat_sequences, require_active_member};

struct RawMessageRow {
    id: Uuid,
    chat_id: Uuid,
    seq: i64,
    sender_id: Uuid,
    client_msg_id: Uuid,
    reply_to_id: Option<Uuid>,
    body: String,
    created_at: DateTime<Utc>,
    edited_at: Option<DateTime<Utc>>,
    deleted_at: Option<DateTime<Utc>>,
}

fn raw_message_from_row(row: &sqlx::postgres::PgRow) -> Result<RawMessageRow, sqlx::Error> {
    Ok(RawMessageRow {
        id: row.try_get("id")?,
        chat_id: row.try_get("chat_id")?,
        seq: row.try_get("seq")?,
        sender_id: row.try_get("sender_id")?,
        client_msg_id: row.try_get("client_msg_id")?,
        reply_to_id: row.try_get("reply_to_id")?,
        body: row.try_get("body")?,
        created_at: row.try_get("created_at")?,
        edited_at: row.try_get("edited_at")?,
        deleted_at: row.try_get("deleted_at")?,
    })
}

fn parse_attachment_kind(raw: &str) -> AttachmentKind {
    if raw == "image" {
        AttachmentKind::Image
    } else {
        AttachmentKind::File
    }
}

/// Hydrates messages by ID in the caller-provided order, hiding body, attachments,
/// and reactions on soft-deleted messages.
pub(crate) async fn hydrate_messages_by_ids(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<MessageDto>, AppError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query(
        "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                body, created_at, edited_at, deleted_at \
         FROM messages \
         WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;

    let mut by_id: HashMap<Uuid, RawMessageRow> = HashMap::with_capacity(rows.len());
    for row in &rows {
        let raw = raw_message_from_row(row)?;
        by_id.insert(raw.id, raw);
    }

    let mut ordered = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(raw) = by_id.remove(id) {
            ordered.push(raw);
        }
    }

    hydrate_raw_messages(conn, ordered).await
}

async fn hydrate_raw_messages(
    conn: &mut PgConnection,
    raws: Vec<RawMessageRow>,
) -> Result<Vec<MessageDto>, AppError> {
    if raws.is_empty() {
        return Ok(Vec::new());
    }

    let active_ids: Vec<Uuid> = raws
        .iter()
        .filter(|m| m.deleted_at.is_none())
        .map(|m| m.id)
        .collect();

    let mut attachments_by_msg: HashMap<Uuid, Vec<AttachmentDto>> = HashMap::new();
    let mut reactions_by_msg: HashMap<Uuid, Vec<ReactionDto>> = HashMap::new();

    if !active_ids.is_empty() {
        let att_rows = sqlx::query(
            "SELECT id, chat_id, uploader_id, message_id, kind, original_filename, \
                    mime_type, size_bytes, width, height, thumbhash, sha256, source_gif_key, \
                    created_at \
             FROM attachments \
             WHERE message_id = ANY($1) \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(&active_ids)
        .fetch_all(&mut *conn)
        .await?;

        for row in att_rows {
            let Some(msg_id): Option<Uuid> = row.try_get("message_id")? else {
                continue;
            };
            let kind_str: String = row.try_get("kind")?;
            let width: Option<i32> = row.try_get("width")?;
            let height: Option<i32> = row.try_get("height")?;
            let sha256_bytes: Vec<u8> = row.try_get("sha256")?;
            let dto = AttachmentDto {
                id: row.try_get("id")?,
                chat_id: row.try_get("chat_id")?,
                uploader_id: row.try_get("uploader_id")?,
                kind: parse_attachment_kind(&kind_str),
                original_filename: row.try_get("original_filename")?,
                mime_type: row.try_get("mime_type")?,
                size_bytes: row.try_get("size_bytes")?,
                width: width.and_then(|v| u32::try_from(v).ok()),
                height: height.and_then(|v| u32::try_from(v).ok()),
                thumbhash: row.try_get("thumbhash")?,
                sha256: Some(crate::routes_attachments::hex_encode(&sha256_bytes)),
                source_gif_key: row.try_get("source_gif_key")?,
                created_at: row.try_get("created_at")?,
            };
            attachments_by_msg.entry(msg_id).or_default().push(dto);
        }

        let react_rows = sqlx::query(
            "SELECT message_id, user_id, emoji \
             FROM message_reactions \
             WHERE message_id = ANY($1) \
             ORDER BY created_at ASC, emoji ASC, user_id ASC",
        )
        .bind(&active_ids)
        .fetch_all(&mut *conn)
        .await?;

        for row in react_rows {
            let msg_id: Uuid = row.try_get("message_id")?;
            let user_id: Uuid = row.try_get("user_id")?;
            let emoji: String = row.try_get("emoji")?;
            let list = reactions_by_msg.entry(msg_id).or_default();
            if let Some(existing) = list.iter_mut().find(|r| r.emoji == emoji) {
                existing.user_ids.push(user_id);
            } else {
                list.push(ReactionDto {
                    emoji,
                    user_ids: vec![user_id],
                });
            }
        }
    }

    let mut out = Vec::with_capacity(raws.len());
    for raw in raws {
        if raw.deleted_at.is_some() {
            out.push(MessageDto {
                id: raw.id,
                chat_id: raw.chat_id,
                seq: raw.seq,
                sender_id: raw.sender_id,
                client_msg_id: raw.client_msg_id,
                reply_to_id: raw.reply_to_id,
                body: String::new(),
                attachments: Vec::new(),
                reactions: Vec::new(),
                created_at: raw.created_at,
                edited_at: raw.edited_at,
                deleted_at: raw.deleted_at,
            });
        } else {
            out.push(MessageDto {
                id: raw.id,
                chat_id: raw.chat_id,
                seq: raw.seq,
                sender_id: raw.sender_id,
                client_msg_id: raw.client_msg_id,
                reply_to_id: raw.reply_to_id,
                body: raw.body,
                attachments: attachments_by_msg.remove(&raw.id).unwrap_or_default(),
                reactions: reactions_by_msg.remove(&raw.id).unwrap_or_default(),
                created_at: raw.created_at,
                edited_at: raw.edited_at,
                deleted_at: None,
            });
        }
    }

    Ok(out)
}

fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// `GET /api/v1/chats/{chat_id}/messages` — paginated history (`before_seq` / `after_seq` / `around_seq`).
pub async fn list_messages(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    Query(query): Query<MessagesQuery>,
) -> Result<Json<MessagesPageResponse>, AppError> {
    let limit = query.validate()?;
    let limit_usize = usize::try_from(limit).unwrap_or(50);
    let mut conn = state.pool.acquire().await?;

    let _membership = require_active_member(&mut conn, chat_id, auth.user_id).await?;

    let (raws, has_more_before, has_more_after) = if let Some(before_seq) = query.before_seq {
        let rows = sqlx::query(
            "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                    body, created_at, edited_at, deleted_at \
             FROM messages \
             WHERE chat_id = $1 AND seq < $2 \
             ORDER BY seq DESC \
             LIMIT $3",
        )
        .bind(chat_id)
        .bind(before_seq)
        .bind(i64::from(limit) + 1)
        .fetch_all(&mut *conn)
        .await?;

        let has_more_before = rows.len() > limit_usize;
        let mut raws: Vec<RawMessageRow> = rows
            .iter()
            .take(limit_usize)
            .map(raw_message_from_row)
            .collect::<Result<_, _>>()?;
        raws.reverse();

        let has_more_after: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE chat_id = $1 AND seq >= $2)",
        )
        .bind(chat_id)
        .bind(before_seq)
        .fetch_one(&mut *conn)
        .await?;

        (raws, has_more_before, has_more_after)
    } else if let Some(after_seq) = query.after_seq {
        let rows = sqlx::query(
            "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                    body, created_at, edited_at, deleted_at \
             FROM messages \
             WHERE chat_id = $1 AND seq > $2 \
             ORDER BY seq ASC \
             LIMIT $3",
        )
        .bind(chat_id)
        .bind(after_seq)
        .bind(i64::from(limit) + 1)
        .fetch_all(&mut *conn)
        .await?;

        let has_more_after = rows.len() > limit_usize;
        let raws: Vec<RawMessageRow> = rows
            .iter()
            .take(limit_usize)
            .map(raw_message_from_row)
            .collect::<Result<_, _>>()?;

        let has_more_before: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE chat_id = $1 AND seq <= $2)",
        )
        .bind(chat_id)
        .bind(after_seq)
        .fetch_one(&mut *conn)
        .await?;

        (raws, has_more_before, has_more_after)
    } else if let Some(around_seq) = query.around_seq {
        let before_limit = limit / 2;
        let after_limit = limit.saturating_sub(before_limit);
        let before_limit_usize = usize::try_from(before_limit).unwrap_or(0);
        let after_limit_usize = usize::try_from(after_limit).unwrap_or(1);

        let before_rows = sqlx::query(
            "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                    body, created_at, edited_at, deleted_at \
             FROM messages \
             WHERE chat_id = $1 AND seq < $2 \
             ORDER BY seq DESC \
             LIMIT $3",
        )
        .bind(chat_id)
        .bind(around_seq)
        .bind(i64::from(before_limit) + 1)
        .fetch_all(&mut *conn)
        .await?;

        let has_more_before = before_rows.len() > before_limit_usize;
        let mut combined: Vec<RawMessageRow> = before_rows
            .iter()
            .take(before_limit_usize)
            .map(raw_message_from_row)
            .collect::<Result<_, _>>()?;
        combined.reverse();

        let after_rows = sqlx::query(
            "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                    body, created_at, edited_at, deleted_at \
             FROM messages \
             WHERE chat_id = $1 AND seq >= $2 \
             ORDER BY seq ASC \
             LIMIT $3",
        )
        .bind(chat_id)
        .bind(around_seq)
        .bind(i64::from(after_limit) + 1)
        .fetch_all(&mut *conn)
        .await?;

        let has_more_after = after_rows.len() > after_limit_usize;
        for row in after_rows.iter().take(after_limit_usize) {
            combined.push(raw_message_from_row(row)?);
        }

        (combined, has_more_before, has_more_after)
    } else {
        let rows = sqlx::query(
            "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                    body, created_at, edited_at, deleted_at \
             FROM messages \
             WHERE chat_id = $1 \
             ORDER BY seq DESC \
             LIMIT $2",
        )
        .bind(chat_id)
        .bind(i64::from(limit) + 1)
        .fetch_all(&mut *conn)
        .await?;

        let has_more_before = rows.len() > limit_usize;
        let mut raws: Vec<RawMessageRow> = rows
            .iter()
            .take(limit_usize)
            .map(raw_message_from_row)
            .collect::<Result<_, _>>()?;
        raws.reverse();

        (raws, has_more_before, false)
    };

    let messages = hydrate_raw_messages(&mut conn, raws).await?;
    Ok(Json(MessagesPageResponse {
        messages,
        has_more_before,
        has_more_after,
    }))
}

/// `POST /api/v1/chats/{chat_id}/messages` — idempotent message creation with optional attachments.
pub async fn send_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    ApiJson(req): ApiJson<SendMessageRequest>,
) -> Result<(StatusCode, Json<MessageDto>), AppError> {
    validate_message_body(&req.body, req.attachment_ids.len())?;

    let mut unique_atts = HashSet::with_capacity(req.attachment_ids.len());
    for &att_id in &req.attachment_ids {
        if !unique_atts.insert(att_id) {
            return Err(AppError::new(
                ErrorCode::ValidationError,
                "duplicate attachment_ids are not allowed",
            ));
        }
    }

    let mut tx = state.pool.begin().await?;

    // Acquire per-chat lock FIRST before membership/peer checks, then check idempotency
    // BEFORE checking `attachment.message_id IS NULL` and before incrementing `chat_sequences`.
    let (last_msg_seq, last_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;

    let membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    // For DM chats, sending is forbidden if the peer user is disabled or deleted.
    if membership.kind == ChatKind::Dm {
        let peer_id = match (membership.dm_user_low, membership.dm_user_high) {
            (Some(low), Some(high)) if low == auth.user_id => high,
            (Some(low), Some(high)) if high == auth.user_id => low,
            _ => {
                return Err(AppError::new(
                    ErrorCode::InternalError,
                    "invalid DM participant state",
                ));
            }
        };

        let peer_row = sqlx::query("SELECT disabled_at, deleted_at FROM users WHERE id = $1")
            .bind(peer_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::Forbidden, "peer user is unavailable"))?;

        let peer_disabled: Option<DateTime<Utc>> = peer_row.try_get("disabled_at")?;
        let peer_deleted: Option<DateTime<Utc>> = peer_row.try_get("deleted_at")?;
        if peer_disabled.is_some() || peer_deleted.is_some() {
            return Err(AppError::new(
                ErrorCode::UserDisabled,
                "cannot send message to a disabled or deleted user",
            ));
        }
    }

    if let Some(existing_row) = sqlx::query(
        "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                body, created_at, edited_at, deleted_at \
         FROM messages \
         WHERE chat_id = $1 AND sender_id = $2 AND client_msg_id = $3",
    )
    .bind(chat_id)
    .bind(auth.user_id)
    .bind(req.client_msg_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        let raw = raw_message_from_row(&existing_row)?;
        let dto = hydrate_raw_messages(&mut tx, vec![raw])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| AppError::new(ErrorCode::InternalError, "failed to load message"))?;
        tx.commit().await?;
        return Ok((StatusCode::OK, Json(dto)));
    }

    // Validate reply target if present.
    if let Some(reply_to_id) = req.reply_to_id {
        let reply_row =
            sqlx::query("SELECT deleted_at FROM messages WHERE chat_id = $1 AND id = $2")
                .bind(chat_id)
                .bind(reply_to_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| {
                    AppError::new(ErrorCode::NotFound, "reply target message not found")
                })?;

        let reply_deleted_at: Option<DateTime<Utc>> = reply_row.try_get("deleted_at")?;
        if reply_deleted_at.is_some() {
            return Err(AppError::new(
                ErrorCode::MessageDeleted,
                "cannot reply to a deleted message",
            ));
        }
    }

    // Validate attachments belong to (sender_id, chat_id) and are not yet linked.
    if !req.attachment_ids.is_empty() {
        let att_rows = sqlx::query(
            "SELECT id, chat_id, uploader_id, message_id \
             FROM attachments \
             WHERE id = ANY($1) \
             ORDER BY id ASC \
             FOR UPDATE",
        )
        .bind(&req.attachment_ids)
        .fetch_all(&mut *tx)
        .await?;

        if att_rows.len() != req.attachment_ids.len() {
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "one or more attachments were not found",
            ));
        }

        for row in att_rows {
            let att_chat_id: Uuid = row.try_get("chat_id")?;
            let att_uploader_id: Uuid = row.try_get("uploader_id")?;
            let att_message_id: Option<Uuid> = row.try_get("message_id")?;

            if att_chat_id != chat_id || att_uploader_id != auth.user_id {
                return Err(AppError::new(
                    ErrorCode::Forbidden,
                    "attachment does not belong to sender or chat",
                ));
            }
            if att_message_id.is_some() {
                return Err(AppError::new(
                    ErrorCode::AttachmentInvalid,
                    "attachment is already linked to a message",
                ));
            }
        }
    }

    let next_msg_seq = last_msg_seq.saturating_add(1);
    let next_event_seq = last_event_seq.saturating_add(1);
    let msg_id = Uuid::new_v4();

    sqlx::query(
        "UPDATE chat_sequences \
         SET last_msg_seq = $2, last_event_seq = $3 \
         WHERE chat_id = $1",
    )
    .bind(chat_id)
    .bind(next_msg_seq)
    .bind(next_event_seq)
    .execute(&mut *tx)
    .await?;

    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO messages \
            (id, chat_id, seq, sender_id, client_msg_id, reply_to_id, body) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING created_at",
    )
    .bind(msg_id)
    .bind(chat_id)
    .bind(next_msg_seq)
    .bind(auth.user_id)
    .bind(req.client_msg_id)
    .bind(req.reply_to_id)
    .bind(&req.body)
    .fetch_one(&mut *tx)
    .await?;

    if !req.attachment_ids.is_empty() {
        sqlx::query(
            "UPDATE attachments \
             SET message_id = $1, orphan_since = NULL \
             WHERE id = ANY($2)",
        )
        .bind(msg_id)
        .bind(&req.attachment_ids)
        .execute(&mut *tx)
        .await?;
    }

    let raw = RawMessageRow {
        id: msg_id,
        chat_id,
        seq: next_msg_seq,
        sender_id: auth.user_id,
        client_msg_id: req.client_msg_id,
        reply_to_id: req.reply_to_id,
        body: req.body,
        created_at,
        edited_at: None,
        deleted_at: None,
    };
    let dto = hydrate_raw_messages(&mut tx, vec![raw])
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::new(ErrorCode::InternalError, "failed to load message"))?;

    let frame = ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: next_event_seq,
        message: Box::new(dto.clone()),
    };
    insert_chat_event(&mut tx, chat_id, next_event_seq, "message_created", &frame).await?;

    tx.commit().await?;

    state.events.publish_chat_event(chat_id, frame).await;

    Ok((StatusCode::CREATED, Json(dto)))
}

/// `PATCH /api/v1/chats/{chat_id}/messages/{msg_id}` — edit own non-deleted message.
pub async fn edit_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((chat_id, msg_id)): Path<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<EditMessageRequest>,
) -> Result<Json<MessageDto>, AppError> {
    let mut tx = state.pool.begin().await?;

    let (_last_msg_seq, last_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;
    let _membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let msg_row = sqlx::query(
        "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                body, created_at, edited_at, deleted_at \
         FROM messages \
         WHERE id = $1 AND chat_id = $2",
    )
    .bind(msg_id)
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "message not found"))?;

    let mut raw = raw_message_from_row(&msg_row)?;
    if raw.sender_id != auth.user_id {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "only the message sender can edit this message",
        ));
    }
    if raw.deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::MessageDeleted,
            "cannot edit a deleted message",
        ));
    }

    let att_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM attachments WHERE message_id = $1")
            .bind(msg_id)
            .fetch_one(&mut *tx)
            .await?;
    validate_message_body(&req.body, usize::try_from(att_count).unwrap_or(0))?;

    let edited_at: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE messages \
         SET body = $2, edited_at = now() \
         WHERE id = $1 \
         RETURNING edited_at",
    )
    .bind(msg_id)
    .bind(&req.body)
    .fetch_one(&mut *tx)
    .await?;

    let next_event_seq = last_event_seq.saturating_add(1);
    sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
        .bind(chat_id)
        .bind(next_event_seq)
        .execute(&mut *tx)
        .await?;

    let frame = ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: next_event_seq,
        message_id: msg_id,
        body: req.body.clone(),
        edited_at,
    };
    insert_chat_event(&mut tx, chat_id, next_event_seq, "message_edited", &frame).await?;

    raw.body = req.body;
    raw.edited_at = Some(edited_at);
    let dto = hydrate_raw_messages(&mut tx, vec![raw])
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::new(ErrorCode::InternalError, "failed to load message"))?;

    tx.commit().await?;

    state.events.publish_chat_event(chat_id, frame).await;

    Ok(Json(dto))
}

/// `DELETE /api/v1/chats/{chat_id}/messages/{msg_id}` — soft-delete message and mark attachments orphan.
pub async fn delete_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((chat_id, msg_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin().await?;

    let (_last_msg_seq, last_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;
    let membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let msg_row =
        sqlx::query("SELECT sender_id, deleted_at FROM messages WHERE id = $1 AND chat_id = $2")
            .bind(msg_id)
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::NotFound, "message not found"))?;

    let sender_id: Uuid = msg_row.try_get("sender_id")?;
    let deleted_at: Option<DateTime<Utc>> = msg_row.try_get("deleted_at")?;

    if deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::MessageDeleted,
            "message is already deleted",
        ));
    }

    let can_delete = sender_id == auth.user_id
        || (membership.kind == ChatKind::Group && membership.role == ChatMemberRole::Owner)
        || auth.is_admin;

    if !can_delete {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "not permitted to delete this message",
        ));
    }

    let now_deleted: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE messages \
         SET deleted_at = now(), body = '' \
         WHERE id = $1 \
         RETURNING deleted_at",
    )
    .bind(msg_id)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query("UPDATE attachments SET orphan_since = now() WHERE message_id = $1")
        .bind(msg_id)
        .execute(&mut *tx)
        .await?;

    // Redact historical message_created / message_edited events in-place so WS replay
    // never leaks deleted body or attachment metadata while keeping event_seq contiguous.
    let deleted_at_json = serde_json::to_value(now_deleted).map_err(|err| {
        tracing::error!(error = %err, "failed to serialize deleted_at timestamp");
        AppError::new(ErrorCode::InternalError, "internal server error")
    })?;
    let redacted_created_patch = serde_json::json!({
        "body": "",
        "attachments": [],
        "reactions": [],
        "deleted_at": deleted_at_json,
    });
    sqlx::query(
        "UPDATE chat_events \
         SET payload = jsonb_set(payload, '{message}', (payload->'message') || $3::jsonb, false) \
         WHERE chat_id = $1 \
           AND event_type = 'message_created' \
           AND payload->'message'->>'id' = $2",
    )
    .bind(chat_id)
    .bind(msg_id.to_string())
    .bind(&redacted_created_patch)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE chat_events \
         SET payload = jsonb_set(payload, '{body}', $3::jsonb, false) \
         WHERE chat_id = $1 \
           AND event_type = 'message_edited' \
           AND payload->>'message_id' = $2",
    )
    .bind(chat_id)
    .bind(msg_id.to_string())
    .bind(serde_json::Value::String(String::new()))
    .execute(&mut *tx)
    .await?;

    let next_event_seq = last_event_seq.saturating_add(1);
    sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
        .bind(chat_id)
        .bind(next_event_seq)
        .execute(&mut *tx)
        .await?;

    let frame = ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: next_event_seq,
        message_id: msg_id,
        deleted_at: now_deleted,
    };
    insert_chat_event(&mut tx, chat_id, next_event_seq, "message_deleted", &frame).await?;

    tx.commit().await?;

    state.events.publish_chat_event(chat_id, frame).await;

    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/v1/chats/{chat_id}/messages/{msg_id}/reactions/{emoji}` — add a reaction.
pub async fn add_reaction(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((chat_id, msg_id, emoji)): Path<(Uuid, Uuid, String)>,
) -> Result<StatusCode, AppError> {
    if !is_single_emoji_cluster(&emoji) {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "reaction must be a single emoji cluster",
        ));
    }

    let mut tx = state.pool.begin().await?;

    let (_last_msg_seq, last_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;
    let _membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let deleted_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM messages WHERE id = $1 AND chat_id = $2")
            .bind(msg_id)
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::NotFound, "message not found"))?;

    if deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::MessageDeleted,
            "cannot react to a deleted message",
        ));
    }

    let already_reacted: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
             SELECT 1 FROM message_reactions \
             WHERE message_id = $1 AND user_id = $2 AND emoji = $3 \
         )",
    )
    .bind(msg_id)
    .bind(auth.user_id)
    .bind(&emoji)
    .fetch_one(&mut *tx)
    .await?;

    if already_reacted {
        tx.commit().await?;
        return Ok(StatusCode::NO_CONTENT);
    }

    let stats_row = sqlx::query(
        "SELECT COUNT(DISTINCT emoji) AS distinct_count, \
                COALESCE(BOOL_OR(emoji = $2), FALSE) AS emoji_present \
         FROM message_reactions \
         WHERE message_id = $1",
    )
    .bind(msg_id)
    .bind(&emoji)
    .fetch_one(&mut *tx)
    .await?;

    let distinct_count: i64 = stats_row.try_get("distinct_count")?;
    let emoji_present: bool = stats_row.try_get("emoji_present")?;

    if !emoji_present && distinct_count >= MAX_REACTIONS_PER_MSG as i64 {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            format!("message cannot have more than {MAX_REACTIONS_PER_MSG} unique emoji reactions"),
        ));
    }

    sqlx::query(
        "INSERT INTO message_reactions (message_id, user_id, emoji) \
         VALUES ($1, $2, $3) \
         ON CONFLICT DO NOTHING",
    )
    .bind(msg_id)
    .bind(auth.user_id)
    .bind(&emoji)
    .execute(&mut *tx)
    .await?;

    let next_event_seq = last_event_seq.saturating_add(1);
    sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
        .bind(chat_id)
        .bind(next_event_seq)
        .execute(&mut *tx)
        .await?;

    let frame = ServerWsFrame::ReactionAdded {
        chat_id,
        event_seq: next_event_seq,
        message_id: msg_id,
        user_id: auth.user_id,
        emoji,
    };
    insert_chat_event(&mut tx, chat_id, next_event_seq, "reaction_added", &frame).await?;

    tx.commit().await?;

    state.events.publish_chat_event(chat_id, frame).await;

    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/v1/chats/{chat_id}/messages/{msg_id}/reactions/{emoji}` — remove own reaction.
pub async fn remove_reaction(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((chat_id, msg_id, emoji)): Path<(Uuid, Uuid, String)>,
) -> Result<StatusCode, AppError> {
    if !is_single_emoji_cluster(&emoji) {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "reaction must be a single emoji cluster",
        ));
    }

    let mut tx = state.pool.begin().await?;

    let (_last_msg_seq, last_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;
    let _membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let deleted_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM messages WHERE id = $1 AND chat_id = $2")
            .bind(msg_id)
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::NotFound, "message not found"))?;

    if deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::MessageDeleted,
            "cannot modify reactions on a deleted message",
        ));
    }

    let res = sqlx::query(
        "DELETE FROM message_reactions \
         WHERE message_id = $1 AND user_id = $2 AND emoji = $3",
    )
    .bind(msg_id)
    .bind(auth.user_id)
    .bind(&emoji)
    .execute(&mut *tx)
    .await?;

    if res.rows_affected() > 0 {
        let next_event_seq = last_event_seq.saturating_add(1);
        sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
            .bind(chat_id)
            .bind(next_event_seq)
            .execute(&mut *tx)
            .await?;

        let frame = ServerWsFrame::ReactionRemoved {
            chat_id,
            event_seq: next_event_seq,
            message_id: msg_id,
            user_id: auth.user_id,
            emoji,
        };
        insert_chat_event(&mut tx, chat_id, next_event_seq, "reaction_removed", &frame).await?;

        tx.commit().await?;
        state.events.publish_chat_event(chat_id, frame).await;
    } else {
        tx.commit().await?;
    }

    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/chats/{chat_id}/search?q=&limit=30` — search non-deleted messages in a chat.
pub async fn search_messages(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    Query(query): Query<SearchMessagesQuery>,
) -> Result<Json<SearchMessagesResponse>, AppError> {
    let limit = query.validate()?;
    let trimmed = query.q.trim();
    let like_pattern = format!("%{}%", escape_like_pattern(trimmed));

    let mut conn = state.pool.acquire().await?;
    let _membership = require_active_member(&mut conn, chat_id, auth.user_id).await?;

    let rows = sqlx::query(
        "SELECT id, chat_id, seq, sender_id, client_msg_id, reply_to_id, \
                body, created_at, edited_at, deleted_at \
         FROM messages \
         WHERE chat_id = $1 \
           AND deleted_at IS NULL \
           AND (search_tsv @@ plainto_tsquery('simple', $2) OR body ILIKE $3 ESCAPE '\\') \
         ORDER BY seq DESC \
         LIMIT $4",
    )
    .bind(chat_id)
    .bind(trimmed)
    .bind(&like_pattern)
    .bind(i64::from(limit))
    .fetch_all(&mut *conn)
    .await?;

    let raws: Vec<RawMessageRow> = rows
        .iter()
        .map(raw_message_from_row)
        .collect::<Result<_, _>>()?;
    let messages = hydrate_raw_messages(&mut conn, raws).await?;

    Ok(Json(SearchMessagesResponse { messages }))
}
