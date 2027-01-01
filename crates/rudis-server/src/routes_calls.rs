//! Call lifecycle REST endpoints and internal LiveKit webhook handler.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use rudis_proto::{
    ApiError, CallDto, CallKind, CallParticipantDto, CallParticipantState, CallStatus,
    CallSummaryDto, CallTokenResponse, ChatKind, ErrorCode, ServerWsFrame, StartCallRequest,
    StartCallResponse, UpdateCallStateRequest, UpdateRemoteAudioRequest, UpdateRemoteAudioResponse,
    mic_gain_permille_to_f32, mic_gain_to_permille, vad_db_to_tenths, vad_tenths_to_db,
};
use serde::de::DeserializeOwned;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AdminUser, ApiJson, AppError, AuthUser};
pub use crate::calls_reconciler::{
    CALL_ACTIVE_GRACE_SECS, CALL_RECONCILE_INTERVAL, CALL_RINGING_TIMEOUT_SECS, ReconcileReport,
    reconcile_calls_once, should_evict_missing_participant, spawn_call_reconciler,
};
use crate::livekit::{
    CALL_TOKEN_TTL_SECS, LiveKitWebhookEvent, generate_room_token, parse_call_id_from_room,
    room_name_for_call, verify_webhook_signature,
};
use crate::routes_chats::{lock_chat_sequences, require_active_member};

/// Optional JSON extractor: accepts an empty body as `T::default()`, while rejecting
/// malformed non-empty JSON with `400 BadRequest`.
pub struct OptionalApiJson<T>(pub T);

impl<S, T> FromRequest<S> for OptionalApiJson<T>
where
    T: DeserializeOwned + Default,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state).await.map_err(|err| {
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                AppError::new(ErrorCode::PayloadTooLarge, "request body exceeds limit")
            } else {
                AppError::new(ErrorCode::BadRequest, format!("failed to read body: {err}"))
            }
        })?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self(T::default()));
        }
        let parsed = serde_json::from_slice::<T>(&bytes).map_err(|err| {
            AppError::new(
                ErrorCode::BadRequest,
                format!("invalid JSON payload: {err}"),
            )
        })?;
        Ok(Self(parsed))
    }
}

async fn ensure_livekit_healthy(state: &AppState) -> Result<(), AppError> {
    if state.livekit.is_healthy().await {
        Ok(())
    } else {
        Err(AppError::new(
            ErrorCode::LivekitUnavailable,
            "LiveKit media server is unavailable",
        ))
    }
}

pub(crate) fn parse_call_kind(raw: &str) -> CallKind {
    if raw == "dm" {
        CallKind::Dm
    } else {
        CallKind::Group
    }
}

pub(crate) fn parse_call_status(raw: &str) -> CallStatus {
    match raw {
        "ringing" => CallStatus::Ringing,
        "active" => CallStatus::Active,
        _ => CallStatus::Ended,
    }
}

fn parse_participant_state(raw: &str) -> CallParticipantState {
    match raw {
        "ringing" => CallParticipantState::Ringing,
        "joined" => CallParticipantState::Joined,
        "declined" => CallParticipantState::Declined,
        _ => CallParticipantState::Left,
    }
}

/// Pure helper determining whether a call should end given its kind, status, and remaining joined count.
#[must_use]
pub const fn should_end_call(kind: CallKind, status: CallStatus, remaining_joined: usize) -> bool {
    match kind {
        CallKind::Dm => matches!(status, CallStatus::Ringing) || remaining_joined < 2,
        CallKind::Group => remaining_joined == 0,
    }
}

pub(crate) async fn load_call_participants(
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
            state: parse_participant_state(&state_str),
            muted: row.try_get("muted")?,
            deafened: row.try_get("deafened")?,
            camera_on: row.try_get("camera_on")?,
            joined_at: row.try_get("joined_at")?,
        });
    }
    Ok(out)
}

pub(crate) async fn load_call_dto(
    conn: &mut PgConnection,
    call_id: Uuid,
) -> Result<CallDto, AppError> {
    let row = sqlx::query(
        "SELECT id, chat_id, kind, status, livekit_room, started_by, \
                started_at, activated_at, ended_at, end_reason \
         FROM calls \
         WHERE id = $1",
    )
    .bind(call_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let kind_str: String = row.try_get("kind")?;
    let status_str: String = row.try_get("status")?;
    let participants = load_call_participants(conn, call_id).await?;

    Ok(CallDto {
        id: row.try_get("id")?,
        chat_id: row.try_get("chat_id")?,
        kind: parse_call_kind(&kind_str),
        status: parse_call_status(&status_str),
        livekit_room: row.try_get("livekit_room")?,
        started_by: row.try_get("started_by")?,
        started_at: row.try_get("started_at")?,
        activated_at: row.try_get("activated_at")?,
        ended_at: row.try_get("ended_at")?,
        end_reason: row.try_get("end_reason")?,
        participants,
    })
}

pub(crate) fn call_summary_from_dto(call: &CallDto) -> CallSummaryDto {
    CallSummaryDto {
        id: call.id,
        chat_id: call.chat_id,
        kind: call.kind,
        status: call.status,
        started_by: call.started_by,
        started_at: call.started_at,
        participants: call.participants.clone(),
    }
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == "23505")
}

