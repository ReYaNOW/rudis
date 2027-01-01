//! Administrator endpoints (`/api/v1/admin/*`), last-admin guardrail,
//! and unified user deactivation/deletion cleanup (spec §4.3.4).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use rudis_proto::{
    AdminOverviewDto, AdminSettingsDto, CallKind, CallParticipantDto, CallParticipantState,
    CallStatus, CallSummaryDto, ChatMemberChangeKind, ChatMemberRole, CreateInviteRequest,
    CreateInviteResponse, ErrorCode, InviteDto, RotateStaticInviteResponse, ServerWsFrame,
    UpdateAdminSettingsRequest, UpdateAdminUserRequest, UserDto, validate_max_attachment_bytes,
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AdminUser, ApiJson, AppError};
use crate::config::{generate_invite_code, invite_code_preview, sha256_bytes};
use crate::routes_auth::row_to_user_dto;

/// `GET /api/v1/admin/overview` — server settings, decrypted static invite code, and stats.
pub async fn overview(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Result<Json<AdminOverviewDto>, AppError> {
    let settings_row = sqlx::query(
        "SELECT static_invite_code_encrypted, static_invite_nonce, \
                require_invite_code, allow_guest_join, max_attachment_bytes, updated_at \
         FROM server_settings WHERE id = 1",
    )
    .fetch_one(&state.pool)
    .await?;

    let ct: Vec<u8> = settings_row.try_get("static_invite_code_encrypted")?;
    let nonce: Vec<u8> = settings_row.try_get("static_invite_nonce")?;
    let static_invite_code = state.keys.decrypt_invite(&ct, &nonce).map_err(|err| {
        tracing::error!(error = %err, "failed to decrypt static invite code");
        AppError::new(
            ErrorCode::InternalError,
            "failed to decrypt server invite code",
        )
    })?;

    let settings = AdminSettingsDto {
        require_invite_code: settings_row.try_get("require_invite_code")?,
        allow_guest_join: settings_row.try_get("allow_guest_join")?,
        max_attachment_bytes: settings_row.try_get("max_attachment_bytes")?,
        updated_at: settings_row.try_get("updated_at")?,
    };

    let total_users: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE deleted_at IS NULL")
            .fetch_one(&state.pool)
            .await?;
    let active_users: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users WHERE deleted_at IS NULL AND disabled_at IS NULL",
    )
    .fetch_one(&state.pool)
    .await?;
    let active_calls: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM calls WHERE status IN ('ringing', 'active')")
            .fetch_one(&state.pool)
            .await?;
    let storage_bytes: i64 =
        sqlx::query_scalar("SELECT COALESCE(SUM(size_bytes), 0)::BIGINT FROM attachments")
            .fetch_one(&state.pool)
            .await?;
    let online_users = state.events.online_user_ids().await.len() as u64;

    Ok(Json(AdminOverviewDto {
        settings,
        static_invite_code,
        total_users: u64::try_from(total_users).unwrap_or(0),
        active_users: u64::try_from(active_users).unwrap_or(0),
        online_users,
        active_calls: u64::try_from(active_calls).unwrap_or(0),
        storage_bytes: u64::try_from(storage_bytes).unwrap_or(0),
    }))
}

