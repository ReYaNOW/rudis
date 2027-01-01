//! Chat lifecycle, membership RBAC, read receipts, and mute endpoints.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use rudis_proto::{
    AddChatMemberRequest, CallKind, CallParticipantDto, CallParticipantState, CallStatus,
    CallSummaryDto, ChatDto, ChatKind, ChatMemberChangeKind, ChatMemberDto, ChatMemberRole,
    CreateDmRequest, CreateGroupRequest, ErrorCode, MAX_GROUP_MEMBERS, MarkReadRequest,
    MarkReadResponse, MessageDto, MuteChatRequest, ServerWsFrame, UpdateChatRequest, UserKind,
    validate_group_title,
};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{ApiJson, AppError, AuthUser};
use crate::routes_messages::hydrate_messages_by_ids;

/// Membership context for an active member of a chat.
#[derive(Clone, Debug)]
pub(crate) struct ActiveChatMembership {
    pub kind: ChatKind,
    pub role: ChatMemberRole,
    pub dm_user_low: Option<Uuid>,
    pub dm_user_high: Option<Uuid>,
}

/// Persists a chat delta event in `chat_events`.
pub(crate) async fn insert_chat_event(
    conn: &mut PgConnection,
    chat_id: Uuid,
    event_seq: i64,
    event_type: &str,
    frame: &ServerWsFrame,
) -> Result<(), AppError> {
    let payload = serde_json::to_value(frame).map_err(|err| {
        tracing::error!(error = %err, "failed to serialize chat event payload");
        AppError::new(ErrorCode::InternalError, "internal server error")
    })?;

    sqlx::query(
        "INSERT INTO chat_events (chat_id, event_seq, event_type, payload) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(chat_id)
    .bind(event_seq)
    .bind(event_type)
    .bind(payload)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

/// Acquires the per-chat row lock on `chat_sequences`, returning `(last_msg_seq, last_event_seq)`.
pub(crate) async fn lock_chat_sequences(
    conn: &mut PgConnection,
    chat_id: Uuid,
) -> Result<(i64, i64), AppError> {
    let row = sqlx::query(
        "SELECT last_msg_seq, last_event_seq \
         FROM chat_sequences \
         WHERE chat_id = $1 \
         FOR UPDATE",
    )
    .bind(chat_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "chat not found"))?;

    let last_msg_seq: i64 = row.try_get("last_msg_seq")?;
    let last_event_seq: i64 = row.try_get("last_event_seq")?;
    Ok((last_msg_seq, last_event_seq))
}

/// Verifies that `chat_id` exists and `user_id` is an active member (`left_at IS NULL`).
///
/// Returns `404 NotFound` if the chat does not exist, or `403 NotMember` if the user
/// is not an active member.
pub(crate) async fn require_active_member(
    conn: &mut PgConnection,
    chat_id: Uuid,
    user_id: Uuid,
) -> Result<ActiveChatMembership, AppError> {
    let chat_row = sqlx::query(
        "SELECT kind, dm_user_low, dm_user_high, archived_at \
         FROM chats \
         WHERE id = $1",
    )
    .bind(chat_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "chat not found"))?;

    let archived_at: Option<DateTime<Utc>> = chat_row.try_get("archived_at")?;
    if archived_at.is_some() {
        return Err(AppError::new(ErrorCode::NotFound, "chat not found"));
    }

    let member_row = sqlx::query(
        "SELECT role \
         FROM chat_members \
         WHERE chat_id = $1 AND user_id = $2 AND left_at IS NULL",
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotMember, "not an active member of this chat"))?;

    let kind_str: String = chat_row.try_get("kind")?;
    let role_str: String = member_row.try_get("role")?;

    Ok(ActiveChatMembership {
        kind: parse_chat_kind(&kind_str),
        role: parse_member_role(&role_str),
        dm_user_low: chat_row.try_get("dm_user_low")?,
        dm_user_high: chat_row.try_get("dm_user_high")?,
    })
}

/// Counts unread non-deleted messages from other senders after `last_read_seq`.
pub(crate) async fn compute_unread_count(
    conn: &mut PgConnection,
    chat_id: Uuid,
    user_id: Uuid,
    last_read_seq: i64,
) -> Result<u64, AppError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) \
         FROM messages \
         WHERE chat_id = $1 \
           AND seq > $2 \
           AND sender_id <> $3 \
           AND deleted_at IS NULL",
    )
    .bind(chat_id)
    .bind(last_read_seq)
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;

    Ok(u64::try_from(count).unwrap_or(0))
}

