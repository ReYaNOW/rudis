//! Authentication primitives: Argon2id passwords, HS256 JWTs, `AuthUser` extractor,
//! session caches, and bounded LRU/TTL per-IP & per-user rate limiting.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use argon2::password_hash::SaltString;
use argon2::password_hash::rand_core::OsRng as ArgonOsRng;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, FromRequest, FromRequestParts, Request};
use axum::http::header::{AUTHORIZATION, HeaderName};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::RngCore;
use rand::rngs::OsRng;
use rudis_proto::{ApiError, ErrorCode, MAX_PASSWORD_BYTES, ValidationError, validate_password};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::AppState;
use crate::config::{CryptoKeys, IpCidr};

/// Access JWT lifetime (15 minutes).
pub const ACCESS_TOKEN_TTL_SECS: u64 = 15 * 60;
/// Refresh token lifetime (30 days).
pub const REFRESH_TOKEN_TTL_DAYS: i64 = 30;
/// Grace window for reusing `prev_refresh_token_hash` before `new_token_used` (30 seconds).
pub const REFRESH_GRACE_SECS: i64 = 30;

/// Maximum number of tracked entries per rate-limiter map.
pub const RATE_LIMIT_MAX_ENTRIES: usize = 10_000;
/// Per-IP rate limit for auth mutation endpoints (requests per minute).
pub const AUTH_MUTATION_RPM: u32 = 10;
/// Per-IP rate limit for `GET /api/v1/updates/manifest` (requests per minute).
pub const UPDATE_MANIFEST_RPM: u32 = 60;
/// Per-IP rate limit for `GET /api/v1/updates/artifacts/{filename}` (requests per minute).
pub const UPDATE_ARTIFACT_RPM: u32 = 20;
/// Per-user rate limit for `POST /api/v1/ws-ticket` (requests per minute).
pub const WS_TICKET_RPM: u32 = 30;
/// Per-user rate limit for `POST /api/v1/chats/{id}/attachments` (requests per minute).
pub const ATTACHMENT_UPLOAD_RPM: u32 = 20;
/// Per-user rate limit for GIF catalog endpoints (`trending`, `search`) (requests per minute).
pub const GIF_CATALOG_RPM: u32 = 60;
/// Per-user rate limit for `GET /api/v1/gifs/proxy` (requests per minute).
pub const GIF_PROXY_RPM: u32 = 120;
/// Per-user rate limit for `POST /api/v1/telemetry` (requests per minute).
pub const TELEMETRY_INGEST_RPM: u32 = 20;
/// Per-user rate limit for `POST /api/v1/diagnostics/report` (requests per minute).
pub const DIAGNOSTIC_REPORT_RPM: u32 = 6;
/// Per-user rate limit for `GET /api/v1/network/probe` (requests per minute).
pub const NETWORK_PROBE_RPM: u32 = 10;
/// Per-`(actor, target)` rate limit for `POST /api/v1/calls/{call_id}/participants/{user_id}/audio-control`
/// (requests per second).
pub const REMOTE_AUDIO_CONTROL_RPS: u32 = 4;

const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const REMOTE_AUDIO_CONTROL_WINDOW: Duration = Duration::from_secs(1);
const RATE_LIMIT_ENTRY_TTL: Duration = Duration::from_secs(5 * 60);
const SESSION_CACHE_MAX_ENTRIES: usize = 50_000;

static X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

/// Uniform HTTP error wrapper converting [`ApiError`] into an Axum JSON response.
#[derive(Debug)]
pub struct AppError(pub ApiError);

impl AppError {
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self(ApiError::new(code, message))
    }
}

impl From<ApiError> for AppError {
    fn from(value: ApiError) -> Self {
        Self(value)
    }
}

impl From<ValidationError> for AppError {
    fn from(err: ValidationError) -> Self {
        Self(ApiError::new(ErrorCode::ValidationError, err.to_string()))
    }
}

