//! Call lifecycle REST endpoints, internal LiveKit webhook handler, and 30s call reconciler.

use std::collections::HashSet;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use rudis_proto::{
    ApiError, CallDto, CallKind, CallParticipantDto, CallParticipantState, CallStatus,
    CallSummaryDto, CallTokenResponse, ChatKind, ErrorCode, ServerWsFrame, StartCallRequest,
    StartCallResponse, UpdateCallStateRequest,
};
use serde::de::DeserializeOwned;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{ApiJson, AppError, AuthUser};
use crate::livekit::{
    CALL_TOKEN_TTL_SECS, LiveKitWebhookEvent, generate_room_token, parse_call_id_from_room,
    room_name_for_call, verify_webhook_signature,
};
use crate::routes_chats::require_active_member;

/// Ringing timeout before the reconciler ends an unanswered DM call (45 seconds).
pub const CALL_RINGING_TIMEOUT_SECS: i64 = 45;
/// Grace window from `COALESCE(activated_at, started_at)` before reconciler checks LiveKit (30s).
pub const CALL_ACTIVE_GRACE_SECS: i64 = 30;
/// Background reconciler cadence (30 seconds).
pub const CALL_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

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

/// Summary returned by [`reconcile_calls_once`] for logging and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub timed_out_ringing: u64,
    pub ended_active: u64,
    pub updated_active: u64,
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
            state: parse_participant_state(&state_str),
            muted: row.try_get("muted")?,
            deafened: row.try_get("deafened")?,
            camera_on: row.try_get("camera_on")?,
            joined_at: row.try_get("joined_at")?,
        });
    }
    Ok(out)
}