fn parse_chat_kind(raw: &str) -> ChatKind {
    if raw == "dm" {
        ChatKind::Dm
    } else {
        ChatKind::Group
    }
}

fn parse_member_role(raw: &str) -> ChatMemberRole {
    if raw == "owner" {
        ChatMemberRole::Owner
    } else {
        ChatMemberRole::Member
    }
}

fn parse_user_kind(raw: &str) -> UserKind {
    if raw == "guest" {
        UserKind::Guest
    } else {
        UserKind::Registered
    }
}

fn parse_call_kind(raw: &str) -> CallKind {
    if raw == "dm" {
        CallKind::Dm
    } else {
        CallKind::Group
    }
}

fn parse_call_status(raw: &str) -> CallStatus {
    match raw {
        "ringing" => CallStatus::Ringing,
        "active" => CallStatus::Active,
        _ => CallStatus::Ended,
    }
}

fn parse_call_participant_state(raw: &str) -> CallParticipantState {
    match raw {
        "ringing" => CallParticipantState::Ringing,
        "joined" => CallParticipantState::Joined,
        "declined" => CallParticipantState::Declined,
        _ => CallParticipantState::Left,
    }
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23505"))
}

async fn load_call_participants(
    conn: &mut PgConnection,
    call_id: Uuid,
) -> Result<Vec<CallParticipantDto>, AppError> {
    let rows = sqlx::query(
        "SELECT user_id, state, muted, deafened, camera_on, joined_at \
         FROM call_participants \
         WHERE call_id = $1 \
         ORDER BY joined_at ASC NULLS LAST, user_id ASC",
    )
    .bind(call_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let state_str: String = row.try_get("state")?;
        out.push(CallParticipantDto {
            user_id: row.try_get("user_id")?,
            state: parse_call_participant_state(&state_str),
            muted: row.try_get("muted")?,
            deafened: row.try_get("deafened")?,
            camera_on: row.try_get("camera_on")?,
            joined_at: row.try_get("joined_at")?,
        });
    }
    Ok(out)
}

async fn load_active_call_for_chat(
    conn: &mut PgConnection,
    chat_id: Uuid,
) -> Result<Option<CallSummaryDto>, AppError> {
    let Some(row) = sqlx::query(
        "SELECT id, chat_id, kind, status, started_by, started_at \
         FROM calls \
         WHERE chat_id = $1 AND status IN ('ringing', 'active') \
         LIMIT 1",
    )
    .bind(chat_id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };

    let call_id: Uuid = row.try_get("id")?;
    let kind_str: String = row.try_get("kind")?;
    let status_str: String = row.try_get("status")?;
    let participants = load_call_participants(conn, call_id).await?;

    Ok(Some(CallSummaryDto {
        id: call_id,
        chat_id: row.try_get("chat_id")?,
        kind: parse_call_kind(&kind_str),
        status: parse_call_status(&status_str),
        started_by: row.try_get("started_by")?,
        started_at: row.try_get("started_at")?,
        participants,
    }))
}