impl From<sqlx::Error> for AppError {
    fn from(err: sqlx::Error) -> Self {
        match &err {
            sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
            | sqlx::Error::Io(_)
            | sqlx::Error::Tls(_) => {
                tracing::error!(error = %err, "database unavailable");
                Self(ApiError::new(
                    ErrorCode::ServiceUnavailable,
                    "database unavailable",
                ))
            }
            _ => {
                tracing::error!(error = %err, "unexpected database error");
                Self(ApiError::new(
                    ErrorCode::InternalError,
                    "internal server error",
                ))
            }
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.0)).into_response()
    }
}

/// JSON body extractor that converts Axum deserialization and body-limit errors
/// into the uniform [`ApiError`] JSON envelope.
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(val)) => Ok(Self(val)),
            Err(JsonRejection::BytesRejection(rejection))
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE =>
            {
                Err(AppError::new(
                    ErrorCode::PayloadTooLarge,
                    "request body exceeds limit",
                ))
            }
            Err(err) => Err(AppError::new(
                ErrorCode::BadRequest,
                format!("invalid JSON payload: {err}"),
            )),
        }
    }
}

/// JWT claims embedded in HS256 access tokens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessClaims {
    pub sub: Uuid,
    pub sid: Uuid,
    #[serde(rename = "gen")]
    pub token_gen: i64,
    pub iat: i64,
    pub exp: i64,
}

/// Signs an HS256 access JWT with a 15-minute TTL.
pub fn issue_access_token(
    keys: &CryptoKeys,
    user_id: Uuid,
    session_id: Uuid,
    token_gen: i64,
) -> Result<String, AppError> {
    let now = Utc::now().timestamp();
    let claims = AccessClaims {
        sub: user_id,
        sid: session_id,
        token_gen,
        iat: now,
        exp: now.saturating_add(i64::try_from(ACCESS_TOKEN_TTL_SECS).unwrap_or(900)),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(keys.jwt_hs256_key()),
    )
    .map_err(|err| {
        tracing::error!(error = %err, "failed to sign access JWT");
        AppError::new(ErrorCode::InternalError, "failed to issue access token")
    })
}

/// Verifies an HS256 access JWT with zero expiration leeway.
pub fn verify_access_token(keys: &CryptoKeys, token: &str) -> Result<AccessClaims, AppError> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    validation.validate_exp = true;
    decode::<AccessClaims>(
        token,
        &DecodingKey::from_secret(keys.jwt_hs256_key()),
        &validation,
    )
    .map(|data| data.claims)
    .map_err(|_| AppError::new(ErrorCode::Unauthorized, "invalid or expired access token"))
}

/// Generates a 256-bit cryptographically random URL-safe base64 refresh token.
#[must_use]
pub fn generate_refresh_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Validates password byte length (`8..=128` UTF-8 bytes) and hashes with Argon2id
/// inside `tokio::task::spawn_blocking`. Always call BEFORE opening a DB transaction.
pub async fn hash_password(password: String) -> Result<String, AppError> {
    validate_password(&password)?;
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::generate(&mut ArgonOsRng);
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|_| AppError::new(ErrorCode::InternalError, "password hashing failed"))
    })
    .await
    .map_err(|_| AppError::new(ErrorCode::InternalError, "password hashing task failed"))?
}