async fn load_call_dto(conn: &mut PgConnection, call_id: Uuid) -> Result<CallDto, AppError> {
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

fn call_summary_from_dto(call: &CallDto) -> CallSummaryDto {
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
    sqlx::query(
        "INSERT INTO call_participants \
         (call_id, user_id, session_id, state, muted, deafened, camera_on, joined_at, left_at) \
         VALUES ($1, $2, $3, 'joined', FALSE, FALSE, $4, now(), NULL) \
         ON CONFLICT (call_id, user_id) DO UPDATE \
         SET session_id = EXCLUDED.session_id, \
             state = 'joined', \
             camera_on = EXCLUDED.camera_on, \
             joined_at = COALESCE(call_participants.joined_at, now()), \
             left_at = NULL",
    )
    .bind(call_id)
    .bind(user_id)
    .bind(session_id)
    .bind(with_video)
    .execute(&mut *conn)
    .await?;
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
    let row = sqlx::query(
        "SELECT chat_id, kind, status, started_by \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let chat_id: Uuid = row.try_get("chat_id")?;
    let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
    let started_by: Uuid = row.try_get("started_by")?;

    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;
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
    let row = sqlx::query(
        "SELECT chat_id, kind, livekit_room, started_by \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let chat_id: Uuid = row.try_get("chat_id")?;
    let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
    let livekit_room: String = row.try_get("livekit_room")?;
    let started_by: Uuid = row.try_get("started_by")?;

    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;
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
    let row = sqlx::query(
        "SELECT chat_id, kind, status \
         FROM calls \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "call not found"))?;

    let chat_id: Uuid = row.try_get("chat_id")?;
    let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
    let status = parse_call_status(&row.try_get::<String, _>("status")?);

    let _ = require_active_member(&mut tx, chat_id, auth.user_id).await?;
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

    let mut conn = state.pool.acquire().await?;
    let call_row = sqlx::query("SELECT chat_id, status FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_optional(&mut *conn)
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

    let _ = require_active_member(&mut conn, chat_id, auth.user_id).await?;
    verify_joined_session(&mut conn, call_id, auth.user_id, auth.session_id).await?;

    let token = generate_room_token(
        &state.config.livekit_api_key,
        &state.config.livekit_api_secret,
        call_id,
        auth.user_id,
    )?;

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

            apply_confirmed_participant_left(&state, call_id, user_id).await?;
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
         WHERE call_id = $1 AND user_id = $2 AND state = 'joined'",
    )
    .bind(call_id)
    .bind(user_id)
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

/// Executes one full pass of call reconciliation:
/// 1. Ends `ringing` calls older than 45 seconds (`end_reason = 'timeout'`).
/// 2. Reconciles `active` calls older than 30 seconds from `COALESCE(activated_at, started_at)`
///    against LiveKit `ListParticipants` (Twirp `404` -> 0 participants; transport/5xx -> skip).
pub async fn reconcile_calls_once(state: &AppState) -> Result<ReconcileReport, AppError> {
    let mut report = ReconcileReport::default();

    // 1. 45s ringing timeout.
    let stale_ringing: Vec<(Uuid, Uuid, String)> = sqlx::query(
        "SELECT id, chat_id, livekit_room \
         FROM calls \
         WHERE status = 'ringing' \
           AND started_at < now() - make_interval(secs => $1)",
    )
    .bind(CALL_RINGING_TIMEOUT_SECS as f64)
    .fetch_all(&state.pool)
    .await?
    .into_iter()
    .filter_map(|row| {
        Some((
            row.try_get("id").ok()?,
            row.try_get("chat_id").ok()?,
            row.try_get("livekit_room").ok()?,
        ))
    })
    .collect();

    for (call_id, chat_id, livekit_room) in stale_ringing {
        let mut tx = state.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE calls \
             SET status = 'ended', ended_at = now(), end_reason = 'timeout' \
             WHERE id = $1 AND status = 'ringing' \
             RETURNING id",
        )
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?;

        if updated.is_some() {
            sqlx::query(
                "UPDATE call_participants \
                 SET state = 'left', left_at = now() \
                 WHERE call_id = $1 AND state IN ('ringing', 'joined')",
            )
            .bind(call_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

            if let Err(err) = state.livekit.delete_room(&livekit_room).await {
                tracing::warn!(room = %livekit_room, error = %err, "livekit delete_room failed on ringing timeout");
            }
            state
                .events
                .publish_chat_event(
                    chat_id,
                    ServerWsFrame::CallEnded {
                        call_id,
                        chat_id,
                        end_reason: Some("timeout".to_owned()),
                    },
                )
                .await;
            report.timed_out_ringing = report.timed_out_ringing.saturating_add(1);
        }
    }

    // 2. Active calls past 30s grace from COALESCE(activated_at, started_at).
    let active_candidates: Vec<(Uuid, Uuid, String)> = sqlx::query(
        "SELECT id, chat_id, livekit_room \
         FROM calls \
         WHERE status = 'active' \
           AND COALESCE(activated_at, started_at) < now() - make_interval(secs => $1)",
    )
    .bind(CALL_ACTIVE_GRACE_SECS as f64)
    .fetch_all(&state.pool)
    .await?
    .into_iter()
    .filter_map(|row| {
        Some((
            row.try_get("id").ok()?,
            row.try_get("chat_id").ok()?,
            row.try_get("livekit_room").ok()?,
        ))
    })
    .collect();

    for (call_id, chat_id, livekit_room) in active_candidates {
        let live_identities = match state.livekit.list_participants(&livekit_room).await {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(
                    call_id = %call_id,
                    room = %livekit_room,
                    error = %err,
                    "reconciler skipping active call because LiveKit is unavailable"
                );
                continue;
            }
        };
        let live_set: HashSet<String> = live_identities.into_iter().collect();

        let mut tx = state.pool.begin().await?;
        let Some(row) = sqlx::query(
            "SELECT kind, status, COALESCE(activated_at, started_at) AS ref_time \
             FROM calls \
             WHERE id = $1 \
             FOR UPDATE",
        )
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            continue;
        };

        let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
        let status = parse_call_status(&row.try_get::<String, _>("status")?);
        let ref_time: DateTime<Utc> = row.try_get("ref_time")?;
        if status != CallStatus::Active
            || Utc::now().signed_duration_since(ref_time).num_seconds() < CALL_ACTIVE_GRACE_SECS
        {
            continue;
        }

        let participants = load_call_participants(&mut tx, call_id).await?;
        let mut changed = false;
        for p in &participants {
            if p.state == CallParticipantState::Joined && !live_set.contains(&p.user_id.to_string())
            {
                sqlx::query(
                    "UPDATE call_participants \
                     SET state = 'left', left_at = now() \
                     WHERE call_id = $1 AND user_id = $2 AND state = 'joined'",
                )
                .bind(call_id)
                .bind(p.user_id)
                .execute(&mut *tx)
                .await?;
                changed = true;
            }
        }

        let updated_participants = load_call_participants(&mut tx, call_id).await?;
        let remaining_joined = updated_participants
            .iter()
            .filter(|p| p.state == CallParticipantState::Joined)
            .count();

        if should_end_call(kind, CallStatus::Active, remaining_joined) {
            sqlx::query(
                "UPDATE calls \
                 SET status = 'ended', ended_at = now(), end_reason = 'reconciler_empty' \
                 WHERE id = $1 AND status = 'active'",
            )
            .bind(call_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

            if let Err(err) = state.livekit.delete_room(&livekit_room).await {
                tracing::warn!(room = %livekit_room, error = %err, "livekit delete_room failed on reconciler end");
            }
            state
                .events
                .publish_chat_event(
                    chat_id,
                    ServerWsFrame::CallEnded {
                        call_id,
                        chat_id,
                        end_reason: Some("reconciler_empty".to_owned()),
                    },
                )
                .await;
            report.ended_active = report.ended_active.saturating_add(1);
        } else if changed {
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
            report.updated_active = report.updated_active.saturating_add(1);
        }
    }

    Ok(report)
}

/// Spawns the background call reconciler (runs immediately on startup + every 30 seconds).
pub fn spawn_call_reconciler(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CALL_RECONCILE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match reconcile_calls_once(&state).await {
                Ok(rep) => {
                    if rep.timed_out_ringing > 0 || rep.ended_active > 0 || rep.updated_active > 0 {
                        tracing::info!(?rep, "call reconciler pass completed");
                    }
                }
                Err(err) => {
                    tracing::warn!(error = ?err, "call reconciler pass failed");
                }
            }
        }
    })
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
}