/// `POST /api/v1/admin/invite/rotate` — rotates the static invite code without revoking sessions.
pub async fn rotate_static_invite(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Result<Json<RotateStaticInviteResponse>, AppError> {
    let new_code = rotate_static_invite_in_db(&state.pool, &state.keys).await?;
    Ok(Json(RotateStaticInviteResponse {
        static_invite_code: new_code,
    }))
}

/// Shared helper used by both HTTP `POST /admin/invite/rotate` and CLI `admin rotate-invite`.
pub(crate) async fn rotate_static_invite_in_db(
    pool: &sqlx::PgPool,
    keys: &crate::config::CryptoKeys,
) -> Result<String, AppError> {
    let new_code = generate_invite_code();
    let hash = sha256_bytes(&new_code);
    let (encrypted, nonce) = keys.encrypt_invite(&new_code).map_err(|err| {
        tracing::error!(error = %err, "failed to encrypt rotated invite code");
        AppError::new(ErrorCode::InternalError, "failed to encrypt invite code")
    })?;

    sqlx::query(
        "UPDATE server_settings \
         SET static_invite_code_hash = $1, \
             static_invite_code_encrypted = $2, \
             static_invite_nonce = $3, \
             updated_at = now() \
         WHERE id = 1",
    )
    .bind(hash.as_slice())
    .bind(encrypted.as_slice())
    .bind(nonce.as_slice())
    .execute(pool)
    .await?;

    Ok(new_code)
}

/// `GET /api/v1/admin/invites` — lists invites (preview only, never plaintext).
pub async fn list_invites(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Result<Json<Vec<InviteDto>>, AppError> {
    let rows = sqlx::query(
        "SELECT id, code_preview, created_by, max_uses, uses_count, expires_at, revoked_at, created_at \
         FROM invites ORDER BY created_at DESC",
    )
    .fetch_all(&state.pool)
    .await?;

    let mut invites = Vec::with_capacity(rows.len());
    for row in rows {
        invites.push(row_to_invite_dto(&row)?);
    }
    Ok(Json(invites))
}

const MAX_INVITE_EXPIRES_IN_HOURS: u32 = 87_600;

fn resolve_invite_expires_at(
    now: DateTime<Utc>,
    expires_in_hours: Option<u32>,
) -> Result<Option<DateTime<Utc>>, AppError> {
    match expires_in_hours {
        None => Ok(None),
        Some(0) => Err(AppError::new(
            ErrorCode::ValidationError,
            "expires_in_hours must be positive",
        )),
        Some(hours) if hours > MAX_INVITE_EXPIRES_IN_HOURS => Err(AppError::new(
            ErrorCode::ValidationError,
            "expires_in_hours is out of range",
        )),
        Some(hours) => Duration::try_hours(i64::from(hours))
            .and_then(|d| now.checked_add_signed(d))
            .map(Some)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::ValidationError,
                    "expires_in_hours is out of range",
                )
            }),
    }
}

/// `POST /api/v1/admin/invites` — creates a limited/one-time invite and returns plaintext once.
pub async fn create_invite(
    State(state): State<AppState>,
    AdminUser(admin): AdminUser,
    ApiJson(req): ApiJson<CreateInviteRequest>,
) -> Result<(StatusCode, Json<CreateInviteResponse>), AppError> {
    if let Some(max_uses) = req.max_uses
        && max_uses <= 0
    {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "max_uses must be positive",
        ));
    }
    let expires_at = resolve_invite_expires_at(Utc::now(), req.expires_in_hours)?;

    let plaintext_code = generate_invite_code();
    let code_hash = sha256_bytes(&plaintext_code);
    let code_preview = invite_code_preview(&plaintext_code);
    let invite_id = Uuid::new_v4();

    let row = sqlx::query(
        "INSERT INTO invites (id, code_hash, code_preview, created_by, max_uses, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         RETURNING id, code_preview, created_by, max_uses, uses_count, expires_at, revoked_at, created_at",
    )
    .bind(invite_id)
    .bind(code_hash.as_slice())
    .bind(&code_preview)
    .bind(admin.user_id)
    .bind(req.max_uses)
    .bind(expires_at)
    .fetch_one(&state.pool)
    .await?;

    let invite = row_to_invite_dto(&row)?;
    Ok((
        StatusCode::CREATED,
        Json(CreateInviteResponse {
            invite,
            plaintext_code,
        }),
    ))
}