/// `POST /api/v1/chats/{chat_id}/calls` — starts a DM or group call.
///
/// - DM glare: returns `409 CALL_ALREADY_EXISTS` with `active_call_id`.
/// - Group: idempotently joins an existing active call.
pub async fn start_call(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(chat_id): Path<Uuid>,
    OptionalApiJson(req): OptionalApiJson<StartCallRequest>,
) -> Result<(StatusCode, Json<StartCallResponse>), AppError> {
    ensure_livekit_healthy(&state).await?;

    let mut tx = state.pool.begin().await?;
    let _ = lock_chat_sequences(&mut tx, chat_id).await?;
    let membership = require_active_member(&mut tx, chat_id, auth.user_id).await?;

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

        let peer_active: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM users \
                 WHERE id = $1 AND disabled_at IS NULL AND deleted_at IS NULL \
             )",
        )
        .bind(peer_id)
        .fetch_one(&mut *tx)
        .await?;
        if !peer_active {
            return Err(AppError::new(
                ErrorCode::Forbidden,
                "cannot start a call with an inactive user",
            ));
        }

        if let Some(existing_id) = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM calls \
             WHERE chat_id = $1 AND status IN ('ringing', 'active') \
             LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?
        {
            return Err(AppError::from(ApiError::call_already_exists(
                "call already exists in this chat",
                existing_id,
            )));
        }

        let call_id = Uuid::new_v4();
        let room = room_name_for_call(call_id);
        let insert_res = sqlx::query(
            "INSERT INTO calls (id, chat_id, kind, status, livekit_room, started_by) \
             VALUES ($1, $2, 'dm', 'ringing', $3, $4)",
        )
        .bind(call_id)
        .bind(chat_id)
        .bind(&room)
        .bind(auth.user_id)
        .execute(&mut *tx)
        .await;

        if let Err(err) = insert_res {
            if is_unique_violation(&err) {
                tx.rollback().await?;
                if let Some(existing_id) = sqlx::query_scalar::<_, Uuid>(
                    "SELECT id FROM calls \
                     WHERE chat_id = $1 AND status IN ('ringing', 'active') \
                     LIMIT 1",
                )
                .bind(chat_id)
                .fetch_optional(&state.pool)
                .await?
                {
                    return Err(AppError::from(ApiError::call_already_exists(
                        "call already exists in this chat",
                        existing_id,
                    )));
                }
            }
            return Err(AppError::from(err));
        }

        // Caller joins immediately; peer starts in `ringing` with `session_id = NULL`.
        sqlx::query(
            "INSERT INTO call_participants \
             (call_id, user_id, session_id, state, muted, deafened, camera_on, joined_at) \
             VALUES ($1, $2, $3, 'joined', FALSE, FALSE, $4, now()), \
                    ($1, $5, NULL, 'ringing', FALSE, FALSE, FALSE, NULL)",
        )
        .bind(call_id)
        .bind(auth.user_id)
        .bind(auth.session_id)
        .bind(req.with_video)
        .bind(peer_id)
        .execute(&mut *tx)
        .await?;

        let call = load_call_dto(&mut tx, call_id).await?;
        let token = generate_room_token(
            &state.config.livekit_api_key,
            &state.config.livekit_api_secret,
            call.id,
            auth.user_id,
        )?;
        tx.commit().await?;

        let summary = call_summary_from_dto(&call);
        state
            .events
            .publish_chat_event(
                chat_id,
                ServerWsFrame::CallRinging {
                    call: Box::new(summary),
                },
            )
            .await;

        return Ok((
            StatusCode::CREATED,
            Json(StartCallResponse {
                call,
                livekit_url: state.config.livekit_public_url.clone(),
                token,
                expires_in_secs: CALL_TOKEN_TTL_SECS,
            }),
        ));
    }

    // Group call: idempotently join an existing active call if one exists.
    if let Some(existing_id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM calls \
         WHERE chat_id = $1 AND status IN ('ringing', 'active') \
         FOR UPDATE",
    )
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        upsert_group_participant(
            &mut tx,
            existing_id,
            auth.user_id,
            auth.session_id,
            req.with_video,
        )
        .await?;
        let call = load_call_dto(&mut tx, existing_id).await?;
        let token = generate_room_token(
            &state.config.livekit_api_key,
            &state.config.livekit_api_secret,
            call.id,
            auth.user_id,
        )?;
        tx.commit().await?;

        let summary = call_summary_from_dto(&call);
        state
            .events
            .publish_chat_event(
                chat_id,
                ServerWsFrame::CallUpdated {
                    call: Box::new(summary),
                    accepted_session_id: None,
                },
            )
            .await;

        return Ok((
            StatusCode::OK,
            Json(StartCallResponse {
                call,
                livekit_url: state.config.livekit_public_url.clone(),
                token,
                expires_in_secs: CALL_TOKEN_TTL_SECS,
            }),
        ));
    }

    let call_id = Uuid::new_v4();
    let room = room_name_for_call(call_id);
    let insert_res = sqlx::query(
        "INSERT INTO calls (id, chat_id, kind, status, livekit_room, started_by, activated_at) \
         VALUES ($1, $2, 'group', 'active', $3, $4, now())",
    )
    .bind(call_id)
    .bind(chat_id)
    .bind(&room)
    .bind(auth.user_id)
    .execute(&mut *tx)
    .await;

    if let Err(err) = insert_res {
        if is_unique_violation(&err) {
            // Concurrent group start won the race: rollback and idempotently join.
            tx.rollback().await?;
            let mut retry_tx = state.pool.begin().await?;
            let _ = lock_chat_sequences(&mut retry_tx, chat_id).await?;
            let _ = require_active_member(&mut retry_tx, chat_id, auth.user_id).await?;
            let existing_id = sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM calls \
                 WHERE chat_id = $1 AND status IN ('ringing', 'active') \
                 FOR UPDATE",
            )
            .bind(chat_id)
            .fetch_optional(&mut *retry_tx)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::CallNotActive, "call is no longer active"))?;

            upsert_group_participant(
                &mut retry_tx,
                existing_id,
                auth.user_id,
                auth.session_id,
                req.with_video,
            )
            .await?;
            let call = load_call_dto(&mut retry_tx, existing_id).await?;
            let token = generate_room_token(
                &state.config.livekit_api_key,
                &state.config.livekit_api_secret,
                call.id,
                auth.user_id,
            )?;
            retry_tx.commit().await?;

            let summary = call_summary_from_dto(&call);
            state
                .events
                .publish_chat_event(
                    chat_id,
                    ServerWsFrame::CallUpdated {
                        call: Box::new(summary),
                        accepted_session_id: None,
                    },
                )
                .await;

            return Ok((
                StatusCode::OK,
                Json(StartCallResponse {
                    call,
                    livekit_url: state.config.livekit_public_url.clone(),
                    token,
                    expires_in_secs: CALL_TOKEN_TTL_SECS,
                }),
            ));
        }
        return Err(AppError::from(err));
    }

    upsert_group_participant(
        &mut tx,
        call_id,
        auth.user_id,
        auth.session_id,
        req.with_video,
    )
    .await?;
    let call = load_call_dto(&mut tx, call_id).await?;
    let token = generate_room_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        call.id,
        auth.user_id,
    )?;
    tx.commit().await?;

    let summary = call_summary_from_dto(&call);
    state
        .events
        .publish_chat_event(
            chat_id,
            ServerWsFrame::CallUpdated {
                call: Box::new(summary),
                accepted_session_id: None,
            },
        )
        .await;

    Ok((
        StatusCode::CREATED,
        Json(StartCallResponse {
            call,
            livekit_url: state.config.livekit_public_url.clone(),
            token,
            expires_in_secs: CALL_TOKEN_TTL_SECS,
        }),
    ))
}