/// Verifies a plaintext password against a PHC Argon2id hash in `spawn_blocking`.
/// Rejects overly long passwords (>128 bytes) immediately without hashing.
pub async fn verify_password(password: String, password_hash: String) -> Result<bool, AppError> {
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    tokio::task::spawn_blocking(move || {
        let Ok(parsed) = PasswordHash::new(&password_hash) else {
            return false;
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
    .await
    .map_err(|_| {
        AppError::new(
            ErrorCode::InternalError,
            "password verification task failed",
        )
    })
}

/// In-memory caches for revoked sessions and already-confirmed `(session_id, token_gen)` pairs.
#[derive(Debug, Default)]
pub struct SessionCache {
    revoked: RwLock<HashMap<Uuid, Instant>>,
    used_gen: RwLock<HashMap<Uuid, i64>>,
}

impl SessionCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `session_id` is known to be revoked.
    #[must_use]
    pub fn is_revoked(&self, session_id: Uuid) -> bool {
        self.revoked
            .read()
            .ok()
            .is_some_and(|map| map.contains_key(&session_id))
    }

    /// Marks one or more sessions as revoked in memory.
    pub fn mark_revoked(&self, session_ids: &[Uuid]) {
        if session_ids.is_empty() {
            return;
        }
        if let Ok(mut map) = self.revoked.write() {
            if map.len() >= SESSION_CACHE_MAX_ENTRIES {
                let cutoff = Instant::now()
                    .checked_sub(Duration::from_secs(ACCESS_TOKEN_TTL_SECS))
                    .unwrap_or_else(Instant::now);
                map.retain(|_, ts| *ts >= cutoff);
                if map.len() >= SESSION_CACHE_MAX_ENTRIES {
                    map.clear();
                }
            }
            let now = Instant::now();
            for &sid in session_ids {
                map.insert(sid, now);
            }
        }
        if let Ok(mut used) = self.used_gen.write() {
            for sid in session_ids {
                used.remove(sid);
            }
        }
    }

    /// Returns `true` if `(session_id, token_gen)` was already marked `new_token_used = TRUE`.
    #[must_use]
    pub fn is_gen_marked_used(&self, session_id: Uuid, token_gen: i64) -> bool {
        self.used_gen
            .read()
            .ok()
            .is_some_and(|map| map.get(&session_id).copied() == Some(token_gen))
    }

    /// Records that `(session_id, token_gen)` has been marked `new_token_used = TRUE` in Postgres.
    pub fn mark_gen_used(&self, session_id: Uuid, token_gen: i64) {
        if let Ok(mut map) = self.used_gen.write() {
            if map.len() >= SESSION_CACHE_MAX_ENTRIES && !map.contains_key(&session_id) {
                map.clear();
            }
            map.insert(session_id, token_gen);
        }
    }
}

/// Authenticated user context extracted from `Authorization: Bearer <access_jwt>`.
#[derive(Clone, Debug)]
pub struct AuthUser {
    pub user_id: Uuid,
    pub session_id: Uuid,
    pub is_admin: bool,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let auth_header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                AppError::new(ErrorCode::Unauthorized, "missing Authorization header")
            })?;

        let token = auth_header
            .strip_prefix("Bearer ")
            .or_else(|| auth_header.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::new(ErrorCode::Unauthorized, "invalid Authorization header")
            })?;

        let claims = verify_access_token(&state.keys, token)?;

        if state.sessions.is_revoked(claims.sid) {
            return Err(AppError::new(
                ErrorCode::SessionRevoked,
                "session has been revoked",
            ));
        }

        let row = sqlx::query(
            "SELECT s.token_gen, s.new_token_used, s.revoked_at, s.expires_at, \
                    u.is_admin, u.disabled_at, u.deleted_at \
             FROM sessions s \
             JOIN users u ON u.id = s.user_id \
             WHERE s.id = $1 AND s.user_id = $2",
        )
        .bind(claims.sid)
        .bind(claims.sub)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "session not found"))?;

        let revoked_at: Option<DateTime<Utc>> = row.try_get("revoked_at")?;
        if revoked_at.is_some() {
            state.sessions.mark_revoked(&[claims.sid]);
            return Err(AppError::new(
                ErrorCode::SessionRevoked,
                "session has been revoked",
            ));
        }

        let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
        if expires_at <= Utc::now() {
            return Err(AppError::new(ErrorCode::Unauthorized, "session expired"));
        }

        let disabled_at: Option<DateTime<Utc>> = row.try_get("disabled_at")?;
        let deleted_at: Option<DateTime<Utc>> = row.try_get("deleted_at")?;
        if disabled_at.is_some() || deleted_at.is_some() {
            state.sessions.mark_revoked(&[claims.sid]);
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "account is inactive",
            ));
        }

        let db_token_gen: i64 = row.try_get("token_gen")?;
        let db_new_token_used: bool = row.try_get("new_token_used")?;
        let is_admin: bool = row.try_get("is_admin")?;

        // Only mark `new_token_used = TRUE` when the caller presents the CURRENT `token_gen`.
        // An in-flight request with an older `claims.token_gen < db_token_gen` must NOT close
        // the 30-second refresh grace window.
        if claims.token_gen == db_token_gen {
            if db_new_token_used {
                state.sessions.mark_gen_used(claims.sid, db_token_gen);
            } else if !state.sessions.is_gen_marked_used(claims.sid, db_token_gen) {
                sqlx::query(
                    "UPDATE sessions \
                     SET new_token_used = TRUE, last_used_at = now() \
                     WHERE id = $1 AND token_gen = $2 AND NOT new_token_used",
                )
                .bind(claims.sid)
                .bind(db_token_gen)
                .execute(&state.pool)
                .await?;
                state.sessions.mark_gen_used(claims.sid, db_token_gen);
            }
        }

        Ok(Self {
            user_id: claims.sub,
            session_id: claims.sid,
            is_admin,
        })
    }
}