/// `DELETE /api/v1/admin/invites/{id}` — revokes an invite code.
pub async fn delete_invite(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(invite_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let exists: Option<Uuid> = sqlx::query_scalar(
        "UPDATE invites SET revoked_at = COALESCE(revoked_at, now()) \
         WHERE id = $1 RETURNING id",
    )
    .bind(invite_id)
    .fetch_optional(&state.pool)
    .await?;

    if exists.is_none() {
        return Err(AppError::new(ErrorCode::NotFound, "invite not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `PATCH /api/v1/admin/settings` — updates server registration/attachment settings.
pub async fn patch_settings(
    State(state): State<AppState>,
    _admin: AdminUser,
    ApiJson(req): ApiJson<UpdateAdminSettingsRequest>,
) -> Result<Json<AdminSettingsDto>, AppError> {
    if let Some(bytes) = req.max_attachment_bytes {
        validate_max_attachment_bytes(bytes)?;
    }

    let row = sqlx::query(
        "UPDATE server_settings \
         SET require_invite_code = COALESCE($1, require_invite_code), \
             allow_guest_join = COALESCE($2, allow_guest_join), \
             max_attachment_bytes = COALESCE($3, max_attachment_bytes), \
             updated_at = now() \
         WHERE id = 1 \
         RETURNING require_invite_code, allow_guest_join, max_attachment_bytes, updated_at",
    )
    .bind(req.require_invite_code)
    .bind(req.allow_guest_join)
    .bind(req.max_attachment_bytes)
    .fetch_one(&state.pool)
    .await?;

    Ok(Json(AdminSettingsDto {
        require_invite_code: row.try_get("require_invite_code")?,
        allow_guest_join: row.try_get("allow_guest_join")?,
        max_attachment_bytes: row.try_get("max_attachment_bytes")?,
        updated_at: row.try_get("updated_at")?,
    }))
}

/// `GET /api/v1/admin/users` — lists all non-deleted users.
pub async fn list_users(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Result<Json<Vec<UserDto>>, AppError> {
    let rows = sqlx::query(
        "SELECT id, username, display_name, kind, is_admin, disabled_at, created_at, \
                last_seen_at, avatar_hash \
         FROM users WHERE deleted_at IS NULL ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(&state.pool)
    .await?;

    let mut users = Vec::with_capacity(rows.len());
    for row in rows {
        users.push(row_to_user_dto(&row)?);
    }
    Ok(Json(users))
}

/// `PATCH /api/v1/admin/users/{id}` — updates admin flag or bans/unbans a user.
pub async fn patch_user(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(target_id): Path<Uuid>,
    ApiJson(req): ApiJson<UpdateAdminUserRequest>,
) -> Result<Json<UserDto>, AppError> {
    let mut tx = state.pool.begin().await?;

    // Serialize admin/user status mutations to prevent AB-BA deadlocks with
    // `ensure_not_last_active_admin` when two admins modify each other concurrently.
    sqlx::query("SELECT id FROM server_settings WHERE id = 1 FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;

    let target = sqlx::query(
        "SELECT id, kind, is_admin, disabled_at \
         FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(target_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "user not found"))?;

    let kind: String = target.try_get("kind")?;
    let cur_is_admin: bool = target.try_get("is_admin")?;
    let cur_disabled_at: Option<DateTime<Utc>> = target.try_get("disabled_at")?;

    if req.is_admin == Some(true) && kind == "guest" {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "guest accounts cannot be granted admin privileges",
        ));
    }

    let next_is_admin = req.is_admin.unwrap_or(cur_is_admin);
    let next_disabled = req.disabled.unwrap_or(cur_disabled_at.is_some());

    let was_active_admin = cur_is_admin && cur_disabled_at.is_none();
    let will_be_active_admin = next_is_admin && !next_disabled;
    if was_active_admin && !will_be_active_admin {
        ensure_not_last_active_admin(&mut tx).await?;
    }

    let updated_row = sqlx::query(
        "UPDATE users \
         SET is_admin = $2, \
             disabled_at = CASE WHEN $3 THEN COALESCE(disabled_at, now()) ELSE NULL END \
         WHERE id = $1 \
         RETURNING id, username, display_name, kind, is_admin, disabled_at, created_at, \
                   last_seen_at, avatar_hash",
    )
    .bind(target_id)
    .bind(next_is_admin)
    .bind(next_disabled)
    .fetch_one(&mut *tx)
    .await?;

    let user = row_to_user_dto(&updated_row)?;
    let effects = if cur_disabled_at.is_none() && next_disabled {
        Some(deactivate_user_in_tx(&mut tx, target_id).await?)
    } else {
        None
    };

    tx.commit().await?;

    if let Some(effects) = effects {
        apply_deactivation_effects(&state, target_id, effects).await;
    }

    Ok(Json(user))
}

/// `POST /api/v1/admin/users/{id}/revoke-sessions` — revokes all active sessions for a user.
pub async fn revoke_user_sessions(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(target_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM users WHERE id = $1 AND deleted_at IS NULL")
            .bind(target_id)
            .fetch_optional(&state.pool)
            .await?;
    if exists.is_none() {
        return Err(AppError::new(ErrorCode::NotFound, "user not found"));
    }

    let revoked_ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE sessions SET revoked_at = now() \
         WHERE user_id = $1 AND revoked_at IS NULL RETURNING id",
    )
    .bind(target_id)
    .fetch_all(&state.pool)
    .await?;

    state.sessions.mark_revoked(&revoked_ids);
    state.events.revoke_sessions(target_id, revoked_ids).await;

    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/v1/admin/users/{id}` — soft-deletes a user with full group/call/session cleanup.
pub async fn delete_user(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(target_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.pool.begin().await?;

    // Serialize admin/user status mutations to prevent AB-BA deadlocks with
    // `ensure_not_last_active_admin` when two admins modify each other concurrently.
    sqlx::query("SELECT id FROM server_settings WHERE id = 1 FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;

    let target = sqlx::query(
        "SELECT id, is_admin, disabled_at \
         FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(target_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "user not found"))?;

    let cur_is_admin: bool = target.try_get("is_admin")?;
    let cur_disabled_at: Option<DateTime<Utc>> = target.try_get("disabled_at")?;

    if cur_is_admin && cur_disabled_at.is_none() {
        ensure_not_last_active_admin(&mut tx).await?;
    }

    sqlx::query(
        "UPDATE users \
         SET deleted_at = now(), disabled_at = COALESCE(disabled_at, now()) \
         WHERE id = $1",
    )
    .bind(target_id)
    .execute(&mut *tx)
    .await?;

    let effects = deactivate_user_in_tx(&mut tx, target_id).await?;
    tx.commit().await?;

    apply_deactivation_effects(&state, target_id, effects).await;

    Ok(StatusCode::NO_CONTENT)
}

/// Ensures more than one active admin exists before demoting/disabling/deleting one.
async fn ensure_not_last_active_admin(conn: &mut PgConnection) -> Result<(), AppError> {
    let active_admin_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM users \
         WHERE is_admin = TRUE AND disabled_at IS NULL AND deleted_at IS NULL \
         ORDER BY id ASC \
         FOR UPDATE",
    )
    .fetch_all(conn)
    .await?;

    if active_admin_ids.len() <= 1 {
        return Err(AppError::new(
            ErrorCode::LastAdmin,
            "cannot demote, disable, or delete the last active administrator",
        ));
    }
    Ok(())
}

/// Post-commit side effects collected during user ban/deletion.
struct DeactivationEffects {
    revoked_sessions: Vec<Uuid>,
    removed_chat_ids: Vec<Uuid>,
    chat_frames: Vec<(Uuid, ServerWsFrame)>,
    livekit_removals: Vec<String>,
    livekit_deletes: Vec<String>,
}

/// Performs transactional cleanup for user ban or deletion (spec §4.3.4):
/// revokes sessions, leaves groups with owner transfer & `chat_events`,
/// and marks call participants `left` / ends calls under DM `<2` / group `0` rules.
async fn deactivate_user_in_tx(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> Result<DeactivationEffects, AppError> {
    let revoked_sessions: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE sessions SET revoked_at = now() \
         WHERE user_id = $1 AND revoked_at IS NULL RETURNING id",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut effects = DeactivationEffects {
        revoked_sessions,
        removed_chat_ids: Vec::new(),
        chat_frames: Vec::new(),
        livekit_removals: Vec::new(),
        livekit_deletes: Vec::new(),
    };

    cleanup_group_memberships(conn, user_id, &mut effects).await?;
    cleanup_live_calls(conn, user_id, &mut effects).await?;

    Ok(effects)
}

async fn cleanup_group_memberships(
    conn: &mut PgConnection,
    user_id: Uuid,
    effects: &mut DeactivationEffects,
) -> Result<(), AppError> {
    let chat_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT m.chat_id \
         FROM chat_members m \
         JOIN chats c ON c.id = m.chat_id \
         WHERE m.user_id = $1 AND m.left_at IS NULL AND c.kind = 'group' \
         ORDER BY m.chat_id ASC",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;

    for chat_id in chat_ids {
        let mut last_event_seq: i64 = sqlx::query_scalar(
            "SELECT last_event_seq FROM chat_sequences WHERE chat_id = $1 FOR UPDATE",
        )
        .bind(chat_id)
        .fetch_one(&mut *conn)
        .await?;

        let Some(role): Option<String> = sqlx::query_scalar(
            "UPDATE chat_members SET left_at = now() \
             WHERE chat_id = $1 AND user_id = $2 AND left_at IS NULL \
             RETURNING role",
        )
        .bind(chat_id)
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?
        else {
            continue;
        };

        last_event_seq = last_event_seq.saturating_add(1);
        let removed_frame = ServerWsFrame::ChatMemberChanged {
            chat_id,
            event_seq: last_event_seq,
            user_id,
            change: ChatMemberChangeKind::Removed,
            role: None,
        };
        insert_chat_event(
            conn,
            chat_id,
            last_event_seq,
            "chat_member_changed",
            &removed_frame,
        )
        .await?;
        effects.chat_frames.push((chat_id, removed_frame));
        effects.removed_chat_ids.push(chat_id);

        if role == "owner" {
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
            .fetch_optional(&mut *conn)
            .await?;

            if let Some(new_owner_id) = next_owner {
                sqlx::query(
                    "UPDATE chat_members SET role = 'owner' WHERE chat_id = $1 AND user_id = $2",
                )
                .bind(chat_id)
                .bind(new_owner_id)
                .execute(&mut *conn)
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
                    conn,
                    chat_id,
                    last_event_seq,
                    "chat_member_changed",
                    &role_frame,
                )
                .await?;
                effects.chat_frames.push((chat_id, role_frame));
            } else {
                sqlx::query("UPDATE chats SET archived_at = now() WHERE id = $1")
                    .bind(chat_id)
                    .execute(&mut *conn)
                    .await?;
            }
        }

        sqlx::query("UPDATE chat_sequences SET last_event_seq = $2 WHERE chat_id = $1")
            .bind(chat_id)
            .bind(last_event_seq)
            .execute(&mut *conn)
            .await?;
    }

    Ok(())
}

async fn cleanup_live_calls(
    conn: &mut PgConnection,
    user_id: Uuid,
    effects: &mut DeactivationEffects,
) -> Result<(), AppError> {
    let calls = sqlx::query(
        "SELECT c.id, c.chat_id, c.kind, c.status, c.livekit_room, c.started_by, c.started_at \
         FROM calls c \
         JOIN call_participants cp ON cp.call_id = c.id \
         WHERE cp.user_id = $1 \
           AND cp.state IN ('ringing', 'joined') \
           AND c.status IN ('ringing', 'active') \
         ORDER BY c.id ASC \
         FOR UPDATE OF c",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;

    for row in calls {
        let call_id: Uuid = row.try_get("id")?;
        let chat_id: Uuid = row.try_get("chat_id")?;
        let kind_str: String = row.try_get("kind")?;
        let status_str: String = row.try_get("status")?;
        let livekit_room: String = row.try_get("livekit_room")?;
        let started_by: Uuid = row.try_get("started_by")?;
        let started_at: DateTime<Utc> = row.try_get("started_at")?;

        sqlx::query(
            "UPDATE call_participants \
             SET state = 'left', left_at = now() \
             WHERE call_id = $1 AND user_id = $2",
        )
        .bind(call_id)
        .bind(user_id)
        .execute(&mut *conn)
        .await?;

        let participants = load_call_participants(conn, call_id).await?;
        let joined_count = participants
            .iter()
            .filter(|p| p.state == CallParticipantState::Joined)
            .count();

        let kind = if kind_str == "dm" {
            CallKind::Dm
        } else {
            CallKind::Group
        };
        let status = match status_str.as_str() {
            "ringing" => CallStatus::Ringing,
            "active" => CallStatus::Active,
            _ => CallStatus::Ended,
        };

        let should_end = match kind {
            CallKind::Dm => joined_count < 2,
            CallKind::Group => joined_count == 0,
        };

        effects.livekit_removals.push(livekit_room.clone());

        if should_end {
            sqlx::query(
                "UPDATE calls \
                 SET status = 'ended', ended_at = now(), end_reason = 'user_removed' \
                 WHERE id = $1 AND status IN ('ringing', 'active')",
            )
            .bind(call_id)
            .execute(&mut *conn)
            .await?;

            effects.livekit_deletes.push(livekit_room);
            effects.chat_frames.push((
                chat_id,
                ServerWsFrame::CallEnded {
                    call_id,
                    chat_id,
                    end_reason: Some("user_removed".to_owned()),
                },
            ));
        } else {
            let summary = CallSummaryDto {
                id: call_id,
                chat_id,
                kind,
                status,
                started_by,
                started_at,
                participants,
            };
            effects.chat_frames.push((
                chat_id,
                ServerWsFrame::CallUpdated {
                    call: Box::new(summary),
                    accepted_session_id: None,
                },
            ));
        }
    }

    Ok(())
}

async fn apply_deactivation_effects(state: &AppState, user_id: Uuid, effects: DeactivationEffects) {
    state.sessions.mark_revoked(&effects.revoked_sessions);
    state
        .events
        .revoke_sessions(user_id, effects.revoked_sessions)
        .await;

    for (chat_id, frame) in effects.chat_frames {
        state.events.publish_chat_event(chat_id, frame).await;
    }
    for chat_id in effects.removed_chat_ids {
        state.events.remove_chat_member(chat_id, user_id).await;
    }

    let identity = user_id.to_string();
    for room in effects.livekit_removals {
        if let Err(err) = state.livekit.remove_participant(&room, &identity).await {
            tracing::warn!(room = %room, user_id = %user_id, error = %err, "livekit remove_participant failed");
        }
    }
    for room in effects.livekit_deletes {
        if let Err(err) = state.livekit.delete_room(&room).await {
            tracing::warn!(room = %room, error = %err, "livekit delete_room failed");
        }
    }
}

async fn insert_chat_event(
    conn: &mut PgConnection,
    chat_id: Uuid,
    event_seq: i64,
    event_type: &str,
    frame: &ServerWsFrame,
) -> Result<(), AppError> {
    let payload = serde_json::to_value(frame)
        .map_err(|_| AppError::new(ErrorCode::InternalError, "failed to serialize chat event"))?;
    sqlx::query(
        "INSERT INTO chat_events (chat_id, event_seq, event_type, payload) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(chat_id)
    .bind(event_seq)
    .bind(event_type)
    .bind(payload)
    .execute(conn)
    .await?;
    Ok(())
}

async fn load_call_participants(
    conn: &mut PgConnection,
    call_id: Uuid,
) -> Result<Vec<CallParticipantDto>, AppError> {
    let rows = sqlx::query(
        "SELECT user_id, state, muted, deafened, camera_on, joined_at \
         FROM call_participants WHERE call_id = $1 ORDER BY user_id ASC",
    )
    .bind(call_id)
    .fetch_all(conn)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let state_str: String = row.try_get("state")?;
        let state = match state_str.as_str() {
            "ringing" => CallParticipantState::Ringing,
            "joined" => CallParticipantState::Joined,
            "declined" => CallParticipantState::Declined,
            _ => CallParticipantState::Left,
        };
        out.push(CallParticipantDto {
            user_id: row.try_get("user_id")?,
            state,
            muted: row.try_get("muted")?,
            deafened: row.try_get("deafened")?,
            camera_on: row.try_get("camera_on")?,
            joined_at: row.try_get("joined_at")?,
        });
    }
    Ok(out)
}

fn row_to_invite_dto(row: &sqlx::postgres::PgRow) -> Result<InviteDto, AppError> {
    Ok(InviteDto {
        id: row.try_get("id")?,
        code_preview: row.try_get("code_preview")?,
        created_by: row.try_get("created_by")?,
        max_uses: row.try_get("max_uses")?,
        uses_count: row.try_get("uses_count")?,
        expires_at: row.try_get("expires_at")?,
        revoked_at: row.try_get("revoked_at")?,
        created_at: row.try_get("created_at")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_invite_expires_at_validates_bounds_without_panicking() {
        let now = Utc::now();

        assert_eq!(resolve_invite_expires_at(now, None).expect("none"), None);

        let err_zero = resolve_invite_expires_at(now, Some(0)).expect_err("zero");
        assert_eq!(err_zero.0.code, ErrorCode::ValidationError);

        let valid = resolve_invite_expires_at(now, Some(24))
            .expect("24h")
            .expect("some");
        assert_eq!(valid, now + Duration::hours(24));

        let max_valid = resolve_invite_expires_at(now, Some(MAX_INVITE_EXPIRES_IN_HOURS))
            .expect("max bound")
            .expect("some");
        assert_eq!(
            max_valid,
            now + Duration::hours(i64::from(MAX_INVITE_EXPIRES_IN_HOURS))
        );

        let err_above = resolve_invite_expires_at(now, Some(MAX_INVITE_EXPIRES_IN_HOURS + 1))
            .expect_err("above max");
        assert_eq!(err_above.0.code, ErrorCode::ValidationError);

        let err_u32_max = resolve_invite_expires_at(now, Some(u32::MAX)).expect_err("u32::MAX");
        assert_eq!(err_u32_max.0.code, ErrorCode::ValidationError);

        let err_overflow =
            resolve_invite_expires_at(DateTime::<Utc>::MAX_UTC, Some(1)).expect_err("overflow");
        assert_eq!(err_overflow.0.code, ErrorCode::ValidationError);
    }
}
