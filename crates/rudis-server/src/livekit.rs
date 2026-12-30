//! LiveKit Room JWT minting, Twirp RoomService HTTP client, and webhook verification.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use chrono::Utc;
use futures_util::future::BoxFuture;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use reqwest::{Client, StatusCode};
use rudis_proto::ErrorCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::AppError;
use crate::config::{LiveKitClient, ServerConfig, constant_time_eq};

/// Room join token lifetime (10 minutes).
pub const CALL_TOKEN_TTL_SECS: u64 = 600;
/// Short-lived server-to-server Twirp JWT lifetime (60 seconds).
const TWIRP_TOKEN_TTL_SECS: i64 = 60;
/// Default timeout for LiveKit Twirp API requests.
const TWIRP_TIMEOUT: Duration = Duration::from_secs(5);
/// Fast timeout for `/readyz` and `/calls/*` health probes.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Canonical LiveKit room name for a call (`call:{call_id}`, never `chat_id`).
#[must_use]
pub fn room_name_for_call(call_id: Uuid) -> String {
    format!("call:{call_id}")
}

/// Extracts `call_id` from a canonical `call:{uuid}` LiveKit room name.
#[must_use]
pub fn parse_call_id_from_room(room: &str) -> Option<Uuid> {
    room.strip_prefix("call:")
        .and_then(|raw| Uuid::parse_str(raw).ok())
}

/// LiveKit JWT `video` grant payload (camelCase per LiveKit specification).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoGrant {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_join: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_admin: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_list: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_create: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_publish: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_subscribe: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_publish_data: Option<bool>,
}

/// Claims embedded in LiveKit Room / Twirp JWTs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveKitClaims {
    pub iss: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    pub iat: i64,
    pub nbf: i64,
    pub exp: i64,
    pub video: VideoGrant,
}

/// Claims carried by LiveKit webhook `Authorization` JWTs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookJwtClaims {
    pub iss: String,
    pub exp: i64,
    pub sha256: String,
}

/// Parsed LiveKit webhook event payload.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LiveKitWebhookEvent {
    pub event: String,
    #[serde(default)]
    pub room: Option<LiveKitWebhookRoom>,
    #[serde(default)]
    pub participant: Option<LiveKitWebhookParticipant>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(
        default,
        alias = "createdAt",
        deserialize_with = "deserialize_optional_i64_or_string"
    )]
    pub created_at: Option<i64>,
}

/// LiveKit serializes protobuf `int64` fields (`createdAt`) as JSON strings per proto3 JSON mapping,
/// while internal tests may send numeric integers. Accept both forms cleanly.
fn deserialize_optional_i64_or_string<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrI64 {
        I64(i64),
        Str(String),
    }

    match Option::<StringOrI64>::deserialize(deserializer)? {
        None => Ok(None),
        Some(StringOrI64::I64(n)) => Ok(Some(n)),
        Some(StringOrI64::Str(s)) => {
            if s.is_empty() {
                Ok(None)
            } else {
                s.parse::<i64>().map(Some).map_err(serde::de::Error::custom)
            }
        }
    }
}

/// Room object embedded in a LiveKit webhook event.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LiveKitWebhookRoom {
    pub name: String,
    #[serde(default)]
    pub sid: Option<String>,
}

/// Participant object embedded in a LiveKit webhook event.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LiveKitWebhookParticipant {
    pub identity: String,
    #[serde(default)]
    pub sid: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
}

/// Mints an HS256 LiveKit Room JWT scoped strictly to `call:{call_id}` with
/// `identity = user_id`, `canPublish = true`, `canSubscribe = true`,
/// `canPublishData = false`, and 10-minute TTL.
pub fn generate_room_token(
    api_key: &str,
    api_secret: &str,
    call_id: Uuid,
    user_id: Uuid,
) -> Result<String, AppError> {
    if api_key.is_empty() || api_secret.is_empty() {
        return Err(AppError::new(
            ErrorCode::LivekitUnavailable,
            "LiveKit credentials are not configured",
        ));
    }

    let now = Utc::now().timestamp();
    let identity = user_id.to_string();
    let claims = LiveKitClaims {
        iss: api_key.to_owned(),
        sub: Some(identity.clone()),
        jti: Some(identity),
        iat: now,
        nbf: now,
        exp: now.saturating_add(i64::try_from(CALL_TOKEN_TTL_SECS).unwrap_or(600)),
        video: VideoGrant {
            room_join: Some(true),
            room: Some(room_name_for_call(call_id)),
            room_admin: None,
            room_list: None,
            room_create: None,
            can_publish: Some(true),
            can_subscribe: Some(true),
            can_publish_data: Some(false),
        },
    };

    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(api_secret.as_bytes()),
    )
    .map_err(|err| {
        tracing::error!(error = %err, "failed to sign LiveKit room JWT");
        AppError::new(
            ErrorCode::InternalError,
            "failed to generate LiveKit room token",
        )
    })
}

