//! Public health/info routes, authentication lifecycle, and profile/user endpoints.

use std::collections::HashSet;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use rudis_proto::{
    AuthResponse, AuthTokensDto, DependencyStatus, ErrorCode, GuestLoginRequest, HealthResponse,
    LoginRequest, PROTO_VERSION, ReadyResponse, RefreshRequest, RegisterRequest, ServerInfoDto,
    ServerWsFrame, UpdateProfileRequest, UpgradeGuestRequest, UserDto, UserKind, UserSummaryDto,
    canonicalize_invite_code, canonicalize_username, validate_device_label, validate_display_name,
    validate_password,
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{
    ACCESS_TOKEN_TTL_SECS, ApiJson, AppError, AuthUser, ClientIp, REFRESH_GRACE_SECS,
    REFRESH_TOKEN_TTL_DAYS, generate_refresh_token, hash_password, issue_access_token,
    verify_password,
};
use crate::config::{constant_time_eq, sha256_bytes};

/// `GET /healthz` — liveness probe.
pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_owned(),
    })
}

/// `GET /readyz` — readiness probe checking Postgres (hard fail 503) and LiveKit (soft degraded).
pub async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<ReadyResponse>) {
    let pg_ok = sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&state.pool)
        .await
        .is_ok();
    if !pg_ok {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReadyResponse {
                postgres: DependencyStatus::Degraded,
                livekit: DependencyStatus::Degraded,
            }),
        );
    }

    let livekit = if state.livekit.is_healthy().await {
        DependencyStatus::Ok
    } else {
        DependencyStatus::Degraded
    };

    (
        StatusCode::OK,
        Json(ReadyResponse {
            postgres: DependencyStatus::Ok,
            livekit,
        }),
    )
}

/// `GET /api/v1/server/info` — public server capabilities and limits.
pub async fn server_info(State(state): State<AppState>) -> Result<Json<ServerInfoDto>, AppError> {
    let row = sqlx::query(
        "SELECT require_invite_code, allow_guest_join, max_attachment_bytes \
         FROM server_settings WHERE id = 1",
    )
    .fetch_one(&state.pool)
    .await?;

    Ok(Json(ServerInfoDto {
        server_name: state.config.server_name.clone(),
        require_invite_code: row.try_get("require_invite_code")?,
        allow_guest_join: row.try_get("allow_guest_join")?,
        max_attachment_bytes: row.try_get("max_attachment_bytes")?,
        proto_version: PROTO_VERSION,
    }))
}

/// `POST /api/v1/auth/register` — registers a new account and opens a session.
pub async fn register(
    State(state): State<AppState>,
    ClientIp(client_ip): ClientIp,
    ApiJson(req): ApiJson<RegisterRequest>,
) -> Result<(StatusCode, Json<AuthResponse>), AppError> {
    state.rate_limiter.check_auth_ip(client_ip)?;

    let username = canonicalize_username(&req.username)?;
    let display_name = validate_display_name(&req.display_name)?;
    let device_label = validate_device_label(&req.device_label)?;
    validate_password(&req.password)?;

    // Argon2id MUST execute in spawn_blocking BEFORE opening any DB transaction.
    let password_hash = hash_password(req.password).await?;

    let mut tx = state.pool.begin().await?;
    let settings = load_invite_settings(&mut tx).await?;
    if settings.require_invite_code {
        consume_invite_in_tx(
            &mut tx,
            req.invite_code.as_deref(),
            &settings.static_invite_code_hash,
        )
        .await?;
    }

    let user_id = Uuid::new_v4();
    let user_row = sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
         VALUES ($1, $2, $3, $4, 'registered', FALSE) \
         RETURNING id, username, display_name, kind, is_admin, disabled_at, created_at, \
                   last_seen_at, avatar_hash",
    )
    .bind(user_id)
    .bind(&username)
    .bind(&display_name)
    .bind(&password_hash)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_username_conflict)?;

    let user = row_to_user_dto(&user_row)?;
    let (session_id, refresh_token) = create_session_in_tx(&mut tx, user.id, &device_label).await?;
    tx.commit().await?;

    let access_token = issue_access_token(&state.keys, user.id, session_id, 1)?;
    Ok((
        StatusCode::CREATED,
        Json(AuthResponse {
            user,
            tokens: AuthTokensDto {
                access_token,
                refresh_token,
                expires_in_secs: ACCESS_TOKEN_TTL_SECS,
                session_id,
            },
        }),
    ))
}