/// Extractor enforcing `user.is_admin == true` (verified against Postgres on every request).
#[derive(Clone, Debug)]
pub struct AdminUser(pub AuthUser);

impl FromRequestParts<AppState> for AdminUser {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let auth = AuthUser::from_request_parts(parts, state).await?;
        if !auth.is_admin {
            return Err(AppError::new(
                ErrorCode::Forbidden,
                "administrator privileges required",
            ));
        }
        Ok(Self(auth))
    }
}

/// Extracts the effective client IP for rate-limiting.
///
/// `X-Forwarded-For` is trusted **only** when the direct peer IP belongs to
/// `trusted_proxy_cidrs`. Untrusted peers cannot spoof their IP via `X-Forwarded-For`.
#[must_use]
pub fn extract_client_ip(
    peer_ip: IpAddr,
    headers: &HeaderMap,
    trusted_proxy_cidrs: &[IpCidr],
) -> IpAddr {
    let is_trusted_proxy = trusted_proxy_cidrs.iter().any(|c| c.contains(peer_ip));
    if !is_trusted_proxy {
        return peer_ip;
    }

    let parsed: Vec<IpAddr> = headers
        .get_all(&X_FORWARDED_FOR)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|raw| raw.split(','))
        .filter_map(|part| part.trim().parse::<IpAddr>().ok())
        .collect();
    if parsed.is_empty() {
        return peer_ip;
    }

    // Walk right-to-left skipping intermediate trusted proxies.
    for &ip in parsed.iter().rev() {
        if !trusted_proxy_cidrs.iter().any(|c| c.contains(ip)) {
            return ip;
        }
    }
    parsed[0]
}

/// Extractor resolving the effective client IP from `ConnectInfo<SocketAddr>`
/// and `X-Forwarded-For` (trusted only when the direct peer matches `TRUSTED_PROXY_CIDRS`).
#[derive(Clone, Copy, Debug)]
pub struct ClientIp(pub IpAddr);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let peer_ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |ConnectInfo(addr)| {
                addr.ip()
            });
        Ok(Self(extract_client_ip(
            peer_ip,
            &parts.headers,
            &state.config.trusted_proxy_cidrs,
        )))
    }
}

/// Rate-limit scope for per-IP buckets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IpRateScope {
    Auth,
    UpdateManifest,
    UpdateArtifact,
}

/// Rate-limit scope for per-user buckets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UserRateScope {
    WsTicket,
    AttachmentUpload,
    GifCatalog,
    GifProxy,
    Telemetry,
    DiagnosticReport,
    NetworkProbe,
}

#[derive(Clone, Copy, Debug)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
    last_seen: Instant,
    access_seq: u64,
}