/// Mints a short-lived server Twirp JWT for RoomService administration.
pub fn generate_twirp_token(
    api_key: &str,
    api_secret: &str,
    room: Option<&str>,
) -> Result<String, String> {
    if api_key.is_empty() || api_secret.is_empty() {
        return Err("LiveKit credentials are not configured".to_owned());
    }
    let now = Utc::now().timestamp();
    let claims = LiveKitClaims {
        iss: api_key.to_owned(),
        sub: None,
        jti: None,
        iat: now,
        nbf: now,
        exp: now.saturating_add(TWIRP_TOKEN_TTL_SECS),
        video: VideoGrant {
            room_join: None,
            room: room.map(str::to_owned),
            room_admin: Some(true),
            room_list: Some(true),
            room_create: Some(true),
            can_publish: None,
            can_subscribe: None,
            can_publish_data: None,
        },
    };

    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(api_secret.as_bytes()),
    )
    .map_err(|err| format!("failed to sign LiveKit Twirp JWT: {err}"))
}

/// Signs a LiveKit webhook JWT carrying the base64 SHA-256 digest of `raw_body`.
pub fn sign_webhook_jwt(
    api_key: &str,
    api_secret: &str,
    raw_body: &[u8],
) -> Result<String, String> {
    let digest = Sha256::digest(raw_body);
    let sha256_b64 = STANDARD.encode(digest);
    let now = Utc::now().timestamp();
    let claims = WebhookJwtClaims {
        iss: api_key.to_owned(),
        exp: now.saturating_add(300),
        sha256: sha256_b64,
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(api_secret.as_bytes()),
    )
    .map_err(|err| format!("failed to sign webhook JWT: {err}"))
}

/// Verifies a LiveKit webhook request by validating BOTH the HS256 JWT signature
/// (including `iss == api_key` and `exp`) AND constant-time equality between the
/// JWT `sha256` claim and `SHA-256(raw_body)`.
pub fn verify_webhook_signature(
    api_key: &str,
    api_secret: &str,
    auth_header: Option<&str>,
    raw_body: &[u8],
) -> Result<(), AppError> {
    if api_key.is_empty() || api_secret.is_empty() {
        return Err(AppError::new(
            ErrorCode::Unauthorized,
            "LiveKit webhook credentials are not configured",
        ));
    }

    let raw_header = auth_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::Unauthorized,
                "missing webhook Authorization header",
            )
        })?;

    // LiveKit sends either raw `<jwt>` or `Bearer <jwt>`.
    let token = raw_header
        .strip_prefix("Bearer ")
        .or_else(|| raw_header.strip_prefix("bearer "))
        .map_or(raw_header, str::trim);

    if token.is_empty() {
        return Err(AppError::new(
            ErrorCode::Unauthorized,
            "empty webhook Authorization token",
        ));
    }

    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 5;
    validation.validate_exp = true;
    validation.set_issuer(&[api_key]);

    let decoded = decode::<WebhookJwtClaims>(
        token,
        &DecodingKey::from_secret(api_secret.as_bytes()),
        &validation,
    )
    .map_err(|_| AppError::new(ErrorCode::Unauthorized, "invalid webhook JWT signature"))?;

    let claimed_hash = decode_sha256_claim(&decoded.claims.sha256)
        .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "invalid webhook sha256 claim"))?;

    let actual_digest = Sha256::digest(raw_body);
    if !constant_time_eq(&claimed_hash, actual_digest.as_slice()) {
        return Err(AppError::new(
            ErrorCode::Unauthorized,
            "webhook body sha256 mismatch",
        ));
    }

    Ok(())
}

fn decode_sha256_claim(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim();
    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(trimmed)
            && bytes.len() == 32
        {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Some(out);
        }
    }
    None
}

#[derive(Serialize)]
struct RemoveParticipantRequest<'a> {
    room: &'a str,
    identity: &'a str,
}

#[derive(Serialize)]
struct RoomRequest<'a> {
    room: &'a str,
}