async fn load_chat_members(
    conn: &mut PgConnection,
    chat_id: Uuid,
    online_ids: &HashSet<Uuid>,
) -> Result<Vec<ChatMemberDto>, AppError> {
    let rows = sqlx::query(
        "SELECT cm.user_id, u.username, u.display_name, u.kind, cm.role, \
                cm.joined_at, u.last_seen_at, u.avatar_hash \
         FROM chat_members cm \
         JOIN users u ON u.id = cm.user_id \
         WHERE cm.chat_id = $1 AND cm.left_at IS NULL \
         ORDER BY cm.joined_at ASC, cm.user_id ASC",
    )
    .bind(chat_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut members = Vec::with_capacity(rows.len());
    for row in rows {
        let user_id: Uuid = row.try_get("user_id")?;
        let kind_str: String = row.try_get("kind")?;
        let role_str: String = row.try_get("role")?;
        members.push(ChatMemberDto {
            user_id,
            username: row.try_get("username")?,
            display_name: row.try_get("display_name")?,
            kind: parse_user_kind(&kind_str),
            role: parse_member_role(&role_str),
            online: online_ids.contains(&user_id),
            joined_at: row.try_get("joined_at")?,
            last_seen_at: row.try_get("last_seen_at")?,
            avatar_hash: row.try_get("avatar_hash")?,
        });
    }
    Ok(members)
}

async fn load_chat_dto_with_conn(
    conn: &mut PgConnection,
    chat_id: Uuid,
    viewer_id: Uuid,
    online_ids: &HashSet<Uuid>,
) -> Result<ChatDto, AppError> {
    let row = sqlx::query(
        "SELECT c.id, c.kind, c.title, c.created_at, \
                cs.last_msg_seq, cs.last_event_seq, \
                cm.last_read_seq, cm.muted_until \
         FROM chats c \
         JOIN chat_sequences cs ON cs.chat_id = c.id \
         JOIN chat_members cm ON cm.chat_id = c.id AND cm.user_id = $2 AND cm.left_at IS NULL \
         WHERE c.id = $1",
    )
    .bind(chat_id)
    .bind(viewer_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "chat not found"))?;

    let kind_str: String = row.try_get("kind")?;
    let last_msg_seq: i64 = row.try_get("last_msg_seq")?;
    let last_event_seq: i64 = row.try_get("last_event_seq")?;
    let last_read_seq: i64 = row.try_get("last_read_seq")?;

    let members = load_chat_members(conn, chat_id, online_ids).await?;
    let unread_count = compute_unread_count(conn, chat_id, viewer_id, last_read_seq).await?;

    let last_msg_id: Option<Uuid> = if last_msg_seq > 0 {
        sqlx::query_scalar("SELECT id FROM messages WHERE chat_id = $1 ORDER BY seq DESC LIMIT 1")
            .bind(chat_id)
            .fetch_optional(&mut *conn)
            .await?
    } else {
        None
    };

    let last_message: Option<MessageDto> = if let Some(msg_id) = last_msg_id {
        hydrate_messages_by_ids(conn, &[msg_id])
            .await?
            .into_iter()
            .next()
    } else {
        None
    };

    let active_call = load_active_call_for_chat(conn, chat_id).await?;

    Ok(ChatDto {
        id: row.try_get("id")?,
        kind: parse_chat_kind(&kind_str),
        title: row.try_get("title")?,
        members,
        last_msg_seq,
        last_event_seq,
        last_read_seq,
        unread_count,
        muted_until: row.try_get("muted_until")?,
        last_message,
        active_call,
        created_at: row.try_get("created_at")?,
    })
}

async fn load_chat_dto(
    pool: &PgPool,
    chat_id: Uuid,
    viewer_id: Uuid,
    online_ids: &HashSet<Uuid>,
) -> Result<ChatDto, AppError> {
    let mut conn = pool.acquire().await?;
    load_chat_dto_with_conn(&mut conn, chat_id, viewer_id, online_ids).await
}