#[derive(Debug)]
struct BoundedBuckets<K> {
    max_entries: usize,
    seq: u64,
    map: HashMap<K, TokenBucket>,
}

impl<K: Eq + std::hash::Hash + Copy> BoundedBuckets<K> {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            seq: 0,
            map: HashMap::new(),
        }
    }

    fn allow(&mut self, key: K, capacity: u32, window: Duration, now: Instant) -> bool {
        let cap_f = f64::from(capacity);
        let refill_rate = cap_f / window.as_secs_f64();

        if !self.map.contains_key(&key) && self.map.len() >= self.max_entries {
            self.evict(now);
        }

        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;

        let bucket = self.map.entry(key).or_insert(TokenBucket {
            tokens: cap_f,
            last_refill: now,
            last_seen: now,
            access_seq: seq,
        });

        let elapsed = now
            .saturating_duration_since(bucket.last_refill)
            .as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * refill_rate).min(cap_f);
        bucket.last_refill = now;
        bucket.last_seen = now;
        bucket.access_seq = seq;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn evict(&mut self, now: Instant) {
        self.map
            .retain(|_, b| now.saturating_duration_since(b.last_seen) < RATE_LIMIT_ENTRY_TTL);
        if self.map.len() < self.max_entries {
            return;
        }
        if let Some((&lru_key, _)) = self.map.iter().min_by_key(|(_, b)| b.access_seq) {
            self.map.remove(&lru_key);
        }
    }
}

/// Bounded LRU/TTL per-IP and per-user token-bucket rate limiter.
#[derive(Debug)]
pub struct RateLimiter {
    ip_auth: Mutex<BoundedBuckets<IpAddr>>,
    ip_update_manifest: Mutex<BoundedBuckets<IpAddr>>,
    ip_update_artifact: Mutex<BoundedBuckets<IpAddr>>,
    user_buckets: Mutex<BoundedBuckets<(Uuid, UserRateScope)>>,
    remote_audio_control: Mutex<BoundedBuckets<(Uuid, Uuid)>>,
    auth_rpm: u32,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(RATE_LIMIT_MAX_ENTRIES, AUTH_MUTATION_RPM)
    }
}

impl RateLimiter {
    /// Creates a rate limiter with explicit capacity and auth-mutation RPM.
    #[must_use]
    pub fn new(max_entries: usize, auth_rpm: u32) -> Self {
        Self {
            ip_auth: Mutex::new(BoundedBuckets::new(max_entries)),
            ip_update_manifest: Mutex::new(BoundedBuckets::new(max_entries)),
            ip_update_artifact: Mutex::new(BoundedBuckets::new(max_entries)),
            user_buckets: Mutex::new(BoundedBuckets::new(max_entries)),
            remote_audio_control: Mutex::new(BoundedBuckets::new(max_entries)),
            auth_rpm,
        }
    }

    /// Checks and consumes 1 token for an auth mutation from `ip`.
    pub fn check_auth_ip(&self, ip: IpAddr) -> Result<(), AppError> {
        self.check_auth_ip_at(ip, Instant::now())
    }

    /// Checks and consumes 1 token for an auth mutation from `ip` at an explicit timestamp.
    pub fn check_auth_ip_at(&self, ip: IpAddr, now: Instant) -> Result<(), AppError> {
        let allowed = match self.ip_auth.lock() {
            Ok(mut guard) => guard.allow(ip, self.auth_rpm, RATE_LIMIT_WINDOW, now),
            Err(_) => false,
        };
        if allowed {
            Ok(())
        } else {
            Err(AppError::new(
                ErrorCode::RateLimited,
                "too many authentication requests; please retry shortly",
            ))
        }
    }

    /// Checks and consumes 1 token for a per-IP scoped endpoint.
    pub fn check_ip_scope(&self, ip: IpAddr, scope: IpRateScope) -> Result<(), AppError> {
        self.check_ip_scope_at(ip, scope, Instant::now())
    }