#[derive(Deserialize)]
struct ListParticipantsResponse {
    #[serde(default)]
    participants: Vec<TwirpParticipant>,
}

#[derive(Deserialize)]
struct TwirpParticipant {
    identity: String,
}

#[derive(Deserialize)]
struct TwirpErrorBody {
    #[serde(default)]
    code: String,
}

fn is_twirp_not_found(status: StatusCode, body: &str) -> bool {
    if status == StatusCode::NOT_FOUND {
        return true;
    }
    serde_json::from_str::<TwirpErrorBody>(body)
        .is_ok_and(|err| err.code.eq_ignore_ascii_case("not_found"))
}

/// Real HTTP Twirp implementation of [`LiveKitClient`].
#[derive(Clone, Debug)]
pub struct HttpLiveKitClient {
    http: Client,
    internal_url: String,
    api_key: String,
    api_secret: String,
}

impl HttpLiveKitClient {
    /// Builds an [`HttpLiveKitClient`] targeting `internal_url` with LiveKit credentials.
    #[must_use]
    pub fn new(internal_url: String, api_key: String, api_secret: String) -> Self {
        let http = Client::builder()
            .timeout(TWIRP_TIMEOUT)
            .user_agent("rudis-server/1.0")
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http,
            internal_url: internal_url.trim_end_matches('/').to_owned(),
            api_key,
            api_secret,
        }
    }

    /// Builds an [`HttpLiveKitClient`] from [`ServerConfig`].
    #[must_use]
    pub fn from_config(cfg: &ServerConfig) -> Self {
        Self::new(
            cfg.livekit_internal_url.clone(),
            cfg.livekit_api_key.clone(),
            cfg.livekit_api_secret.clone(),
        )
    }

    async fn twirp_post<B: Serialize>(
        &self,
        method: &str,
        room: Option<&str>,
        body: &B,
    ) -> Result<(StatusCode, String), String> {
        let token = generate_twirp_token(&self.api_key, &self.api_secret, room)?;
        let url = format!("{}/twirp/livekit.RoomService/{method}", self.internal_url);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|err| format!("livekit {method} transport error: {err}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("livekit {method} read body error: {err}"))?;
        Ok((status, text))
    }
}

