//! Integration tests for `POST /api/v1/link-previews` caching, expiry pruning,
//! SSRF protection, batch validation, and rate limiting.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test routes_link_previews -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::{Client, StatusCode};
use rudis_proto::{
    ApiError, AuthResponse, ErrorCode, LinkPreviewBatchRequest, LinkPreviewBatchResponse,
    RegisterRequest,
};
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::routes_attachments::prune_expired_link_previews_once;
use rudis_server::routes_link_previews::{MAX_BATCH_URLS, validate_and_normalize_url};
use rudis_server::{AppState, bootstrap_db, build_router};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;

struct TestServer {
    base_url: String,
    client: Client,
    static_invite: String,
}

async fn spawn_server(pool: PgPool) -> TestServer {
    init_crypto_provider();
    let cfg = ServerConfig::for_test([0x61u8; 32], Vec::new());
    let state = AppState::new(
        pool.clone(),
        cfg,
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .expect("app state");
    bootstrap_db(&pool, &state.keys)
        .await
        .expect("bootstrap_db");

    let row = sqlx::query(
        "SELECT static_invite_code_encrypted, static_invite_nonce FROM server_settings WHERE id = 1",
    )
    .fetch_one(&pool)
    .await
    .expect("settings row");
    let ct: Vec<u8> = row.try_get("static_invite_code_encrypted").expect("ct");
    let nonce: Vec<u8> = row.try_get("static_invite_nonce").expect("nonce");
    let static_invite = state
        .keys
        .decrypt_invite(&ct, &nonce)
        .expect("decrypt static invite");

    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    TestServer {
        base_url: format!("http://{addr}"),
        client: Client::builder().no_proxy().build().expect("http client"),
        static_invite,
    }
}

async fn register_user(srv: &TestServer, username: &str) -> AuthResponse {
    let resp = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: username.to_owned(),
            display_name: username.to_owned(),
            password: "correct-horse-battery".to_owned(),
            device_label: "Linux Desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register");
    assert_eq!(resp.status(), StatusCode::CREATED);
    resp.json().await.expect("register json")
}