/// `POST /api/v1/auth/guest` — creates a new guest user and opens a session.
pub async fn guest_login(
    State(state): State<AppState>,
    ClientIp(client_ip): ClientIp,
    ApiJson(req): ApiJson<GuestLoginRequest>,
) -> Result<(StatusCode, Json<AuthResponse>), AppError> {
    state.rate_limiter.check_auth_ip(client_ip)?;

    let display_name = validate_display_name(&req.display_name)?;
    let device_label = validate_device_label(&req.device_label)?;

    let mut tx = state.pool.begin().await?;
    let settings = load_invite_settings(&mut tx).await?;
    if !settings.allow_guest_join {
        return Err(AppError::new(
            ErrorCode::GuestDisabled,
            "guest access is disabled on this server",
        ));
    }
    if settings.require_invite_code {
        consume_invite_in_tx(
            &mut tx,
            req.invite_code.as_deref(),
            &settings.static_invite_code_hash,
        )
        .await?;
    }

    let user_id = Uuid::new_v4();
    let user_row = sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
         VALUES ($1, NULL, $2, NULL, 'guest', FALSE) \
         RETURNING id, username, display_name, kind, is_admin, disabled_at, created_at, \
                   last_seen_at, avatar_hash",
    )
    .bind(user_id)
    .bind(&display_name)
    .fetch_one(&mut *tx)
    .await?;

    let user = row_to_user_dto(&user_row)?;
    let (session_id, refresh_token) = create_session_in_tx(&mut tx, user.id, &device_label).await?;
    tx.commit().await?;

    let access_token = issue_access_token(&state.keys, user.id, session_id, 1)?;
    Ok((
        StatusCode::CREATED,
        Json(AuthResponse {
            user,
            tokens: AuthTokensDto {
                access_token,
                refresh_token,
                expires_in_secs: ACCESS_TOKEN_TTL_SECS,
                session_id,
            },
        }),
    ))
}

/// `POST /api/v1/auth/login` — authenticates a registered user by username + password.
pub async fn login(
    State(state): State<AppState>,
    ClientIp(client_ip): ClientIp,
    ApiJson(req): ApiJson<LoginRequest>,
) -> Result<Json<AuthResponse>, AppError> {
    state.rate_limiter.check_auth_ip(client_ip)?;

    let device_label = validate_device_label(&req.device_label)?;
    let Ok(username) = canonicalize_username(&req.username) else {
        return Err(AppError::new(
            ErrorCode::InvalidCredentials,
            "invalid username or password",
        ));
    };

    let row = sqlx::query(
        "SELECT id, username, display_name, password_hash, kind, is_admin, \
                disabled_at, created_at, last_seen_at, avatar_hash \
         FROM users \
         WHERE lower(username) = $1 AND deleted_at IS NULL AND kind = 'registered'",
    )
    .bind(&username)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| {
        AppError::new(
            ErrorCode::InvalidCredentials,
            "invalid username or password",
        )
    })?;

    let disabled_at: Option<DateTime<Utc>> = row.try_get("disabled_at")?;
    if disabled_at.is_some() {
        return Err(AppError::new(
            ErrorCode::UserDisabled,
            "account is disabled",
        ));
    }

    let password_hash: String = row
        .try_get::<Option<String>, _>("password_hash")?
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::InvalidCredentials,
                "invalid username or password",
            )
        })?;

    // Argon2id verification runs in spawn_blocking outside any DB transaction.
    let valid = verify_password(req.password, password_hash).await?;
    if !valid {
        return Err(AppError::new(
            ErrorCode::InvalidCredentials,
            "invalid username or password",
        ));
    }

    let user = row_to_user_dto(&row)?;
    let mut tx = state.pool.begin().await?;
    let status_row =
        sqlx::query("SELECT disabled_at, deleted_at FROM users WHERE id = $1 FOR SHARE")
            .bind(user.id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::InvalidCredentials,
                    "invalid username or password",
                )
            })?;

    let deleted_at: Option<DateTime<Utc>> = status_row.try_get("deleted_at")?;
    if deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::InvalidCredentials,
            "invalid username or password",
        ));
    }
    let disabled_at: Option<DateTime<Utc>> = status_row.try_get("disabled_at")?;
    if disabled_at.is_some() {
        return Err(AppError::new(
            ErrorCode::UserDisabled,
            "account is disabled",
        ));
    }

    let (session_id, refresh_token) = create_session_in_tx(&mut tx, user.id, &device_label).await?;
    tx.commit().await?;

    let access_token = issue_access_token(&state.keys, user.id, session_id, 1)?;
    Ok(Json(AuthResponse {
        user,
        tokens: AuthTokensDto {
            access_token,
            refresh_token,
            expires_in_secs: ACCESS_TOKEN_TTL_SECS,
            session_id,
        },
    }))
}

