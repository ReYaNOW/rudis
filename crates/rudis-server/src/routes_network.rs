//! Active bandwidth probe endpoint (`GET /api/v1/network/probe`).

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::AppState;
use crate::auth::{AppError, AuthUser, UserRateScope};

/// Size of the pre-generated incompressible network probe payload (`36 KiB`).
pub const NETWORK_PROBE_PAYLOAD_BYTES: usize = 36 * 1024;

/// Builds a deterministic, high-entropy (incompressible) `36 KiB` byte slice
/// once at server startup so probe requests do zero allocations and zero CPU work.
#[must_use]
pub fn build_probe_payload() -> Arc<[u8]> {
    let mut buf = Vec::with_capacity(NETWORK_PROBE_PAYLOAD_BYTES);
    // SplitMix64 with a fixed seed ("RUDISPRO") produces uniform incompressible bytes.
    let mut state: u64 = 0x5255_4449_5350_524f;
    while buf.len() < NETWORK_PROBE_PAYLOAD_BYTES {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let remaining = NETWORK_PROBE_PAYLOAD_BYTES - buf.len();
        let bytes = z.to_le_bytes();
        let take = remaining.min(bytes.len());
        buf.extend_from_slice(&bytes[..take]);
    }
    Arc::from(buf)
}

/// `GET /api/v1/network/probe` — authenticated `36 KiB` incompressible probe
/// for client bandwidth detection (rate-limited to `10 req/min` per user).
pub async fn network_probe(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Response, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::NetworkProbe)?;

    let body = Bytes::from_owner(Arc::clone(&state.network_probe_payload));
    let mut resp = (StatusCode::OK, body).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(CONTENT_LENGTH, HeaderValue::from_static("36864"));
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::NETWORK_PROBE_RPM;
    use crate::config::{NoopEventHub, NoopLiveKitClient, ServerConfig};
    use crate::{AppState, build_router};
    use axum::http::header::{ACCEPT_ENCODING, CONTENT_ENCODING};
    use sqlx::postgres::PgPoolOptions;
    use std::net::SocketAddr;
    use uuid::Uuid;

    fn test_state() -> AppState {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://rudis:rudis@127.0.0.1:5432/rudis_test")
            .unwrap();
        AppState::new(
            pool,
            ServerConfig::for_test([7u8; 32], Vec::new()),
            Arc::new(NoopLiveKitClient { healthy: true }),
            Arc::new(NoopEventHub),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn network_probe_returns_36kib_uncompressed_and_enforces_401_and_429() {
        let state = test_state();

        // 1. Unauthenticated HTTP request through build_router must return 401.
        let listener = crate::bind_tcp_listener(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .no_gzip()
            .no_zstd()
            .build()
            .unwrap();
        let unauth = client
            .get(format!("http://{addr}/api/v1/network/probe"))
            .header(ACCEPT_ENCODING, "gzip, zstd")
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert!(unauth.headers().get(CONTENT_ENCODING).is_none());
        server.abort();

        // 2. Authenticated requests succeed up to 10 req/min with exact headers and 36 KiB payload.
        let auth = AuthUser {
            user_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            is_admin: false,
        };
        let mut first_body = Vec::new();
        for idx in 0..NETWORK_PROBE_RPM {
            let resp = network_probe(State(state.clone()), auth.clone())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/octet-stream")
            );
            assert_eq!(
                resp.headers()
                    .get(CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            assert_eq!(
                resp.headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok()),
                Some("36864")
            );
            assert!(resp.headers().get(CONTENT_ENCODING).is_none());

            let bytes = axum::body::to_bytes(resp.into_body(), NETWORK_PROBE_PAYLOAD_BYTES + 16)
                .await
                .unwrap();
            assert_eq!(bytes.len(), NETWORK_PROBE_PAYLOAD_BYTES);
            if idx == 0 {
                first_body = bytes.to_vec();
            } else {
                assert_eq!(bytes.as_ref(), first_body.as_slice());
            }
        }

        // Verify the payload is genuinely incompressible by zstd.
        let compressed = crate::ws_codec::compress_zstd(&first_body).unwrap();
        assert!(
            compressed.len() >= NETWORK_PROBE_PAYLOAD_BYTES,
            "probe payload should be incompressible (compressed {} < raw {})",
            compressed.len(),
            NETWORK_PROBE_PAYLOAD_BYTES
        );

        // 3. 11th request within the same minute must return 429 Too Many Requests.
        let err = network_probe(State(state), auth).await.unwrap_err();
        assert_eq!(err.0.code, rudis_proto::ErrorCode::RateLimited);
        let err_resp = err.into_response();
        assert_eq!(err_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}