async fn upsert_group_participant(
    conn: &mut PgConnection,
    call_id: Uuid,
    user_id: Uuid,
    session_id: Uuid,
    with_video: bool,
) -> Result<(), AppError> {
    let result = sqlx::query(
        "INSERT INTO call_participants \
         (call_id, user_id, session_id, state, muted, deafened, camera_on, joined_at, left_at) \
         VALUES ($1, $2, $3, 'joined', FALSE, FALSE, $4, now(), NULL) \
         ON CONFLICT (call_id, user_id) DO UPDATE \
         SET session_id = EXCLUDED.session_id, \
             state = 'joined', \
             muted = CASE WHEN call_participants.state = 'joined' THEN call_participants.muted ELSE FALSE END, \
             deafened = CASE WHEN call_participants.state = 'joined' THEN call_participants.deafened ELSE FALSE END, \
             camera_on = EXCLUDED.camera_on, \
             joined_at = now(), \
             left_at = NULL \
         WHERE call_participants.state != 'joined' \
            OR call_participants.session_id = EXCLUDED.session_id",
    )
    .bind(call_id)
    .bind(user_id)
    .bind(session_id)
    .bind(with_video)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "call belongs to a different session",
        ));
    }
    Ok(())
}

/// `POST /api/v1/calls/{call_id}/accept` — accepts a ringing DM call (`ringing -> active`).
pub async fn accept_call(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(call_id): Path<Uuid>,
    OptionalApiJson(req): OptionalApiJson<StartCallRequest>,
) -> Result<Json<StartCallResponse>, AppError> {
    ensure_livekit_healthy(&state).await?;

    let mut tx = state.pool.begin().await?;
    let chat_id: Uuid = sqlx::query_scalar("SELECT chat_id FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let _ = lock_chat_sequences(&mut tx, chat_id).await?;
    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let row = sqlx::query(
        "SELECT kind, started_by \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
    let started_by: Uuid = row.try_get("started_by")?;

    if kind != CallKind::Dm {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "accept is only valid for DM calls",
        ));
    }
    if auth.user_id == started_by {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "call initiator cannot accept their own call",
        ));
    }

    // Strict CAS transition ringing -> active + set activated_at = now().
    let updated = sqlx::query(
        "UPDATE calls \
         SET status = 'active', activated_at = now() \
         WHERE id = $1 AND status = 'ringing' \
         RETURNING id",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?;
    if updated.is_none() {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "call is no longer ringing",
        ));
    }

    sqlx::query(
        "UPDATE call_participants \
         SET state = 'joined', session_id = $3, camera_on = $4, joined_at = now(), left_at = NULL \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(call_id)
    .bind(auth.user_id)
    .bind(auth.session_id)
    .bind(req.with_video)
    .execute(&mut *tx)
    .await?;

    let call = load_call_dto(&mut tx, call_id).await?;
    let token = generate_room_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        call.id,
        auth.user_id,
    )?;
    tx.commit().await?;

    let summary = call_summary_from_dto(&call);
    state
        .events
        .publish_chat_event(
            chat_id,
            ServerWsFrame::CallUpdated {
                call: Box::new(summary),
                accepted_session_id: Some(auth.session_id),
            },
        )
        .await;

    Ok(Json(StartCallResponse {
        call,
        livekit_url: state.config.livekit_public_url.clone(),
        token,
        expires_in_secs: CALL_TOKEN_TTL_SECS,
    }))
}