/// `POST /api/v1/auth/refresh` — rotates refresh token with 30-second grace window.
pub async fn refresh(
    State(state): State<AppState>,
    ClientIp(client_ip): ClientIp,
    ApiJson(req): ApiJson<RefreshRequest>,
) -> Result<Json<AuthTokensDto>, AppError> {
    state.rate_limiter.check_auth_ip(client_ip)?;

    if req.refresh_token.trim().is_empty() {
        return Err(AppError::new(
            ErrorCode::Unauthorized,
            "invalid refresh token",
        ));
    }
    let token_hash = sha256_bytes(&req.refresh_token);

    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT s.id, s.user_id, s.refresh_token_hash, s.prev_refresh_token_hash, \
                s.rotated_at, s.token_gen, s.new_token_used, s.revoked_at, s.expires_at, \
                u.disabled_at, u.deleted_at \
         FROM sessions s \
         JOIN users u ON u.id = s.user_id \
         WHERE s.refresh_token_hash = $1 OR s.prev_refresh_token_hash = $1 \
         FOR UPDATE OF s",
    )
    .bind(token_hash.as_slice())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "invalid refresh token"))?;

    let session_id: Uuid = row.try_get("id")?;
    let user_id: Uuid = row.try_get("user_id")?;
    let db_refresh_hash: Vec<u8> = row.try_get("refresh_token_hash")?;
    let rotated_at: Option<DateTime<Utc>> = row.try_get("rotated_at")?;
    let token_gen: i64 = row.try_get("token_gen")?;
    let new_token_used: bool = row.try_get("new_token_used")?;
    let revoked_at: Option<DateTime<Utc>> = row.try_get("revoked_at")?;
    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    let disabled_at: Option<DateTime<Utc>> = row.try_get("disabled_at")?;
    let deleted_at: Option<DateTime<Utc>> = row.try_get("deleted_at")?;

    let now = Utc::now();
    if revoked_at.is_some() {
        state.sessions.mark_revoked(&[session_id]);
        return Err(AppError::new(
            ErrorCode::SessionRevoked,
            "session has been revoked",
        ));
    }
    if expires_at <= now || disabled_at.is_some() || deleted_at.is_some() {
        return Err(AppError::new(
            ErrorCode::Unauthorized,
            "session is expired or account is inactive",
        ));
    }

    let new_refresh_token = generate_refresh_token();
    let new_refresh_hash = sha256_bytes(&new_refresh_token);
    let new_gen = token_gen.saturating_add(1);
    let new_expires_at = now + Duration::days(REFRESH_TOKEN_TTL_DAYS);

    if constant_time_eq(&db_refresh_hash, &token_hash) {
        // Primary rotation: shift current hash into prev_refresh_token_hash and reset grace state.
        sqlx::query(
            "UPDATE sessions \
             SET prev_refresh_token_hash = refresh_token_hash, \
                 refresh_token_hash = $2, \
                 rotated_at = now(), \
                 token_gen = $3, \
                 new_token_used = FALSE, \
                 last_used_at = now(), \
                 expires_at = $4 \
             WHERE id = $1",
        )
        .bind(session_id)
        .bind(new_refresh_hash.as_slice())
        .bind(new_gen)
        .bind(new_expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let access_token = issue_access_token(&state.keys, user_id, session_id, new_gen)?;
        return Ok(Json(AuthTokensDto {
            access_token,
            refresh_token: new_refresh_token,
            expires_in_secs: ACCESS_TOKEN_TTL_SECS,
            session_id,
        }));
    }

    // Matched `prev_refresh_token_hash`: allow only within 30s grace window AND `!new_token_used`.
    let within_grace = rotated_at
        .is_some_and(|rot| now.signed_duration_since(rot) <= Duration::seconds(REFRESH_GRACE_SECS));

    if within_grace && !new_token_used {
        // Grace rotation: update ONLY refresh_token_hash & token_gen, preserving
        // prev_refresh_token_hash and rotated_at so a second drop still fits the 30s ceiling.
        sqlx::query(
            "UPDATE sessions \
             SET refresh_token_hash = $2, \
                 token_gen = $3, \
                 last_used_at = now(), \
                 expires_at = $4 \
             WHERE id = $1",
        )
        .bind(session_id)
        .bind(new_refresh_hash.as_slice())
        .bind(new_gen)
        .bind(new_expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let access_token = issue_access_token(&state.keys, user_id, session_id, new_gen)?;
        return Ok(Json(AuthTokensDto {
            access_token,
            refresh_token: new_refresh_token,
            expires_in_secs: ACCESS_TOKEN_TTL_SECS,
            session_id,
        }));
    }

    // Token reuse outside grace window or after new_token_used: revoke entire session.
    sqlx::query("UPDATE sessions SET revoked_at = now() WHERE id = $1")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    state.sessions.mark_revoked(&[session_id]);
    state
        .events
        .revoke_sessions(user_id, vec![session_id])
        .await;

    Err(AppError::new(
        ErrorCode::SessionRevoked,
        "refresh token reuse detected; session revoked",
    ))
}

/// `POST /api/v1/auth/logout` — revokes the current session.
pub async fn logout(State(state): State<AppState>, auth: AuthUser) -> Result<StatusCode, AppError> {
    sqlx::query("UPDATE sessions SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL")
        .bind(auth.session_id)
        .execute(&state.pool)
        .await?;

    state.sessions.mark_revoked(&[auth.session_id]);
    state
        .events
        .revoke_sessions(auth.user_id, vec![auth.session_id])
        .await;

    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/me` — returns the authenticated user's profile.
pub async fn get_me(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<UserDto>, AppError> {
    let row = sqlx::query(
        "SELECT id, username, display_name, kind, is_admin, disabled_at, created_at, \
                last_seen_at, avatar_hash \
         FROM users WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(auth.user_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "user not found"))?;

    Ok(Json(row_to_user_dto(&row)?))
}

/// `PATCH /api/v1/me` — updates the authenticated user's display name.
pub async fn patch_me(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiJson(req): ApiJson<UpdateProfileRequest>,
) -> Result<Json<UserDto>, AppError> {
    let display_name = validate_display_name(&req.display_name)?;
    let current_row = sqlx::query(
        "SELECT id, username, display_name, kind, is_admin, disabled_at, created_at, \
                last_seen_at, avatar_hash \
         FROM users WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(auth.user_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "user not found"))?;

    let current = row_to_user_dto(&current_row)?;
    if current.display_name == display_name {
        return Ok(Json(current));
    }

    let updated_row = sqlx::query(
        "UPDATE users SET display_name = $2 \
         WHERE id = $1 AND deleted_at IS NULL AND display_name IS DISTINCT FROM $2 \
         RETURNING id, username, display_name, kind, is_admin, disabled_at, created_at, \
                   last_seen_at, avatar_hash",
    )
    .bind(auth.user_id)
    .bind(&display_name)
    .fetch_optional(&state.pool)
    .await?;

    let Some(row) = updated_row else {
        let latest_row = sqlx::query(
            "SELECT id, username, display_name, kind, is_admin, disabled_at, created_at, \
                    last_seen_at, avatar_hash \
             FROM users WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(auth.user_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "user not found"))?;
        return Ok(Json(row_to_user_dto(&latest_row)?));
    };

    let user = row_to_user_dto(&row)?;
    broadcast_user_updated(&state, &user).await;
    Ok(Json(user))
}

/// `POST /api/v1/me/upgrade` — upgrades an authenticated guest account to a registered user.
pub async fn upgrade_me(
    State(state): State<AppState>,
    ClientIp(client_ip): ClientIp,
    auth: AuthUser,
    ApiJson(req): ApiJson<UpgradeGuestRequest>,
) -> Result<Json<UserDto>, AppError> {
    state.rate_limiter.check_auth_ip(client_ip)?;

    let username = canonicalize_username(&req.username)?;
    validate_password(&req.password)?;
    let new_display_name = match req.display_name {
        Some(ref raw) => Some(validate_display_name(raw)?),
        None => None,
    };

    // Fast pre-check BEFORE Argon2id to avoid CPU DoS from already-registered or disabled accounts.
    let precheck =
        sqlx::query("SELECT kind, disabled_at FROM users WHERE id = $1 AND deleted_at IS NULL")
            .bind(auth.user_id)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "user not found"))?;

    let pre_disabled_at: Option<DateTime<Utc>> = precheck.try_get("disabled_at")?;
    if pre_disabled_at.is_some() {
        return Err(AppError::new(
            ErrorCode::UserDisabled,
            "account is disabled",
        ));
    }

    let pre_kind: String = precheck.try_get("kind")?;
    if pre_kind != "guest" {
        return Err(AppError::new(
            ErrorCode::Conflict,
            "account is already registered",
        ));
    }

    // Argon2id MUST execute before opening DB transaction.
    let password_hash = hash_password(req.password).await?;

    let mut tx = state.pool.begin().await?;
    let existing = sqlx::query(
        "SELECT kind, display_name, disabled_at \
         FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(auth.user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "user not found"))?;

    let session_active: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sessions \
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL AND expires_at > now() \
         FOR UPDATE",
    )
    .bind(auth.session_id)
    .bind(auth.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if session_active.is_none() {
        return Err(AppError::new(
            ErrorCode::Unauthorized,
            "session revoked or expired",
        ));
    }

    let disabled_at: Option<DateTime<Utc>> = existing.try_get("disabled_at")?;
    if disabled_at.is_some() {
        return Err(AppError::new(
            ErrorCode::UserDisabled,
            "account is disabled",
        ));
    }

    let kind: String = existing.try_get("kind")?;
    if kind != "guest" {
        return Err(AppError::new(
            ErrorCode::Conflict,
            "account is already registered",
        ));
    }

    let final_display_name = match new_display_name {
        Some(name) => name,
        None => existing.try_get("display_name")?,
    };

    let updated = sqlx::query(
        "UPDATE users \
         SET kind = 'registered', username = $2, password_hash = $3, display_name = $4 \
         WHERE id = $1 \
         RETURNING id, username, display_name, kind, is_admin, disabled_at, created_at, \
                   last_seen_at, avatar_hash",
    )
    .bind(auth.user_id)
    .bind(&username)
    .bind(&password_hash)
    .bind(&final_display_name)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_username_conflict)?;

    let user = row_to_user_dto(&updated)?;
    tx.commit().await?;

    broadcast_user_updated(&state, &user).await;
    Ok(Json(user))
}

pub(crate) async fn broadcast_user_updated(state: &AppState, user: &UserDto) {
    let online = state.events.online_user_ids().await.contains(&user.id);
    state
        .events
        .publish_global(ServerWsFrame::UserUpdated {
            user: UserSummaryDto {
                id: user.id,
                username: user.username.clone(),
                display_name: user.display_name.clone(),
                kind: user.kind,
                online,
                last_seen_at: user.last_seen_at,
                avatar_hash: user.avatar_hash.clone(),
            },
        })
        .await;
}

/// `GET /api/v1/users` — returns minimal active user summaries for directory/DM picking.
pub async fn list_users(
    State(state): State<AppState>,
    _auth: AuthUser,
) -> Result<Json<Vec<UserSummaryDto>>, AppError> {
    let rows = sqlx::query(
        "SELECT id, username, display_name, kind, last_seen_at, avatar_hash \
         FROM users \
         WHERE disabled_at IS NULL AND deleted_at IS NULL \
         ORDER BY display_name ASC, id ASC",
    )
    .fetch_all(&state.pool)
    .await?;

    let online_set: HashSet<Uuid> = state.events.online_user_ids().await.into_iter().collect();

    let mut users = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let kind_str: String = row.try_get("kind")?;
        users.push(UserSummaryDto {
            id,
            username: row.try_get("username")?,
            display_name: row.try_get("display_name")?,
            kind: parse_user_kind(&kind_str)?,
            online: online_set.contains(&id),
            last_seen_at: row.try_get("last_seen_at")?,
            avatar_hash: row.try_get("avatar_hash")?,
        });
    }

    Ok(Json(users))
}

struct InviteSettingsRow {
    require_invite_code: bool,
    allow_guest_join: bool,
    static_invite_code_hash: Vec<u8>,
}

async fn load_invite_settings(conn: &mut PgConnection) -> Result<InviteSettingsRow, AppError> {
    let row = sqlx::query(
        "SELECT require_invite_code, allow_guest_join, static_invite_code_hash \
         FROM server_settings WHERE id = 1 FOR SHARE",
    )
    .fetch_one(conn)
    .await?;

    Ok(InviteSettingsRow {
        require_invite_code: row.try_get("require_invite_code")?,
        allow_guest_join: row.try_get("allow_guest_join")?,
        static_invite_code_hash: row.try_get("static_invite_code_hash")?,
    })
}

async fn consume_invite_in_tx(
    conn: &mut PgConnection,
    raw_code: Option<&str>,
    static_invite_hash: &[u8],
) -> Result<(), AppError> {
    let Some(raw) = raw_code.filter(|s| !s.trim().is_empty()) else {
        return Err(AppError::new(
            ErrorCode::InviteRequired,
            "an invite code is required to join this server",
        ));
    };

    let Ok(canonical) = canonicalize_invite_code(raw) else {
        return Err(AppError::new(
            ErrorCode::InviteInvalid,
            "invalid or expired invite code",
        ));
    };
    let hash = sha256_bytes(&canonical);

    if constant_time_eq(&hash, static_invite_hash) {
        return Ok(());
    }

    let consumed: Option<Uuid> = sqlx::query_scalar(
        "UPDATE invites \
         SET uses_count = uses_count + 1 \
         WHERE code_hash = $1 \
           AND revoked_at IS NULL \
           AND (expires_at IS NULL OR expires_at > now()) \
           AND (max_uses IS NULL OR uses_count < max_uses) \
         RETURNING id",
    )
    .bind(hash.as_slice())
    .fetch_optional(conn)
    .await?;

    if consumed.is_some() {
        Ok(())
    } else {
        Err(AppError::new(
            ErrorCode::InviteInvalid,
            "invalid or expired invite code",
        ))
    }
}

async fn create_session_in_tx(
    conn: &mut PgConnection,
    user_id: Uuid,
    device_label: &str,
) -> Result<(Uuid, String), AppError> {
    let session_id = Uuid::new_v4();
    let refresh_token = generate_refresh_token();
    let refresh_hash = sha256_bytes(&refresh_token);
    let expires_at = Utc::now() + Duration::days(REFRESH_TOKEN_TTL_DAYS);

    sqlx::query(
        "INSERT INTO sessions (id, user_id, device_label, refresh_token_hash, expires_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(session_id)
    .bind(user_id)
    .bind(device_label)
    .bind(refresh_hash.as_slice())
    .bind(expires_at)
    .execute(conn)
    .await?;

    Ok((session_id, refresh_token))
}

fn map_username_conflict(err: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(db_err) = &err
        && db_err.code().as_deref() == Some("23505")
    {
        return AppError::new(ErrorCode::UsernameTaken, "username is already taken");
    }
    AppError::from(err)
}

pub(crate) fn row_to_user_dto(row: &sqlx::postgres::PgRow) -> Result<UserDto, AppError> {
    let kind_str: String = row.try_get("kind")?;
    Ok(UserDto {
        id: row.try_get("id")?,
        username: row.try_get("username")?,
        display_name: row.try_get("display_name")?,
        kind: parse_user_kind(&kind_str)?,
        is_admin: row.try_get("is_admin")?,
        disabled_at: row.try_get("disabled_at")?,
        created_at: row.try_get("created_at")?,
        last_seen_at: row.try_get("last_seen_at")?,
        avatar_hash: row.try_get("avatar_hash")?,
    })
}

pub(crate) fn parse_user_kind(raw: &str) -> Result<UserKind, AppError> {
    match raw {
        "registered" => Ok(UserKind::Registered),
        "guest" => Ok(UserKind::Guest),
        _ => Err(AppError::new(
            ErrorCode::InternalError,
            "corrupted user kind in database",
        )),
    }
}