impl LiveKitClient for HttpLiveKitClient {
    fn is_healthy(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            if self.api_key.is_empty() || self.api_secret.is_empty() {
                return false;
            }
            let url = format!("{}/", self.internal_url);
            match self
                .http
                .get(&url)
                .timeout(HEALTH_PROBE_TIMEOUT)
                .send()
                .await
            {
                Ok(resp) => resp.status().is_success(),
                Err(_) => false,
            }
        })
    }

    fn remove_participant<'a>(
        &'a self,
        room: &'a str,
        identity: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let (status, body) = self
                .twirp_post(
                    "RemoveParticipant",
                    Some(room),
                    &RemoveParticipantRequest { room, identity },
                )
                .await?;
            if status.is_success() || is_twirp_not_found(status, &body) {
                return Ok(());
            }
            Err(format!(
                "livekit RemoveParticipant failed: status={status} body={body}"
            ))
        })
    }

    fn delete_room<'a>(&'a self, room: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let (status, body) = self
                .twirp_post("DeleteRoom", Some(room), &RoomRequest { room })
                .await?;
            if status.is_success() || is_twirp_not_found(status, &body) {
                return Ok(());
            }
            Err(format!(
                "livekit DeleteRoom failed: status={status} body={body}"
            ))
        })
    }

    fn list_participants<'a>(
        &'a self,
        room: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let (status, body) = self
                .twirp_post("ListParticipants", Some(room), &RoomRequest { room })
                .await?;
            if is_twirp_not_found(status, &body) {
                // Twirp 404 / not_found means the room does not exist -> 0 participants.
                return Ok(Vec::new());
            }
            if !status.is_success() {
                return Err(format!(
                    "livekit ListParticipants failed: status={status} body={body}"
                ));
            }
            let parsed: ListParticipantsResponse = serde_json::from_str(&body)
                .map_err(|err| format!("livekit ListParticipants invalid JSON: {err}"))?;
            Ok(parsed
                .participants
                .into_iter()
                .map(|p| p.identity)
                .collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_jwt_scopes_strictly_to_call_room_and_disables_data_publish() {
        let call_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let token = generate_room_token("lk-key", "lk-secret", call_id, user_id).unwrap();

        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&["lk-key"]);
        let data =
            decode::<LiveKitClaims>(&token, &DecodingKey::from_secret(b"lk-secret"), &validation)
                .unwrap();

        assert_eq!(data.claims.iss, "lk-key");
        assert_eq!(
            data.claims.sub.as_deref(),
            Some(user_id.to_string().as_str())
        );
        assert_eq!(data.claims.exp - data.claims.iat, 600);
        assert_eq!(
            data.claims.video.room.as_deref(),
            Some(format!("call:{call_id}").as_str())
        );
        assert_eq!(data.claims.video.room_join, Some(true));
        assert_eq!(data.claims.video.can_publish, Some(true));
        assert_eq!(data.claims.video.can_subscribe, Some(true));
        assert_eq!(data.claims.video.can_publish_data, Some(false));
    }

    #[test]
    fn webhook_signature_verifies_jwt_and_body_sha256() {
        let body = br#"{"event":"participant_left","room":{"name":"call:00000000-0000-0000-0000-000000000001"}}"#;
        let jwt = sign_webhook_jwt("lk-key", "lk-secret", body).unwrap();

        // Raw JWT header and Bearer header both accepted.
        assert!(verify_webhook_signature("lk-key", "lk-secret", Some(&jwt), body).is_ok());
        let bearer = format!("Bearer {jwt}");
        assert!(verify_webhook_signature("lk-key", "lk-secret", Some(&bearer), body).is_ok());

        // Tampered body must fail even with valid JWT signature.
        let tampered = br#"{"event":"participant_left","room":{"name":"call:00000000-0000-0000-0000-000000000002"}}"#;
        assert!(verify_webhook_signature("lk-key", "lk-secret", Some(&jwt), tampered).is_err());

        // Wrong secret, wrong key, or missing header must fail.
        assert!(verify_webhook_signature("lk-key", "wrong-secret", Some(&jwt), body).is_err());
        assert!(verify_webhook_signature("wrong-key", "lk-secret", Some(&jwt), body).is_err());
        assert!(verify_webhook_signature("lk-key", "lk-secret", None, body).is_err());
        assert!(verify_webhook_signature("lk-key", "lk-secret", Some("Bearer "), body).is_err());

        // Expired webhook JWT must fail.
        let expired_claims = WebhookJwtClaims {
            iss: "lk-key".to_owned(),
            exp: Utc::now().timestamp() - 60,
            sha256: STANDARD.encode(Sha256::digest(body)),
        };
        let expired_jwt = encode(
            &Header::new(Algorithm::HS256),
            &expired_claims,
            &EncodingKey::from_secret(b"lk-secret"),
        )
        .unwrap();
        assert!(verify_webhook_signature("lk-key", "lk-secret", Some(&expired_jwt), body).is_err());
    }

    #[test]
    fn webhook_event_deserializes_protojson_string_and_int_created_at() {
        // Real LiveKit protojson encodes int64 createdAt as a quoted string.
        let protojson = r#"{
            "event": "participant_left",
            "id": "EV_zTwKEauYomeo",
            "createdAt": "1798643963",
            "room": {"name": "call:00000000-0000-0000-0000-000000000001", "sid": "RM_abc"},
            "participant": {"identity": "4a19f6c3-ff4d-44c8-b7f3-17695242523b", "sid": "PA_123"}
        }"#;
        let parsed: LiveKitWebhookEvent = serde_json::from_str(protojson).unwrap();
        assert_eq!(parsed.event, "participant_left");
        assert_eq!(parsed.created_at, Some(1_798_643_963));

        // Integer createdAt and omitted createdAt remain supported.
        let int_json = r#"{"event": "room_finished", "createdAt": 1798643964}"#;
        let parsed_int: LiveKitWebhookEvent = serde_json::from_str(int_json).unwrap();
        assert_eq!(parsed_int.created_at, Some(1_798_643_964));

        let omitted_json = r#"{"event": "room_started"}"#;
        let parsed_none: LiveKitWebhookEvent = serde_json::from_str(omitted_json).unwrap();
        assert_eq!(parsed_none.created_at, None);
    }

    #[test]
    fn parse_call_id_from_room_handles_valid_and_invalid_names() {
        let id = Uuid::new_v4();
        assert_eq!(parse_call_id_from_room(&room_name_for_call(id)), Some(id));
        assert_eq!(parse_call_id_from_room("chat:1234"), None);
        assert_eq!(parse_call_id_from_room("call:not-a-uuid"), None);
        assert_eq!(parse_call_id_from_room(""), None);
    }
}