    /// Checks and consumes 1 token for a per-IP scoped endpoint at an explicit timestamp.
    pub fn check_ip_scope_at(
        &self,
        ip: IpAddr,
        scope: IpRateScope,
        now: Instant,
    ) -> Result<(), AppError> {
        match scope {
            IpRateScope::Auth => self.check_auth_ip_at(ip, now),
            IpRateScope::UpdateManifest => {
                let allowed = match self.ip_update_manifest.lock() {
                    Ok(mut guard) => guard.allow(ip, UPDATE_MANIFEST_RPM, RATE_LIMIT_WINDOW, now),
                    Err(_) => false,
                };
                if allowed {
                    Ok(())
                } else {
                    Err(AppError::new(
                        ErrorCode::RateLimited,
                        "too many update manifest requests; please retry shortly",
                    ))
                }
            }
            IpRateScope::UpdateArtifact => {
                let allowed = match self.ip_update_artifact.lock() {
                    Ok(mut guard) => guard.allow(ip, UPDATE_ARTIFACT_RPM, RATE_LIMIT_WINDOW, now),
                    Err(_) => false,
                };
                if allowed {
                    Ok(())
                } else {
                    Err(AppError::new(
                        ErrorCode::RateLimited,
                        "too many update artifact requests; please retry shortly",
                    ))
                }
            }
        }
    }

    /// Checks and consumes 1 token for a per-user scoped endpoint.
    pub fn check_user(&self, user_id: Uuid, scope: UserRateScope) -> Result<(), AppError> {
        let rpm = match scope {
            UserRateScope::WsTicket => WS_TICKET_RPM,
            UserRateScope::AttachmentUpload => ATTACHMENT_UPLOAD_RPM,
            UserRateScope::GifCatalog => GIF_CATALOG_RPM,
            UserRateScope::GifProxy => GIF_PROXY_RPM,
            UserRateScope::Telemetry => TELEMETRY_INGEST_RPM,
            UserRateScope::DiagnosticReport => DIAGNOSTIC_REPORT_RPM,
            UserRateScope::NetworkProbe => NETWORK_PROBE_RPM,
        };
        let allowed = match self.user_buckets.lock() {
            Ok(mut guard) => guard.allow((user_id, scope), rpm, RATE_LIMIT_WINDOW, Instant::now()),
            Err(_) => false,
        };
        if allowed {
            Ok(())
        } else {
            Err(AppError::new(
                ErrorCode::RateLimited,
                "rate limit exceeded; please retry shortly",
            ))
        }
    }

    /// Checks and consumes 1 token for remote audio control scoped to `(actor_user_id, target_user_id)`.
    pub fn check_remote_audio_control(
        &self,
        actor_user_id: Uuid,
        target_user_id: Uuid,
    ) -> Result<(), AppError> {
        self.check_remote_audio_control_at(actor_user_id, target_user_id, Instant::now())
    }