fn sha256_hex(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn link_previews_cache_hit_and_expiry_and_prune(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let user = register_user(&srv, "alice_lp_cache").await;

    let raw_ok_url = "https://example.com/cached-post#intro";
    let normalized_ok = validate_and_normalize_url(raw_ok_url).expect("valid public url");
    let ok_hash = sha256_hex(normalized_ok.as_str());

    let raw_failed_url = "https://example.com/negative-cache";
    let normalized_failed = validate_and_normalize_url(raw_failed_url).expect("valid failed url");
    let failed_hash = sha256_hex(normalized_failed.as_str());

    let raw_expired_url = "https://example.com/expired-post";
    let normalized_expired =
        validate_and_normalize_url(raw_expired_url).expect("valid expired url");
    let expired_hash = sha256_hex(normalized_expired.as_str());

    sqlx::query(
        "INSERT INTO link_previews \
         (url_hash, url, status, site_name, title, description, fetched_at, expires_at) \
         VALUES ($1, $2, 'ok', 'Example Site', 'Cached Title', 'Cached description', \
                 now(), now() + interval '1 hour')",
    )
    .bind(&ok_hash)
    .bind(normalized_ok.as_str())
    .execute(&pool)
    .await
    .expect("insert cached ok preview");

    sqlx::query(
        "INSERT INTO link_previews \
         (url_hash, url, status, site_name, title, description, fetched_at, expires_at) \
         VALUES ($1, $2, 'failed', NULL, NULL, NULL, now(), now() + interval '1 hour')",
    )
    .bind(&failed_hash)
    .bind(normalized_failed.as_str())
    .execute(&pool)
    .await
    .expect("insert cached failed preview");

    sqlx::query(
        "INSERT INTO link_previews \
         (url_hash, url, status, site_name, title, description, fetched_at, expires_at) \
         VALUES ($1, $2, 'ok', 'Old Site', 'Expired Title', 'Expired desc', \
                 now() - interval '25 hours', now() - interval '1 hour')",
    )
    .bind(&expired_hash)
    .bind(normalized_expired.as_str())
    .execute(&pool)
    .await
    .expect("insert expired preview");

    // Requesting cached 'ok' and cached 'failed' entries must resolve directly from Postgres
    // without touching the network and echo the caller's original URL string.
    let resp = srv
        .client
        .post(format!("{}/api/v1/link-previews", srv.base_url))
        .bearer_auth(&user.tokens.access_token)
        .json(&LinkPreviewBatchRequest {
            urls: vec![raw_ok_url.to_owned(), raw_failed_url.to_owned()],
        })
        .send()
        .await
        .expect("fetch cached previews");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: LinkPreviewBatchResponse = resp.json().await.expect("preview json");
    assert_eq!(body.previews.len(), 1);
    assert_eq!(body.previews[0].url, raw_ok_url);
    assert_eq!(body.previews[0].site_name.as_deref(), Some("Example Site"));
    assert_eq!(body.previews[0].title.as_deref(), Some("Cached Title"));
    assert_eq!(
        body.previews[0].description.as_deref(),
        Some("Cached description")
    );

    // Pruning expired rows removes only the expired entry and keeps fresh cache entries intact.
    let pruned = prune_expired_link_previews_once(&pool)
        .await
        .expect("prune expired link previews");
    assert_eq!(pruned, 1);

    let remaining_hashes: Vec<String> =
        sqlx::query_scalar("SELECT url_hash FROM link_previews ORDER BY url_hash")
            .fetch_all(&pool)
            .await
            .expect("remaining link_previews");
    assert_eq!(remaining_hashes.len(), 2);
    assert!(remaining_hashes.contains(&ok_hash));
    assert!(remaining_hashes.contains(&failed_hash));
    assert!(!remaining_hashes.contains(&expired_hash));
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn link_previews_rejects_ssrf_and_too_many_urls_and_rate_limits(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let user = register_user(&srv, "bob_lp_ssrf").await;
    let endpoint = format!("{}/api/v1/link-previews", srv.base_url);

    // 1. SSRF URLs (loopback / RFC1918 / link-local metadata / IPv6 loopback) are rejected
    //    before any outbound request or DB cache write. (Request #1 of 20/min budget)
    let ssrf_resp = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .json(&LinkPreviewBatchRequest {
            urls: vec![
                "http://127.0.0.1:8080/a".to_owned(),
                "http://10.0.0.1/b".to_owned(),
                "http://169.254.169.254/latest".to_owned(),
                "http://[::1]/c".to_owned(),
            ],
        })
        .send()
        .await
        .expect("ssrf request");
    assert_eq!(ssrf_resp.status(), StatusCode::OK);
    let ssrf_body: LinkPreviewBatchResponse = ssrf_resp.json().await.expect("ssrf json");
    assert!(ssrf_body.previews.is_empty());

    let cached_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM link_previews")
        .fetch_one(&pool)
        .await
        .expect("count link_previews");
    assert_eq!(cached_count, 0);

    // 2. More than MAX_BATCH_URLS (5) URLs -> 400 VALIDATION_ERROR. (Request #2 of 20/min budget)
    let too_many_urls: Vec<String> = (0..=MAX_BATCH_URLS)
        .map(|i| format!("https://example.com/page-{i}"))
        .collect();
    let too_many_resp = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .json(&LinkPreviewBatchRequest {
            urls: too_many_urls,
        })
        .send()
        .await
        .expect("too many urls request");
    assert_eq!(too_many_resp.status(), StatusCode::BAD_REQUEST);
    let err: ApiError = too_many_resp.json().await.expect("validation err json");
    assert_eq!(err.code, ErrorCode::ValidationError);

    // 3. Exhaust the remaining 18 requests in the 20/min rate limit window (requests #3..=#20).
    for i in 3..=20 {
        let resp = srv
            .client
            .post(&endpoint)
            .bearer_auth(&user.tokens.access_token)
            .json(&LinkPreviewBatchRequest { urls: Vec::new() })
            .send()
            .await
            .expect("empty batch request");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "request #{i} should stay within the 20/min rate limit"
        );
    }

    // 4. 21st request in the same minute -> 429 RATE_LIMITED.
    let limited_resp = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .json(&LinkPreviewBatchRequest { urls: Vec::new() })
        .send()
        .await
        .expect("rate-limited request");
    assert_eq!(limited_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let limited_err: ApiError = limited_resp.json().await.expect("rate limit err json");
    assert_eq!(limited_err.code, ErrorCode::RateLimited);
}