/// `GET /api/v1/chats` — list all active chats for the authenticated user.
pub async fn list_chats(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<ChatDto>>, AppError> {
    let online_ids: HashSet<Uuid> = state.events.online_user_ids().await.into_iter().collect();
    let mut conn = state.pool.acquire().await?;

    let chat_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.id \
         FROM chats c \
         JOIN chat_members cm ON cm.chat_id = c.id \
         LEFT JOIN LATERAL ( \
             SELECT m.created_at FROM messages m \
             WHERE m.chat_id = c.id \
             ORDER BY m.seq DESC LIMIT 1 \
         ) lm ON TRUE \
         WHERE cm.user_id = $1 \
           AND cm.left_at IS NULL \
           AND c.archived_at IS NULL \
         ORDER BY COALESCE(lm.created_at, c.created_at) DESC, c.id ASC",
    )
    .bind(auth.user_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut out = Vec::with_capacity(chat_ids.len());
    for chat_id in chat_ids {
        out.push(load_chat_dto_with_conn(&mut conn, chat_id, auth.user_id, &online_ids).await?);
    }

    Ok(Json(out))
}

/// `POST /api/v1/chats/dm` — create or idempotently return a 1:1 DM chat.
pub async fn create_dm(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiJson(req): ApiJson<CreateDmRequest>,
) -> Result<(StatusCode, Json<ChatDto>), AppError> {
    if req.peer_user_id == auth.user_id {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "cannot create a DM chat with yourself",
        ));
    }

    let peer_row = sqlx::query("SELECT disabled_at, deleted_at FROM users WHERE id = $1")
        .bind(req.peer_user_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "peer user not found"))?;

    let peer_disabled: Option<DateTime<Utc>> = peer_row.try_get("disabled_at")?;
    let peer_deleted: Option<DateTime<Utc>> = peer_row.try_get("deleted_at")?;
    if peer_disabled.is_some() || peer_deleted.is_some() {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "peer user is disabled or deleted",
        ));
    }

    let (dm_low, dm_high) = if auth.user_id < req.peer_user_id {
        (auth.user_id, req.peer_user_id)
    } else {
        (req.peer_user_id, auth.user_id)
    };

    let online_ids: HashSet<Uuid> = state.events.online_user_ids().await.into_iter().collect();

    if let Some(existing_id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM chats WHERE kind = 'dm' AND dm_user_low = $1 AND dm_user_high = $2",
    )
    .bind(dm_low)
    .bind(dm_high)
    .fetch_optional(&state.pool)
    .await?
    {
        let dto = load_chat_dto(&state.pool, existing_id, auth.user_id, &online_ids).await?;
        return Ok((StatusCode::OK, Json(dto)));
    }

    let chat_id = Uuid::new_v4();
    let mut tx = state.pool.begin().await?;

    let insert_res = sqlx::query(
        "INSERT INTO chats (id, kind, title, dm_user_low, dm_user_high, created_by) \
         VALUES ($1, 'dm', NULL, $2, $3, $4)",
    )
    .bind(chat_id)
    .bind(dm_low)
    .bind(dm_high)
    .bind(auth.user_id)
    .execute(&mut *tx)
    .await;

    match insert_res {
        Ok(_) => {}
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await?;
            let existing_id: Uuid = sqlx::query_scalar(
                "SELECT id FROM chats WHERE kind = 'dm' AND dm_user_low = $1 AND dm_user_high = $2",
            )
            .bind(dm_low)
            .bind(dm_high)
            .fetch_one(&state.pool)
            .await?;
            let dto = load_chat_dto(&state.pool, existing_id, auth.user_id, &online_ids).await?;
            return Ok((StatusCode::OK, Json(dto)));
        }
        Err(err) => return Err(err.into()),
    }

    sqlx::query(
        "INSERT INTO chat_sequences (chat_id, last_msg_seq, last_event_seq) VALUES ($1, 0, 0)",
    )
    .bind(chat_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO chat_members (chat_id, user_id, role, joined_event_seq) \
         VALUES ($1, $2, 'member', 0), ($1, $3, 'member', 0)",
    )
    .bind(chat_id)
    .bind(dm_low)
    .bind(dm_high)
    .execute(&mut *tx)
    .await?;

    let caller_dto = load_chat_dto_with_conn(&mut tx, chat_id, auth.user_id, &online_ids).await?;
    let peer_dto = load_chat_dto_with_conn(&mut tx, chat_id, req.peer_user_id, &online_ids).await?;

    tx.commit().await?;

    state.events.add_chat_member(chat_id, auth.user_id).await;
    state
        .events
        .add_chat_member(chat_id, req.peer_user_id)
        .await;

    state
        .events
        .publish_user_event(
            auth.user_id,
            ServerWsFrame::ChatCreated {
                chat: Box::new(caller_dto.clone()),
            },
        )
        .await;
    state
        .events
        .publish_user_event(
            req.peer_user_id,
            ServerWsFrame::ChatCreated {
                chat: Box::new(peer_dto),
            },
        )
        .await;

    Ok((StatusCode::CREATED, Json(caller_dto)))
}