/// `POST /api/v1/calls/{call_id}/decline` — declines a ringing DM call and deletes LiveKit room.
pub async fn decline_call(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(call_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    ensure_livekit_healthy(&state).await?;

    let mut tx = state.pool.begin().await?;
    let chat_id: Uuid = sqlx::query_scalar("SELECT chat_id FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let _ = lock_chat_sequences(&mut tx, chat_id).await?;
    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let row = sqlx::query(
        "SELECT kind, livekit_room, started_by \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
    let livekit_room: String = row.try_get("livekit_room")?;
    let started_by: Uuid = row.try_get("started_by")?;

    if kind != CallKind::Dm {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "decline is only valid for DM calls",
        ));
    }
    if auth.user_id == started_by {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "call initiator must use leave to cancel",
        ));
    }

    let updated = sqlx::query(
        "UPDATE calls \
         SET status = 'ended', ended_at = now(), end_reason = 'declined' \
         WHERE id = $1 AND status = 'ringing' \
         RETURNING id",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?;
    if updated.is_none() {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "call is no longer ringing",
        ));
    }

    sqlx::query(
        "UPDATE call_participants \
         SET state = 'declined', left_at = now() \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(call_id)
    .bind(auth.user_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE call_participants \
         SET state = 'left', left_at = now() \
         WHERE call_id = $1 AND user_id <> $2 AND state IN ('ringing', 'joined')",
    )
    .bind(call_id)
    .bind(auth.user_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    if let Err(err) = state.livekit.delete_room(&livekit_room).await {
        tracing::warn!(room = %livekit_room, error = %err, "livekit delete_room failed on decline");
    }
    state
        .events
        .publish_chat_event(
            chat_id,
            ServerWsFrame::CallEnded {
                call_id,
                chat_id,
                end_reason: Some("declined".to_owned()),
            },
        )
        .await;

    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/calls/{call_id}/join` — joins an active group call.
pub async fn join_call(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(call_id): Path<Uuid>,
    OptionalApiJson(req): OptionalApiJson<StartCallRequest>,
) -> Result<Json<StartCallResponse>, AppError> {
    ensure_livekit_healthy(&state).await?;

    let mut tx = state.pool.begin().await?;
    let chat_id: Uuid = sqlx::query_scalar("SELECT chat_id FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let _ = lock_chat_sequences(&mut tx, chat_id).await?;
    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let row = sqlx::query(
        "SELECT kind, status \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
    let status = parse_call_status(&row.try_get::<String, _>("status")?);

    if kind != CallKind::Group || status != CallStatus::Active {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "join is only valid for active group calls",
        ));
    }

    sqlx::query("UPDATE calls SET activated_at = COALESCE(activated_at, now()) WHERE id = $1")
        .bind(call_id)
        .execute(&mut *tx)
        .await?;

    upsert_group_participant(
        &mut tx,
        call_id,
        auth.user_id,
        auth.session_id,
        req.with_video,
    )
    .await?;

    let call = load_call_dto(&mut tx, call_id).await?;
    let token = generate_room_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        call.id,
        auth.user_id,
    )?;
    tx.commit().await?;

    let summary = call_summary_from_dto(&call);
    state
        .events
        .publish_chat_event(
            chat_id,
            ServerWsFrame::CallUpdated {
                call: Box::new(summary),
                accepted_session_id: None,
            },
        )
        .await;

    Ok(Json(StartCallResponse {
        call,
        livekit_url: state.config.livekit_public_url.clone(),
        token,
        expires_in_secs: CALL_TOKEN_TTL_SECS,
    }))
}

/// `POST /api/v1/calls/{call_id}/token` — mints a fresh Room JWT for the joined session.
pub async fn refresh_call_token(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(call_id): Path<Uuid>,
) -> Result<Json<CallTokenResponse>, AppError> {
    ensure_livekit_healthy(&state).await?;

    let mut tx = state.pool.begin().await?;
    let chat_id: Uuid = sqlx::query_scalar("SELECT chat_id FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let _ = lock_chat_sequences(&mut tx, chat_id).await?;
    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;

    let status_str: String =
        sqlx::query_scalar("SELECT status FROM calls WHERE id = $1 FOR UPDATE")
            .bind(call_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let status = parse_call_status(&status_str);
    if status == CallStatus::Ended {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "call has already ended",
        ));
    }

    verify_joined_session(&mut tx, call_id, auth.user_id, auth.session_id).await?;

    let token = generate_room_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        call_id,
        auth.user_id,
    )?;
    tx.commit().await?;

    Ok(Json(CallTokenResponse {
        call_id,
        livekit_url: state.config.livekit_public_url.clone(),
        token,
        expires_in_secs: CALL_TOKEN_TTL_SECS,
    }))
}

/// `POST /api/v1/calls/{call_id}/state` — updates mute/deafen/camera flags for the joined session.
pub async fn update_call_state(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(call_id): Path<Uuid>,
    ApiJson(req): ApiJson<UpdateCallStateRequest>,
) -> Result<Json<CallDto>, AppError> {
    ensure_livekit_healthy(&state).await?;

    let mut tx = state.pool.begin().await?;
    let call_row = sqlx::query("SELECT chat_id, status FROM calls WHERE id = $1 FOR UPDATE")
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let chat_id: Uuid = call_row.try_get("chat_id")?;
    let status = parse_call_status(&call_row.try_get::<String, _>("status")?);
    if status == CallStatus::Ended {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "call has already ended",
        ));
    }

    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;
    verify_joined_session(&mut tx, call_id, auth.user_id, auth.session_id).await?;

    sqlx::query(
        "UPDATE call_participants \
         SET muted = COALESCE($3, muted), \
             deafened = COALESCE($4, deafened), \
             camera_on = COALESCE($5, camera_on) \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(call_id)
    .bind(auth.user_id)
    .bind(req.muted)
    .bind(req.deafened)
    .bind(req.camera_on)
    .execute(&mut *tx)
    .await?;

    let call = load_call_dto(&mut tx, call_id).await?;
    tx.commit().await?;

    let summary = call_summary_from_dto(&call);
    state
        .events
        .publish_chat_event(
            chat_id,
            ServerWsFrame::CallUpdated {
                call: Box::new(summary),
                accepted_session_id: None,
            },
        )
        .await;

    Ok(Json(call))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ValidatedRemoteAudio {
    pub vad_threshold_db_tenths: Option<i16>,
    pub normalized_vad_db: Option<f32>,
    pub mic_gain_permille: Option<u16>,
    pub normalized_mic_gain: Option<f32>,
}

pub(crate) fn validate_remote_audio_request(
    actor_user_id: Uuid,
    target_user_id: Uuid,
    req: &UpdateRemoteAudioRequest,
) -> Result<ValidatedRemoteAudio, AppError> {
    if target_user_id == actor_user_id {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "cannot remotely control own audio",
        ));
    }

    if req.vad_threshold_db.is_none() && req.mic_gain.is_none() {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "at least one of vad_threshold_db or mic_gain must be provided",
        ));
    }

    let (vad_threshold_db_tenths, normalized_vad_db) = match req.vad_threshold_db {
        Some(db) => {
            let tenths = vad_db_to_tenths(db).ok_or_else(|| {
                AppError::new(
                    ErrorCode::BadRequest,
                    "vad_threshold_db must be a finite number in -60.0..=-10.0",
                )
            })?;
            let normalized = vad_tenths_to_db(tenths).ok_or_else(|| {
                AppError::new(
                    ErrorCode::BadRequest,
                    "vad_threshold_db must be a finite number in -60.0..=-10.0",
                )
            })?;
            (Some(tenths), Some(normalized))
        }
        None => (None, None),
    };

    let (mic_gain_permille, normalized_mic_gain) = match req.mic_gain {
        Some(gain) => {
            let permille = mic_gain_to_permille(gain).ok_or_else(|| {
                AppError::new(
                    ErrorCode::BadRequest,
                    "mic_gain must be a finite number in 0.0..=2.0",
                )
            })?;
            let normalized = mic_gain_permille_to_f32(permille).ok_or_else(|| {
                AppError::new(
                    ErrorCode::BadRequest,
                    "mic_gain must be a finite number in 0.0..=2.0",
                )
            })?;
            (Some(permille), Some(normalized))
        }
        None => (None, None),
    };

    Ok(ValidatedRemoteAudio {
        vad_threshold_db_tenths,
        normalized_vad_db,
        mic_gain_permille,
        normalized_mic_gain,
    })
}

/// `POST /api/v1/calls/{call_id}/participants/{user_id}/audio-control` — allows a server admin
/// joined in an active call to remotely adjust another joined participant's VAD threshold
/// and/or microphone input gain.
pub async fn update_remote_audio(
    State(state): State<AppState>,
    AdminUser(actor): AdminUser,
    Path((call_id, target_user_id)): Path<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<UpdateRemoteAudioRequest>,
) -> Result<Json<UpdateRemoteAudioResponse>, AppError> {
    state
        .rate_limiter
        .check_remote_audio_control(actor.user_id, target_user_id)?;

    let validated = validate_remote_audio_request(actor.user_id, target_user_id, &req)?;

    let mut tx = state.pool.begin().await?;
    let call_row = sqlx::query("SELECT chat_id, status FROM calls WHERE id = $1 FOR UPDATE")
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let chat_id: Uuid = call_row.try_get("chat_id")?;
    let status = parse_call_status(&call_row.try_get::<String, _>("status")?);
    if status != CallStatus::Active {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "call is not active",
        ));
    }

    let _ = require_active_member(&mut tx, chat_id, actor.user_id).await?;
    let _ = require_active_member(&mut tx, chat_id, target_user_id).await?;
    verify_joined_session(&mut tx, call_id, actor.user_id, actor.session_id).await?;

    let target_row = sqlx::query(
        "SELECT state, session_id \
         FROM call_participants \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(call_id)
    .bind(target_user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        AppError::new(
            ErrorCode::Conflict,
            "target participant is not joined in this call",
        )
    })?;

    let target_state = parse_participant_state(&target_row.try_get::<String, _>("state")?);
    let target_session_id: Option<Uuid> = target_row.try_get("session_id")?;
    let target_session_id = match (target_state, target_session_id) {
        (CallParticipantState::Joined, Some(sid)) => sid,
        _ => {
            return Err(AppError::new(
                ErrorCode::Conflict,
                "target participant is not joined in this call",
            ));
        }
    };

    tx.commit().await?;

    deliver_remote_audio_control(
        &state.ws_hub,
        target_session_id,
        ServerWsFrame::CallRemoteAudioControl {
            call_id,
            actor_user_id: actor.user_id,
            target_user_id,
            vad_threshold_db_tenths: validated.vad_threshold_db_tenths,
            mic_gain_permille: validated.mic_gain_permille,
        },
    )?;

    Ok(Json(UpdateRemoteAudioResponse {
        call_id,
        target_user_id,
        vad_threshold_db: validated.normalized_vad_db,
        mic_gain: validated.normalized_mic_gain,
    }))
}

fn deliver_remote_audio_control(
    ws_hub: &crate::ws_hub::WsHub,
    target_session_id: Uuid,
    frame: ServerWsFrame,
) -> Result<(), AppError> {
    if !ws_hub.send_to_session_best_effort(target_session_id, true, frame) {
        return Err(AppError::new(
            ErrorCode::Conflict,
            "target participant session is not reachable for remote audio control",
        ));
    }
    Ok(())
}

/// `POST /api/v1/calls/{call_id}/leave` — leaves an active call or cancels a ringing DM call.
pub async fn leave_call(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(call_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    ensure_livekit_healthy(&state).await?;

    let mut tx = state.pool.begin().await?;
    let call_row = sqlx::query(
        "SELECT chat_id, kind, status, livekit_room \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let chat_id: Uuid = call_row.try_get("chat_id")?;
    let kind = parse_call_kind(&call_row.try_get::<String, _>("kind")?);
    let status = parse_call_status(&call_row.try_get::<String, _>("status")?);
    let livekit_room: String = call_row.try_get("livekit_room")?;

    if status == CallStatus::Ended {
        return Err(AppError::new(
            ErrorCode::CallNotActive,
            "call has already ended",
        ));
    }

    // Enforce multi-device RBAC: only the joined session can leave or cancel.
    verify_joined_session(&mut tx, call_id, auth.user_id, auth.session_id).await?;

    sqlx::query(
        "UPDATE call_participants \
         SET state = 'left', left_at = now() \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(call_id)
    .bind(auth.user_id)
    .execute(&mut *tx)
    .await?;

    let participants = load_call_participants(&mut tx, call_id).await?;
    let remaining_joined = participants
        .iter()
        .filter(|p| p.state == CallParticipantState::Joined)
        .count();

    if should_end_call(kind, status, remaining_joined) {
        let end_reason = if status == CallStatus::Ringing {
            "cancelled"
        } else {
            "ended"
        };
        sqlx::query(
            "UPDATE calls \
             SET status = 'ended', ended_at = now(), end_reason = $2 \
             WHERE id = $1 AND status IN ('ringing', 'active')",
        )
        .bind(call_id)
        .bind(end_reason)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        if let Err(err) = state.livekit.delete_room(&livekit_room).await {
            tracing::warn!(room = %livekit_room, error = %err, "livekit delete_room failed on leave");
        }
        state
            .events
            .publish_chat_event(
                chat_id,
                ServerWsFrame::CallEnded {
                    call_id,
                    chat_id,
                    end_reason: Some(end_reason.to_owned()),
                },
            )
            .await;
    } else {
        let call = load_call_dto(&mut tx, call_id).await?;
        tx.commit().await?;

        let identity = auth.user_id.to_string();
        if let Err(err) = state
            .livekit
            .remove_participant(&livekit_room, &identity)
            .await
        {
            tracing::warn!(room = %livekit_room, user_id = %auth.user_id, error = %err, "livekit remove_participant failed on leave");
        }
        let summary = call_summary_from_dto(&call);
        state
            .events
            .publish_chat_event(
                chat_id,
                ServerWsFrame::CallUpdated {
                    call: Box::new(summary),
                    accepted_session_id: None,
                },
            )
            .await;
    }

    Ok(StatusCode::NO_CONTENT)
}

async fn verify_joined_session(
    conn: &mut PgConnection,
    call_id: Uuid,
    user_id: Uuid,
    current_session_id: Uuid,
) -> Result<(), AppError> {
    let row = sqlx::query(
        "SELECT state, session_id \
         FROM call_participants \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(call_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::Forbidden, "not a participant in this call"))?;

    let state = parse_participant_state(&row.try_get::<String, _>("state")?);
    let session_id: Option<Uuid> = row.try_get("session_id")?;

    if state != CallParticipantState::Joined {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "participant is not joined in this call",
        ));
    }
    if session_id != Some(current_session_id) {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "call belongs to a different session",
        ));
    }
    Ok(())
}

/// `POST /internal/livekit/webhook` — internal-only LiveKit webhook endpoint.
///
/// Validates both JWT signature and `SHA-256(raw_body)` claim before mutating call state.
/// For `participant_left`, verifies against LiveKit `ListParticipants` so `DUPLICATE_IDENTITY`
/// reconnects never evict an active participant.
pub async fn livekit_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<StatusCode, AppError> {
    let auth_header = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
    verify_webhook_signature(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        auth_header,
        &raw_body,
    )?;

    let event: LiveKitWebhookEvent = serde_json::from_slice(&raw_body).map_err(|err| {
        AppError::new(
            ErrorCode::BadRequest,
            format!("invalid webhook JSON payload: {err}"),
        )
    })?;

    match event.event.as_str() {
        "participant_left" => {
            let Some(room) = event.room else {
                return Ok(StatusCode::OK);
            };
            let Some(participant) = event.participant else {
                return Ok(StatusCode::OK);
            };
            let Some(call_id) = parse_call_id_from_room(&room.name) else {
                return Ok(StatusCode::OK);
            };
            let Ok(user_id) = Uuid::parse_str(&participant.identity) else {
                return Ok(StatusCode::OK);
            };

            let polled_at = Utc::now();
            // DUPLICATE_IDENTITY guard: confirm with LiveKit that this identity is truly absent.
            match state.livekit.list_participants(&room.name).await {
                Ok(live_identities) => {
                    if live_identities.iter().any(|id| id == &participant.identity) {
                        tracing::debug!(
                            call_id = %call_id,
                            user_id = %user_id,
                            "ignoring participant_left webhook because identity is still active in room"
                        );
                        return Ok(StatusCode::OK);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        room = %room.name,
                        error = %err,
                        "skipping participant_left webhook mutation because ListParticipants failed"
                    );
                    return Ok(StatusCode::OK);
                }
            }

            apply_confirmed_participant_left(&state, call_id, user_id, polled_at).await?;
        }
        "room_finished" => {
            let Some(room) = event.room else {
                return Ok(StatusCode::OK);
            };
            let Some(call_id) = parse_call_id_from_room(&room.name) else {
                return Ok(StatusCode::OK);
            };
            apply_room_finished(&state, call_id).await?;
        }
        _ => {}
    }

    Ok(StatusCode::OK)
}

async fn apply_confirmed_participant_left(
    state: &AppState,
    call_id: Uuid,
    user_id: Uuid,
    polled_at: DateTime<Utc>,
) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let Some(call_row) = sqlx::query(
        "SELECT chat_id, kind, status, livekit_room \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };

    let chat_id: Uuid = call_row.try_get("chat_id")?;
    let kind = parse_call_kind(&call_row.try_get::<String, _>("kind")?);
    let status = parse_call_status(&call_row.try_get::<String, _>("status")?);
    let livekit_room: String = call_row.try_get("livekit_room")?;

    if status == CallStatus::Ended {
        return Ok(());
    }

    let updated = sqlx::query(
        "UPDATE call_participants \
         SET state = 'left', left_at = now() \
         WHERE call_id = $1 \
           AND user_id = $2 \
           AND state = 'joined' \
           AND (joined_at IS NULL OR joined_at < $3)",
    )
    .bind(call_id)
    .bind(user_id)
    .bind(polled_at)
    .execute(&mut *tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(());
    }

    let participants = load_call_participants(&mut tx, call_id).await?;
    let remaining_joined = participants
        .iter()
        .filter(|p| p.state == CallParticipantState::Joined)
        .count();

    if should_end_call(kind, status, remaining_joined) {
        sqlx::query(
            "UPDATE calls \
             SET status = 'ended', ended_at = now(), end_reason = 'participants_left' \
             WHERE id = $1 AND status IN ('ringing', 'active')",
        )
        .bind(call_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        if let Err(err) = state.livekit.delete_room(&livekit_room).await {
            tracing::warn!(room = %livekit_room, error = %err, "livekit delete_room failed on webhook");
        }
        state
            .events
            .publish_chat_event(
                chat_id,
                ServerWsFrame::CallEnded {
                    call_id,
                    chat_id,
                    end_reason: Some("participants_left".to_owned()),
                },
            )
            .await;
    } else {
        let call = load_call_dto(&mut tx, call_id).await?;
        tx.commit().await?;

        let summary = call_summary_from_dto(&call);
        state
            .events
            .publish_chat_event(
                chat_id,
                ServerWsFrame::CallUpdated {
                    call: Box::new(summary),
                    accepted_session_id: None,
                },
            )
            .await;
    }

    Ok(())
}

async fn apply_room_finished(state: &AppState, call_id: Uuid) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let Some(row) = sqlx::query(
        "UPDATE calls \
         SET status = 'ended', ended_at = now(), end_reason = 'room_finished' \
         WHERE id = $1 AND status IN ('ringing', 'active') \
         RETURNING chat_id",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };

    let chat_id: Uuid = row.try_get("chat_id")?;
    sqlx::query(
        "UPDATE call_participants \
         SET state = 'left', left_at = now() \
         WHERE call_id = $1 AND state IN ('ringing', 'joined')",
    )
    .bind(call_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    state
        .events
        .publish_chat_event(
            chat_id,
            ServerWsFrame::CallEnded {
                call_id,
                chat_id,
                end_reason: Some("room_finished".to_owned()),
            },
        )
        .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_end_call_enforces_dm_lt_2_and_group_eq_0() {
        // DM ringing ends on initiator leave regardless of remaining count.
        assert!(should_end_call(CallKind::Dm, CallStatus::Ringing, 0));
        assert!(should_end_call(CallKind::Dm, CallStatus::Ringing, 1));
        // DM active ends whenever < 2 participants remain.
        assert!(should_end_call(CallKind::Dm, CallStatus::Active, 1));
        assert!(should_end_call(CallKind::Dm, CallStatus::Active, 0));
        assert!(!should_end_call(CallKind::Dm, CallStatus::Active, 2));

        // Group active stays alive at 1 participant, ends strictly at 0.
        assert!(!should_end_call(CallKind::Group, CallStatus::Active, 2));
        assert!(!should_end_call(CallKind::Group, CallStatus::Active, 1));
        assert!(should_end_call(CallKind::Group, CallStatus::Active, 0));
    }

    #[test]
    fn validate_remote_audio_request_rejects_invalid_and_normalizes_valid_inputs() {
        let actor = Uuid::new_v4();
        let target = Uuid::new_v4();

        let assert_bad_request = |a: Uuid, t: Uuid, req: UpdateRemoteAudioRequest| {
            let err = validate_remote_audio_request(a, t, &req).unwrap_err();
            assert_eq!(err.0.code, ErrorCode::BadRequest);
        };

        // Self-target.
        assert_bad_request(
            actor,
            actor,
            UpdateRemoteAudioRequest {
                vad_threshold_db: Some(-35.0),
                mic_gain: Some(1.0),
            },
        );
        // Both None.
        assert_bad_request(
            actor,
            target,
            UpdateRemoteAudioRequest {
                vad_threshold_db: None,
                mic_gain: None,
            },
        );
        // Non-finite and out-of-range VAD values.
        for bad_vad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -61.0, -9.0] {
            assert_bad_request(
                actor,
                target,
                UpdateRemoteAudioRequest {
                    vad_threshold_db: Some(bad_vad),
                    mic_gain: None,
                },
            );
        }
        // Non-finite and out-of-range mic gain values.
        for bad_gain in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 2.1] {
            assert_bad_request(
                actor,
                target,
                UpdateRemoteAudioRequest {
                    vad_threshold_db: None,
                    mic_gain: Some(bad_gain),
                },
            );
        }

        // Valid normalized values (both fields).
        let valid_both = validate_remote_audio_request(
            actor,
            target,
            &UpdateRemoteAudioRequest {
                vad_threshold_db: Some(-35.54),
                mic_gain: Some(1.2504),
            },
        )
        .unwrap();
        assert_eq!(valid_both.vad_threshold_db_tenths, Some(-355));
        assert_eq!(valid_both.normalized_vad_db, Some(-35.5));
        assert_eq!(valid_both.mic_gain_permille, Some(1250));
        assert_eq!(valid_both.normalized_mic_gain, Some(1.25));

        // Valid single-field requests at boundaries.
        let valid_vad_only = validate_remote_audio_request(
            actor,
            target,
            &UpdateRemoteAudioRequest {
                vad_threshold_db: Some(-60.0),
                mic_gain: None,
            },
        )
        .unwrap();
        assert_eq!(valid_vad_only.vad_threshold_db_tenths, Some(-600));
        assert_eq!(valid_vad_only.normalized_vad_db, Some(-60.0));
        assert_eq!(valid_vad_only.mic_gain_permille, None);
        assert_eq!(valid_vad_only.normalized_mic_gain, None);

        let valid_gain_only = validate_remote_audio_request(
            actor,
            target,
            &UpdateRemoteAudioRequest {
                vad_threshold_db: None,
                mic_gain: Some(2.0),
            },
        )
        .unwrap();
        assert_eq!(valid_gain_only.vad_threshold_db_tenths, None);
        assert_eq!(valid_gain_only.normalized_vad_db, None);
        assert_eq!(valid_gain_only.mic_gain_permille, Some(2000));
        assert_eq!(valid_gain_only.normalized_mic_gain, Some(2.0));
    }

    #[tokio::test]
    async fn deliver_remote_audio_control_returns_conflict_when_session_unreachable() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let hub = crate::ws_hub::WsHub::new(pool);
        let frame = ServerWsFrame::CallRemoteAudioControl {
            call_id: Uuid::new_v4(),
            actor_user_id: Uuid::new_v4(),
            target_user_id: Uuid::new_v4(),
            vad_threshold_db_tenths: Some(-350),
            mic_gain_permille: Some(1200),
        };
        let err = deliver_remote_audio_control(&hub, Uuid::new_v4(), frame).unwrap_err();
        assert_eq!(err.0.code, ErrorCode::Conflict);
    }
}