    /// Checks and consumes 1 token for remote audio control at an explicit timestamp.
    pub fn check_remote_audio_control_at(
        &self,
        actor_user_id: Uuid,
        target_user_id: Uuid,
        now: Instant,
    ) -> Result<(), AppError> {
        let allowed = match self.remote_audio_control.lock() {
            Ok(mut guard) => guard.allow(
                (actor_user_id, target_user_id),
                REMOTE_AUDIO_CONTROL_RPS,
                REMOTE_AUDIO_CONTROL_WINDOW,
                now,
            ),
            Err(_) => false,
        };
        if allowed {
            Ok(())
        } else {
            Err(AppError::new(
                ErrorCode::RateLimited,
                "too many remote audio control requests; please retry shortly",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_trusted_proxy_cidrs;

    #[test]
    fn jwt_roundtrip_and_expiry_rejection() {
        let keys = CryptoKeys::derive(&[0x11u8; 32]).unwrap();
        let uid = Uuid::new_v4();
        let sid = Uuid::new_v4();

        let token = issue_access_token(&keys, uid, sid, 3).unwrap();
        let claims = verify_access_token(&keys, &token).unwrap();
        assert_eq!(claims.sub, uid);
        assert_eq!(claims.sid, sid);
        assert_eq!(claims.token_gen, 3);

        // Tampered / wrong key must fail.
        let other = CryptoKeys::derive(&[0x22u8; 32]).unwrap();
        assert!(verify_access_token(&other, &token).is_err());

        // Expired token must fail immediately (leeway == 0).
        let expired_claims = AccessClaims {
            sub: uid,
            sid,
            token_gen: 1,
            iat: Utc::now().timestamp() - 100,
            exp: Utc::now().timestamp() - 5,
        };
        let expired = encode(
            &Header::new(Algorithm::HS256),
            &expired_claims,
            &EncodingKey::from_secret(keys.jwt_hs256_key()),
        )
        .unwrap();
        assert!(verify_access_token(&keys, &expired).is_err());
    }

    #[test]
    fn rate_limiter_enforces_rpm_refills_and_bounds_lru_size() {
        let limiter = RateLimiter::new(3, 2);
        let t0 = Instant::now();
        let ip1: IpAddr = "203.0.113.1".parse().unwrap();
        let ip2: IpAddr = "203.0.113.2".parse().unwrap();
        let ip3: IpAddr = "203.0.113.3".parse().unwrap();
        let ip4: IpAddr = "203.0.113.4".parse().unwrap();

        assert!(limiter.check_auth_ip_at(ip1, t0).is_ok());
        assert!(limiter.check_auth_ip_at(ip1, t0).is_ok());
        assert!(limiter.check_auth_ip_at(ip1, t0).is_err());

        // Refills after 30s (rate = 2 / 60s -> +1 token).
        let t1 = t0 + Duration::from_secs(30);
        assert!(limiter.check_auth_ip_at(ip1, t1).is_ok());
        assert!(limiter.check_auth_ip_at(ip1, t1).is_err());

        // Bounded map evicts LRU when exceeding max_entries (3).
        assert!(limiter.check_auth_ip_at(ip2, t1).is_ok());
        assert!(limiter.check_auth_ip_at(ip3, t1).is_ok());
        assert!(limiter.check_auth_ip_at(ip4, t1).is_ok());
        let len = limiter.ip_auth.lock().unwrap().map.len();
        assert!(len <= 3);
    }

    #[test]
    fn rate_limiter_enforces_remote_audio_control_per_actor_target_pair() {
        let limiter = RateLimiter::new(3, AUTH_MUTATION_RPM);
        let t0 = Instant::now();
        let actor_a = Uuid::new_v4();
        let actor_b = Uuid::new_v4();
        let target_1 = Uuid::new_v4();
        let target_2 = Uuid::new_v4();

        for _ in 0..REMOTE_AUDIO_CONTROL_RPS {
            assert!(
                limiter
                    .check_remote_audio_control_at(actor_a, target_1, t0)
                    .is_ok()
            );
        }
        let err = limiter
            .check_remote_audio_control_at(actor_a, target_1, t0)
            .unwrap_err();
        assert_eq!(err.0.code, ErrorCode::RateLimited);

        // Independent (actor, target) pairs must not be affected.
        assert!(
            limiter
                .check_remote_audio_control_at(actor_a, target_2, t0)
                .is_ok()
        );
        assert!(
            limiter
                .check_remote_audio_control_at(actor_b, target_1, t0)
                .is_ok()
        );

        // Refills within the 1-second window (4 req/s => +1 token after 250 ms).
        let t1 = t0 + Duration::from_millis(250);
        assert!(
            limiter
                .check_remote_audio_control_at(actor_a, target_1, t1)
                .is_ok()
        );
        assert!(
            limiter
                .check_remote_audio_control_at(actor_a, target_1, t1)
                .is_err()
        );

        // Bounded map evicts LRU when exceeding max_entries (3).
        assert!(
            limiter
                .check_remote_audio_control_at(actor_b, target_2, t1)
                .is_ok()
        );
        let len = limiter.remote_audio_control.lock().unwrap().map.len();
        assert!(len <= 3);
    }

    #[test]
    fn rate_limiter_fails_closed_on_poisoned_mutex() {
        fn poison_mutex<T>(mutex: &Mutex<T>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = mutex.lock().unwrap();
                panic!("intentional mutex poison");
            }));
            assert!(mutex.is_poisoned());
        }

        let limiter = RateLimiter::new(8, AUTH_MUTATION_RPM);
        let t0 = Instant::now();
        let ip: IpAddr = "203.0.113.10".parse().unwrap();
        let actor = Uuid::new_v4();
        let target = Uuid::new_v4();

        poison_mutex(&limiter.ip_auth);
        assert_eq!(
            limiter.check_auth_ip_at(ip, t0).unwrap_err().0.code,
            ErrorCode::RateLimited
        );

        poison_mutex(&limiter.ip_update_manifest);
        assert_eq!(
            limiter
                .check_ip_scope_at(ip, IpRateScope::UpdateManifest, t0)
                .unwrap_err()
                .0
                .code,
            ErrorCode::RateLimited
        );

        poison_mutex(&limiter.ip_update_artifact);
        assert_eq!(
            limiter
                .check_ip_scope_at(ip, IpRateScope::UpdateArtifact, t0)
                .unwrap_err()
                .0
                .code,
            ErrorCode::RateLimited
        );

        poison_mutex(&limiter.user_buckets);
        assert_eq!(
            limiter
                .check_user(actor, UserRateScope::WsTicket)
                .unwrap_err()
                .0
                .code,
            ErrorCode::RateLimited
        );

        poison_mutex(&limiter.remote_audio_control);
        assert_eq!(
            limiter
                .check_remote_audio_control_at(actor, target, t0)
                .unwrap_err()
                .0
                .code,
            ErrorCode::RateLimited
        );
    }

    #[test]
    fn extract_client_ip_respects_trusted_proxy_cidrs() {
        let trusted = parse_trusted_proxy_cidrs("172.16.0.0/12").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            X_FORWARDED_FOR.clone(),
            "198.51.100.7, 172.18.0.2".parse().unwrap(),
        );

        // From trusted proxy -> takes right-most untrusted XFF IP.
        let from_proxy = extract_client_ip("172.18.0.5".parse().unwrap(), &headers, &trusted);
        assert_eq!(from_proxy, "198.51.100.7".parse::<IpAddr>().unwrap());

        // From untrusted peer -> ignores X-Forwarded-For completely.
        let from_untrusted = extract_client_ip("203.0.113.9".parse().unwrap(), &headers, &trusted);
        assert_eq!(from_untrusted, "203.0.113.9".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn extract_client_ip_collects_multiple_xff_headers_in_order() {
        let trusted = parse_trusted_proxy_cidrs("172.16.0.0/12").unwrap();
        let mut headers = HeaderMap::new();
        // First header spoofed by client; second header appended by trusted proxy.
        headers.append(X_FORWARDED_FOR.clone(), "198.51.100.99".parse().unwrap());
        headers.append(
            X_FORWARDED_FOR.clone(),
            "203.0.113.42, 172.18.0.2".parse().unwrap(),
        );

        let resolved = extract_client_ip("172.18.0.5".parse().unwrap(), &headers, &trusted);
        assert_eq!(resolved, "203.0.113.42".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn password_hashing_rejects_short_and_long_passwords() {
        assert!(hash_password("short".to_owned()).await.is_err());
        assert!(hash_password("a".repeat(129)).await.is_err());

        let hashed = hash_password("valid-pass-123".to_owned()).await.unwrap();
        assert!(
            verify_password("valid-pass-123".to_owned(), hashed.clone())
                .await
                .unwrap()
        );
        assert!(
            !verify_password("wrong-pass-123".to_owned(), hashed)
                .await
                .unwrap()
        );
    }
}