/// `POST /api/v1/chats/group` — create a group chat (up to 64 members).
pub async fn create_group(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiJson(req): ApiJson<CreateGroupRequest>,
) -> Result<(StatusCode, Json<ChatDto>), AppError> {
    let title = validate_group_title(&req.title)?;

    let mut other_members: Vec<Uuid> = Vec::with_capacity(req.member_ids.len());
    let mut seen: HashSet<Uuid> = HashSet::with_capacity(req.member_ids.len() + 1);
    seen.insert(auth.user_id);

    for uid in req.member_ids {
        if seen.insert(uid) {
            other_members.push(uid);
        }
    }

    if seen.len() > MAX_GROUP_MEMBERS {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            format!("group cannot exceed {MAX_GROUP_MEMBERS} members"),
        ));
    }

    if !other_members.is_empty() {
        let rows = sqlx::query("SELECT id, disabled_at, deleted_at FROM users WHERE id = ANY($1)")
            .bind(&other_members)
            .fetch_all(&state.pool)
            .await?;

        let mut found: HashMap<Uuid, (bool, bool)> = HashMap::with_capacity(rows.len());
        for row in rows {
            let id: Uuid = row.try_get("id")?;
            let disabled: Option<DateTime<Utc>> = row.try_get("disabled_at")?;
            let deleted: Option<DateTime<Utc>> = row.try_get("deleted_at")?;
            found.insert(id, (disabled.is_some(), deleted.is_some()));
        }

        for uid in &other_members {
            let Some(&(is_disabled, is_deleted)) = found.get(uid) else {
                return Err(AppError::new(ErrorCode::NotFound, "member user not found"));
            };
            if is_disabled || is_deleted {
                return Err(AppError::new(
                    ErrorCode::BadRequest,
                    "cannot add a disabled or deleted user to a group",
                ));
            }
        }
    }

    let online_ids: HashSet<Uuid> = state.events.online_user_ids().await.into_iter().collect();

    let chat_id = Uuid::new_v4();
    let mut tx = state.pool.begin().await?;

    sqlx::query(
        "INSERT INTO chats (id, kind, title, dm_user_low, dm_user_high, created_by) \
         VALUES ($1, 'group', $2, NULL, NULL, $3)",
    )
    .bind(chat_id)
    .bind(&title)
    .bind(auth.user_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO chat_sequences (chat_id, last_msg_seq, last_event_seq) VALUES ($1, 0, 0)",
    )
    .bind(chat_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO chat_members (chat_id, user_id, role, joined_event_seq) \
         VALUES ($1, $2, 'owner', 0)",
    )
    .bind(chat_id)
    .bind(auth.user_id)
    .execute(&mut *tx)
    .await?;

    for uid in &other_members {
        sqlx::query(
            "INSERT INTO chat_members (chat_id, user_id, role, joined_event_seq) \
             VALUES ($1, $2, 'member', 0)",
        )
        .bind(chat_id)
        .bind(uid)
        .execute(&mut *tx)
        .await?;
    }

    let owner_dto = load_chat_dto_with_conn(&mut tx, chat_id, auth.user_id, &online_ids).await?;
    let mut member_dtos: Vec<(Uuid, ChatDto)> = Vec::with_capacity(other_members.len());
    for &uid in &other_members {
        let member_dto = load_chat_dto_with_conn(&mut tx, chat_id, uid, &online_ids).await?;
        member_dtos.push((uid, member_dto));
    }

    tx.commit().await?;

    state.events.add_chat_member(chat_id, auth.user_id).await;
    for &uid in &other_members {
        state.events.add_chat_member(chat_id, uid).await;
    }

    state
        .events
        .publish_user_event(
            auth.user_id,
            ServerWsFrame::ChatCreated {
                chat: Box::new(owner_dto.clone()),
            },
        )
        .await;

    for (uid, member_dto) in member_dtos {
        state
            .events
            .publish_user_event(
                uid,
                ServerWsFrame::ChatCreated {
                    chat: Box::new(member_dto),
                },
            )
            .await;
    }

    Ok((StatusCode::CREATED, Json(owner_dto)))
}

/// `PATCH /api/v1/chats/{chat_id}` — rename a group chat (owner only).
pub async fn update_chat(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    ApiJson(req): ApiJson<UpdateChatRequest>,
) -> Result<Json<ChatDto>, AppError> {
    let title = validate_group_title(&req.title)?;
    let online_ids: HashSet<Uuid> = state.events.online_user_ids().await.into_iter().collect();
    let mut tx = state.pool.begin().await?;

    let (_last_msg_seq, last_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;
    let membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;
    if membership.kind != ChatKind::Group {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "cannot rename a DM chat",
        ));
    }
    if membership.role != ChatMemberRole::Owner {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "only group owner can rename chat",
        ));
    }

    let next_event_seq = last_event_seq.saturating_add(1);

    sqlx::query("UPDATE chats SET title = $2 WHERE id = $1")
        .bind(chat_id)
        .bind(&title)
        .execute(&mut *tx)
        .await?;

    sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
        .bind(chat_id)
        .bind(next_event_seq)
        .execute(&mut *tx)
        .await?;

    let frame = ServerWsFrame::ChatUpdated {
        chat_id,
        event_seq: next_event_seq,
        title: Some(title),
    };
    insert_chat_event(&mut tx, chat_id, next_event_seq, "chat_updated", &frame).await?;

    let dto = load_chat_dto_with_conn(&mut tx, chat_id, auth.user_id, &online_ids).await?;

    tx.commit().await?;

    state.events.publish_chat_event(chat_id, frame).await;

    Ok(Json(dto))
}

/// `POST /api/v1/chats/{chat_id}/members` — add or re-add a member to a group (owner only).
pub async fn add_member(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    ApiJson(req): ApiJson<AddChatMemberRequest>,
) -> Result<Json<ChatDto>, AppError> {
    let online_ids: HashSet<Uuid> = state.events.online_user_ids().await.into_iter().collect();
    let mut tx = state.pool.begin().await?;

    let (cur_msg_seq, cur_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;
    let membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;
    if membership.kind != ChatKind::Group {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "cannot add members to a DM chat",
        ));
    }
    if membership.role != ChatMemberRole::Owner {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "only group owner can add members",
        ));
    }

    let user_row = sqlx::query("SELECT disabled_at, deleted_at FROM users WHERE id = $1")
        .bind(req.user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "user not found"))?;

    let disabled_at: Option<DateTime<Utc>> = user_row.try_get("disabled_at")?;
    let deleted_at: Option<DateTime<Utc>> = user_row.try_get("deleted_at")?;
    if disabled_at.is_some() || deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "cannot add a disabled or deleted user",
        ));
    }

    let next_event_seq = cur_event_seq.saturating_add(1);

    // Atomic insert/re-join: `WHERE chat_members.left_at IS NOT NULL` guarantees
    // an already-active member (including owner) yields 0 rows -> 409 ALREADY_MEMBER
    // without demoting owner or resetting last_read_seq.
    let upsert_res = sqlx::query(
        "INSERT INTO chat_members \
            (chat_id, user_id, role, joined_at, joined_event_seq, left_at, last_read_seq) \
         VALUES ($1, $2, 'member', now(), $3, NULL, $4) \
         ON CONFLICT (chat_id, user_id) DO UPDATE \
         SET left_at = NULL, \
             joined_at = now(), \
             joined_event_seq = $3, \
             role = 'member', \
             last_read_seq = $4 \
         WHERE chat_members.left_at IS NOT NULL",
    )
    .bind(chat_id)
    .bind(req.user_id)
    .bind(next_event_seq)
    .bind(cur_msg_seq)
    .execute(&mut *tx)
    .await?;

    if upsert_res.rows_affected() == 0 {
        return Err(AppError::new(
            ErrorCode::AlreadyMember,
            "user is already an active member of this chat",
        ));
    }

    let active_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_members WHERE chat_id = $1 AND left_at IS NULL",
    )
    .bind(chat_id)
    .fetch_one(&mut *tx)
    .await?;

    if active_count > MAX_GROUP_MEMBERS as i64 {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            format!("group cannot exceed {MAX_GROUP_MEMBERS} members"),
        ));
    }

    sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
        .bind(chat_id)
        .bind(next_event_seq)
        .execute(&mut *tx)
        .await?;

    let frame = ServerWsFrame::ChatMemberChanged {
        chat_id,
        event_seq: next_event_seq,
        user_id: req.user_id,
        change: ChatMemberChangeKind::Added,
        role: Some(ChatMemberRole::Member),
    };
    insert_chat_event(
        &mut tx,
        chat_id,
        next_event_seq,
        "chat_member_changed",
        &frame,
    )
    .await?;

    let member_dto = load_chat_dto_with_conn(&mut tx, chat_id, req.user_id, &online_ids).await?;
    let owner_dto = load_chat_dto_with_conn(&mut tx, chat_id, auth.user_id, &online_ids).await?;

    tx.commit().await?;

    state.events.add_chat_member(chat_id, req.user_id).await;
    state
        .events
        .publish_user_event(
            req.user_id,
            ServerWsFrame::ChatCreated {
                chat: Box::new(member_dto),
            },
        )
        .await;
    state.events.publish_chat_event(chat_id, frame).await;

    Ok(Json(owner_dto))
}

struct MemberRemovalEffects {
    chat_frames: Vec<ServerWsFrame>,
    livekit_removals: Vec<String>,
    livekit_deletes: Vec<String>,
}

/// `DELETE /api/v1/chats/{chat_id}/members/{user_id}` — leave or kick from a group chat.
pub async fn remove_member(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((chat_id, target_user_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin().await?;

    let (_last_msg_seq, mut last_event_seq) = lock_chat_sequences(&mut tx, chat_id).await?;
    let membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;
    if membership.kind != ChatKind::Group {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "cannot remove members from a DM chat",
        ));
    }

    let is_self_leave = target_user_id == auth.user_id;
    if !is_self_leave && membership.role != ChatMemberRole::Owner {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "only group owner can remove other members",
        ));
    }

    let target_role_str: String = sqlx::query_scalar(
        "SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2 AND left_at IS NULL",
    )
    .bind(chat_id)
    .bind(target_user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "member not found in chat"))?;

    sqlx::query(
        "UPDATE chat_members \
         SET left_at = now() \
         WHERE chat_id = $1 AND user_id = $2 AND left_at IS NULL",
    )
    .bind(chat_id)
    .bind(target_user_id)
    .execute(&mut *tx)
    .await?;

    let mut effects = MemberRemovalEffects {
        chat_frames: Vec::new(),
        livekit_removals: Vec::new(),
        livekit_deletes: Vec::new(),
    };

    last_event_seq = last_event_seq.saturating_add(1);
    let change = if is_self_leave {
        ChatMemberChangeKind::Left
    } else {
        ChatMemberChangeKind::Removed
    };
    let leave_frame = ServerWsFrame::ChatMemberChanged {
        chat_id,
        event_seq: last_event_seq,
        user_id: target_user_id,
        change,
        role: None,
    };
    insert_chat_event(
        &mut tx,
        chat_id,
        last_event_seq,
        "chat_member_changed",
        &leave_frame,
    )
    .await?;
    effects.chat_frames.push(leave_frame);

    if target_role_str == "owner" {
        let next_owner: Option<Uuid> = sqlx::query_scalar(
            "SELECT cm.user_id \
             FROM chat_members cm \
             JOIN users u ON u.id = cm.user_id \
             WHERE cm.chat_id = $1 \
               AND cm.left_at IS NULL \
               AND u.disabled_at IS NULL \
               AND u.deleted_at IS NULL \
             ORDER BY cm.joined_at ASC, cm.user_id ASC LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(new_owner_id) = next_owner {
            sqlx::query(
                "UPDATE chat_members SET role = 'owner' WHERE chat_id = $1 AND user_id = $2",
            )
            .bind(chat_id)
            .bind(new_owner_id)
            .execute(&mut *tx)
            .await?;

            last_event_seq = last_event_seq.saturating_add(1);
            let role_frame = ServerWsFrame::ChatMemberChanged {
                chat_id,
                event_seq: last_event_seq,
                user_id: new_owner_id,
                change: ChatMemberChangeKind::RoleChanged,
                role: Some(ChatMemberRole::Owner),
            };
            insert_chat_event(
                &mut tx,
                chat_id,
                last_event_seq,
                "chat_member_changed",
                &role_frame,
            )
            .await?;
            effects.chat_frames.push(role_frame);
        } else {
            sqlx::query("UPDATE chats SET archived_at = now() WHERE id = $1")
                .bind(chat_id)
                .execute(&mut *tx)
                .await?;
        }
    }

    sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
        .bind(chat_id)
        .bind(last_event_seq)
        .execute(&mut *tx)
        .await?;

    // If the removed/leaving member is participating in an active call in this chat,
    // mark them as left, end the call if 0 joined participants remain, and clean up LiveKit.
    if let Some(call_row) = sqlx::query(
        "SELECT c.id, c.kind, c.status, c.livekit_room, c.started_by, c.started_at \
         FROM calls c \
         JOIN call_participants cp ON cp.call_id = c.id \
         WHERE c.chat_id = $1 \
           AND cp.user_id = $2 \
           AND cp.state IN ('ringing', 'joined') \
           AND c.status IN ('ringing', 'active') \
         FOR UPDATE OF c",
    )
    .bind(chat_id)
    .bind(target_user_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        let call_id: Uuid = call_row.try_get("id")?;
        let kind_str: String = call_row.try_get("kind")?;
        let status_str: String = call_row.try_get("status")?;
        let livekit_room: String = call_row.try_get("livekit_room")?;
        let started_by: Uuid = call_row.try_get("started_by")?;
        let started_at: DateTime<Utc> = call_row.try_get("started_at")?;

        sqlx::query(
            "UPDATE call_participants \
             SET state = 'left', left_at = now() \
             WHERE call_id = $1 AND user_id = $2",
        )
        .bind(call_id)
        .bind(target_user_id)
        .execute(&mut *tx)
        .await?;

        let participants = load_call_participants(&mut tx, call_id).await?;
        let joined_count = participants
            .iter()
            .filter(|p| p.state == CallParticipantState::Joined)
            .count();

        effects.livekit_removals.push(livekit_room.clone());

        if joined_count == 0 {
            sqlx::query(
                "UPDATE calls \
                 SET status = 'ended', ended_at = now(), end_reason = 'member_removed' \
                 WHERE id = $1 AND status IN ('ringing', 'active')",
            )
            .bind(call_id)
            .execute(&mut *tx)
            .await?;

            effects.livekit_deletes.push(livekit_room);
            effects.chat_frames.push(ServerWsFrame::CallEnded {
                call_id,
                chat_id,
                end_reason: Some("member_removed".to_owned()),
            });
        } else {
            let summary = CallSummaryDto {
                id: call_id,
                chat_id,
                kind: parse_call_kind(&kind_str),
                status: parse_call_status(&status_str),
                started_by,
                started_at,
                participants,
            };
            effects.chat_frames.push(ServerWsFrame::CallUpdated {
                call: Box::new(summary),
                accepted_session_id: None,
            });
        }
    }

    tx.commit().await?;

    for frame in effects.chat_frames {
        state.events.publish_chat_event(chat_id, frame).await;
    }
    state
        .events
        .remove_chat_member(chat_id, target_user_id)
        .await;

    let identity = target_user_id.to_string();
    for room in effects.livekit_removals {
        if let Err(err) = state.livekit.remove_participant(&room, &identity).await {
            tracing::warn!(room = %room, user_id = %target_user_id, error = %err, "livekit remove_participant failed");
        }
    }
    for room in effects.livekit_deletes {
        if let Err(err) = state.livekit.delete_room(&room).await {
            tracing::warn!(room = %room, error = %err, "livekit delete_room failed");
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/chats/{chat_id}/read` — monotonically advance `last_read_seq` clamped to `last_msg_seq`.
pub async fn mark_read(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    ApiJson(req): ApiJson<MarkReadRequest>,
) -> Result<Json<MarkReadResponse>, AppError> {
    if req.last_read_seq < 0 {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "last_read_seq must be non-negative",
        ));
    }

    let mut tx = state.pool.begin().await?;
    let _membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let last_read_seq: i64 = sqlx::query_scalar(
        "UPDATE chat_members cm \
         SET last_read_seq = GREATEST(cm.last_read_seq, LEAST($3, cs.last_msg_seq)) \
         FROM chat_sequences cs \
         WHERE cm.chat_id = $1 \
           AND cm.user_id = $2 \
           AND cm.left_at IS NULL \
           AND cs.chat_id = cm.chat_id \
         RETURNING cm.last_read_seq",
    )
    .bind(chat_id)
    .bind(auth.user_id)
    .bind(req.last_read_seq)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotMember, "not an active member of this chat"))?;

    let unread_count = compute_unread_count(&mut tx, chat_id, auth.user_id, last_read_seq).await?;
    tx.commit().await?;

    state
        .events
        .publish_user_event(
            auth.user_id,
            ServerWsFrame::ReadReceipt {
                chat_id,
                last_read_seq,
                unread_count,
            },
        )
        .await;

    Ok(Json(MarkReadResponse {
        chat_id,
        last_read_seq,
        unread_count,
    }))
}

/// `PATCH /api/v1/chats/{chat_id}/mute` — set or clear per-chat mute timestamp.
pub async fn mute_chat(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    ApiJson(req): ApiJson<MuteChatRequest>,
) -> Result<Json<ChatDto>, AppError> {
    let online_ids: HashSet<Uuid> = state.events.online_user_ids().await.into_iter().collect();
    let mut tx = state.pool.begin().await?;
    let _membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let res = sqlx::query(
        "UPDATE chat_members \
         SET muted_until = $3 \
         WHERE chat_id = $1 AND user_id = $2 AND left_at IS NULL",
    )
    .bind(chat_id)
    .bind(auth.user_id)
    .bind(req.muted_until)
    .execute(&mut *tx)
    .await?;

    if res.rows_affected() == 0 {
        return Err(AppError::new(
            ErrorCode::NotMember,
            "not an active member of this chat",
        ));
    }

    let dto = load_chat_dto_with_conn(&mut tx, chat_id, auth.user_id, &online_ids).await?;

    tx.commit().await?;

    Ok(Json(dto))
}
