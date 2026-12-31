//! Integration tests for `rudis-server` client telemetry ingestion, admin summary, and pruning.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test telemetry -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use reqwest::{Client, StatusCode};
use rudis_proto::{
    AdminTelemetrySummaryDto, ApiError, AuthResponse, ErrorCode, LoginRequest,
    MAX_TELEMETRY_BATCH_EVENTS, MAX_TELEMETRY_ERROR_CODE_LEN, RegisterRequest,
    TelemetryBatchRequest, TelemetryBatchResponse, TelemetryEventInput, TelemetryEventKind,
    validate_telemetry_batch,
};
use rudis_server::auth::{TELEMETRY_INGEST_RPM, hash_password};
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::routes_telemetry::prune_old_telemetry_events;
use rudis_server::{AppState, bootstrap_db, build_router};
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

struct TestServer {
    base_url: String,
    client: Client,
    static_invite: String,
}

async fn spawn_server(pool: PgPool) -> TestServer {
    init_crypto_provider();
    let cfg = ServerConfig::for_test([0x5Au8; 32], Vec::new());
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
        client: Client::new(),
        static_invite,
    }
}

async fn seed_admin(pool: &PgPool, username: &str, password: &str) -> Uuid {
    let id = Uuid::new_v4();
    let hash = hash_password(password.to_owned())
        .await
        .expect("hash password");
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
         VALUES ($1, $2, $3, $4, 'registered', TRUE)",
    )
    .bind(id)
    .bind(username)
    .bind(username)
    .bind(hash)
    .execute(pool)
    .await
    .expect("insert admin");
    id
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

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_ingest_and_admin_summary(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let _admin_id = seed_admin(&pool, "admin_tel", "admin-secret-pass").await;

    let admin_login = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "admin_tel".to_owned(),
            password: "admin-secret-pass".to_owned(),
            device_label: "Admin Box".to_owned(),
        })
        .send()
        .await
        .expect("admin login");
    assert_eq!(admin_login.status(), StatusCode::OK);
    let admin_auth: AuthResponse = admin_login.json().await.expect("admin login json");

    let user_auth = register_user(&srv, "alice_tel").await;
    let now = Utc::now();

    let batch = TelemetryBatchRequest {
        events: vec![
            TelemetryEventInput {
                kind: TelemetryEventKind::CallSample,
                occurred_at: now,
                rtt_ms: Some(40),
                jitter_ms: Some(5),
                packet_loss_pct: Some(1.5),
                message_e2e_ms: None,
                error_code: None,
                client_version: Some("0.1.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: None,
                session_id: None,
                os_version: None,
                detail: None,
                metrics_json: None,
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::CallSample,
                occurred_at: now,
                rtt_ms: Some(80),
                jitter_ms: Some(15),
                packet_loss_pct: Some(3.5),
                message_e2e_ms: None,
                error_code: None,
                client_version: Some("0.1.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: None,
                session_id: None,
                os_version: None,
                detail: None,
                metrics_json: None,
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::MessageE2e,
                occurred_at: now,
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: Some(120),
                error_code: None,
                client_version: Some("0.1.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: None,
                session_id: None,
                os_version: None,
                detail: None,
                metrics_json: None,
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::WsError,
                occurred_at: now,
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("ws_disconnect".to_owned()),
                client_version: Some("0.1.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: None,
                session_id: None,
                os_version: None,
                detail: None,
                metrics_json: None,
            },
        ],
    };

    let ingest_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .json(&batch)
        .send()
        .await
        .expect("ingest telemetry");
    assert_eq!(ingest_resp.status(), StatusCode::OK);
    let ingest_body: TelemetryBatchResponse = ingest_resp.json().await.expect("ingest json");
    assert_eq!(ingest_body.accepted, 4);

    // Non-admin user must receive 403 Forbidden.
    let forbidden_resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .send()
        .await
        .expect("non-admin telemetry");
    assert_eq!(forbidden_resp.status(), StatusCode::FORBIDDEN);

    // Admin fetches summary.
    let summary_resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry?hours=24", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("admin telemetry");
    assert_eq!(summary_resp.status(), StatusCode::OK);
    let summary: AdminTelemetrySummaryDto = summary_resp.json().await.expect("summary json");

    assert_eq!(summary.window_hours, 24);
    assert_eq!(summary.total_events, 4);
    assert_eq!(summary.active_reporters, 1);
    assert_eq!(summary.call_samples, 2);
    assert!((summary.avg_rtt_ms.expect("avg_rtt_ms") - 60.0).abs() < 0.01);
    assert!(summary.p95_rtt_ms.expect("p95_rtt_ms") > 70.0);
    assert!((summary.avg_jitter_ms.expect("avg_jitter_ms") - 10.0).abs() < 0.01);
    assert!(summary.p95_jitter_ms.is_some());
    assert!((summary.avg_packet_loss_pct.expect("avg_packet_loss_pct") - 2.5).abs() < 0.01);
    assert!(summary.p95_packet_loss_pct.is_some());
    assert_eq!(summary.message_samples, 1);
    assert!((summary.avg_message_e2e_ms.expect("avg_message_e2e_ms") - 120.0).abs() < 0.01);
    assert!((summary.p95_message_e2e_ms.expect("p95_message_e2e_ms") - 120.0).abs() < 0.01);
    assert_eq!(summary.ws_errors, 1);
    assert_eq!(summary.rtc_errors, 0);
    assert_eq!(summary.upload_errors, 0);
    assert_eq!(summary.recent_errors.len(), 1);
    assert_eq!(summary.recent_errors[0].kind, TelemetryEventKind::WsError);
    assert_eq!(
        summary.recent_errors[0].error_code.as_deref(),
        Some("ws_disconnect")
    );
    assert_eq!(summary.recent_errors[0].username, "alice_tel");
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_rejects_invalid_batches(pool: PgPool) {
    let srv = spawn_server(pool).await;
    let user_auth = register_user(&srv, "bob_tel").await;
    let now = Utc::now();

    let base_event = TelemetryEventInput {
        kind: TelemetryEventKind::CallSample,
        occurred_at: now,
        rtt_ms: Some(30),
        jitter_ms: Some(2),
        packet_loss_pct: Some(0.0),
        message_e2e_ms: None,
        error_code: None,
        client_version: Some("0.1.0".to_owned()),
        platform: Some("linux".to_owned()),
        call_id: None,
        session_id: None,
        os_version: None,
        detail: None,
        metrics_json: None,
    };

    // 1. Empty batch.
    let empty_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .json(&TelemetryBatchRequest { events: Vec::new() })
        .send()
        .await
        .expect("empty batch");
    assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);
    let err: ApiError = empty_resp.json().await.expect("empty err json");
    assert_eq!(err.code, ErrorCode::ValidationError);

    // 2. >100 events.
    let too_many_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .json(&TelemetryBatchRequest {
            events: vec![base_event.clone(); MAX_TELEMETRY_BATCH_EVENTS + 1],
        })
        .send()
        .await
        .expect("too many events");
    assert_eq!(too_many_resp.status(), StatusCode::BAD_REQUEST);

    // 3. packet_loss_pct = 150.0 over HTTP, and NaN via validator.
    let mut loss_over = base_event.clone();
    loss_over.packet_loss_pct = Some(150.0);
    let loss_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .json(&TelemetryBatchRequest {
            events: vec![loss_over],
        })
        .send()
        .await
        .expect("loss > 100");
    assert_eq!(loss_resp.status(), StatusCode::BAD_REQUEST);

    let mut loss_nan = base_event.clone();
    loss_nan.packet_loss_pct = Some(f32::NAN);
    assert!(
        validate_telemetry_batch(&TelemetryBatchRequest {
            events: vec![loss_nan],
        })
        .is_err()
    );

    // 4. Too long error_code.
    let mut long_code = base_event;
    long_code.kind = TelemetryEventKind::RtcError;
    long_code.error_code = Some("e".repeat(MAX_TELEMETRY_ERROR_CODE_LEN + 1));
    let long_code_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .json(&TelemetryBatchRequest {
            events: vec![long_code],
        })
        .send()
        .await
        .expect("long error_code");
    assert_eq!(long_code_resp.status(), StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_prune_deletes_events_older_than_30_days(pool: PgPool) {
    let user_id = seed_admin(&pool, "prune_tel", "prune-secret-pass").await;

    sqlx::query(
        "INSERT INTO client_telemetry_events \
         (user_id, kind, occurred_at, received_at, error_code) \
         VALUES \
         ($1, 'ws_error', now() - interval '31 days', now() - interval '31 days', 'old_err'), \
         ($1, 'ws_error', now() - interval '1 hour', now() - interval '1 hour', 'fresh_err')",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .expect("seed telemetry events");

    let deleted = prune_old_telemetry_events(&pool)
        .await
        .expect("prune old telemetry");
    assert_eq!(deleted, 1);

    let remaining: Vec<String> = sqlx::query_scalar(
        "SELECT error_code FROM client_telemetry_events WHERE user_id = $1 ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(&pool)
    .await
    .expect("fetch remaining");
    assert_eq!(remaining, vec!["fresh_err".to_owned()]);
}

async fn login_admin(srv: &TestServer, username: &str, password: &str) -> AuthResponse {
    let resp = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: username.to_owned(),
            password: password.to_owned(),
            device_label: "Admin Box".to_owned(),
        })
        .send()
        .await
        .expect("admin login");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json().await.expect("admin login json")
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_empty_summary_and_hours_clamping(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let _admin_id = seed_admin(&pool, "admin_empty_tel", "admin-secret-pass").await;
    let admin_auth = login_admin(&srv, "admin_empty_tel", "admin-secret-pass").await;

    // Empty table default summary.
    let resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("empty summary");
    assert_eq!(resp.status(), StatusCode::OK);
    let summary: AdminTelemetrySummaryDto = resp.json().await.expect("empty summary json");
    assert_eq!(summary.window_hours, 24);
    assert_eq!(summary.total_events, 0);
    assert_eq!(summary.active_reporters, 0);
    assert_eq!(summary.call_samples, 0);
    assert!(summary.avg_rtt_ms.is_none());
    assert!(summary.p95_rtt_ms.is_none());
    assert!(summary.avg_jitter_ms.is_none());
    assert!(summary.p95_jitter_ms.is_none());
    assert!(summary.avg_packet_loss_pct.is_none());
    assert!(summary.p95_packet_loss_pct.is_none());
    assert_eq!(summary.message_samples, 0);
    assert!(summary.avg_message_e2e_ms.is_none());
    assert!(summary.p95_message_e2e_ms.is_none());
    assert_eq!(summary.ws_errors, 0);
    assert_eq!(summary.rtc_errors, 0);
    assert_eq!(summary.upload_errors, 0);
    assert!(summary.recent_errors.is_empty());

    // ?hours=0 clamps to 1.
    let min_resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry?hours=0", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("hours=0");
    assert_eq!(min_resp.status(), StatusCode::OK);
    let min_summary: AdminTelemetrySummaryDto = min_resp.json().await.expect("hours=0 json");
    assert_eq!(min_summary.window_hours, 1);

    // ?hours=9999 clamps to 720.
    let max_resp = srv
        .client
        .get(format!(
            "{}/api/v1/admin/telemetry?hours=9999",
            srv.base_url
        ))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("hours=9999");
    assert_eq!(max_resp.status(), StatusCode::OK);
    let max_summary: AdminTelemetrySummaryDto = max_resp.json().await.expect("hours=9999 json");
    assert_eq!(max_summary.window_hours, 720);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_requires_authorization(pool: PgPool) {
    let srv = spawn_server(pool).await;

    let ingest_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .json(&TelemetryBatchRequest {
            events: vec![TelemetryEventInput {
                kind: TelemetryEventKind::WsError,
                occurred_at: Utc::now(),
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("no_auth".to_owned()),
                client_version: None,
                platform: None,
                call_id: None,
                session_id: None,
                os_version: None,
                detail: None,
                metrics_json: None,
            }],
        })
        .send()
        .await
        .expect("unauthenticated ingest");
    assert_eq!(ingest_resp.status(), StatusCode::UNAUTHORIZED);

    let summary_resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry", srv.base_url))
        .send()
        .await
        .expect("unauthenticated summary");
    assert_eq!(summary_resp.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_clamps_occurred_at_into_window(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let _admin_id = seed_admin(&pool, "admin_clamp_tel", "admin-secret-pass").await;
    let admin_auth = login_admin(&srv, "admin_clamp_tel", "admin-secret-pass").await;
    let user_auth = register_user(&srv, "clamp_tel").await;

    let before = Utc::now();
    let batch = TelemetryBatchRequest {
        events: vec![
            TelemetryEventInput {
                kind: TelemetryEventKind::WsError,
                occurred_at: before - Duration::days(10),
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("too_old".to_owned()),
                client_version: Some("0.1.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: None,
                session_id: None,
                os_version: None,
                detail: None,
                metrics_json: None,
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::WsError,
                occurred_at: before + Duration::hours(2),
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("too_future".to_owned()),
                client_version: Some("0.1.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: None,
                session_id: None,
                os_version: None,
                detail: None,
                metrics_json: None,
            },
        ],
    };

    let ingest_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .json(&batch)
        .send()
        .await
        .expect("ingest clamped");
    assert_eq!(ingest_resp.status(), StatusCode::OK);
    let body: TelemetryBatchResponse = ingest_resp.json().await.expect("ingest clamped json");
    assert_eq!(body.accepted, 2);
    let after = Utc::now();

    let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT error_code, occurred_at FROM client_telemetry_events \
         WHERE user_id = $1 ORDER BY id",
    )
    .bind(user_auth.user.id)
    .fetch_all(&pool)
    .await
    .expect("fetch clamped rows");
    assert_eq!(rows.len(), 2);

    let min_allowed = before - Duration::hours(24) - Duration::seconds(5);
    let max_allowed = after + Duration::minutes(5) + Duration::seconds(5);
    for (_code, occurred_at) in &rows {
        assert!(*occurred_at >= min_allowed);
        assert!(*occurred_at <= max_allowed);
    }

    let summary_resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry?hours=24", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("summary after clamp");
    assert_eq!(summary_resp.status(), StatusCode::OK);
    let summary: AdminTelemetrySummaryDto = summary_resp.json().await.expect("summary json");
    assert_eq!(summary.total_events, 2);
    assert_eq!(summary.ws_errors, 2);
    assert_eq!(summary.recent_errors.len(), 2);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_recent_errors_falls_back_to_guest_display_name(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let _admin_id = seed_admin(&pool, "admin_guest_tel", "admin-secret-pass").await;
    let admin_auth = login_admin(&srv, "admin_guest_tel", "admin-secret-pass").await;

    let guest_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
         VALUES ($1, NULL, $2, NULL, 'guest', FALSE)",
    )
    .bind(guest_id)
    .bind("Guest Caller")
    .execute(&pool)
    .await
    .expect("insert guest user");

    sqlx::query(
        "INSERT INTO client_telemetry_events \
         (user_id, kind, occurred_at, error_code, client_version, platform) \
         VALUES ($1, 'rtc_error', now(), 'ice_failed', '0.1.0', 'linux')",
    )
    .bind(guest_id)
    .execute(&pool)
    .await
    .expect("insert guest telemetry");

    let summary_resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry?hours=24", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("guest summary");
    assert_eq!(summary_resp.status(), StatusCode::OK);
    let summary: AdminTelemetrySummaryDto = summary_resp.json().await.expect("guest summary json");
    assert_eq!(summary.rtc_errors, 1);
    assert_eq!(summary.recent_errors.len(), 1);
    assert_eq!(summary.recent_errors[0].kind, TelemetryEventKind::RtcError);
    assert_eq!(
        summary.recent_errors[0].error_code.as_deref(),
        Some("ice_failed")
    );
    assert_eq!(summary.recent_errors[0].username, "Guest Caller");
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_ingest_enforces_rate_limit(pool: PgPool) {
    let srv = spawn_server(pool).await;
    let user_auth = register_user(&srv, "rl_tel").await;

    let batch = TelemetryBatchRequest {
        events: vec![TelemetryEventInput {
            kind: TelemetryEventKind::MessageE2e,
            occurred_at: Utc::now(),
            rtt_ms: None,
            jitter_ms: None,
            packet_loss_pct: None,
            message_e2e_ms: Some(42),
            error_code: None,
            client_version: Some("0.1.0".to_owned()),
            platform: Some("linux".to_owned()),
            call_id: None,
            session_id: None,
            os_version: None,
            detail: None,
            metrics_json: None,
        }],
    };

    for i in 0..TELEMETRY_INGEST_RPM {
        let resp = srv
            .client
            .post(format!("{}/api/v1/telemetry", srv.base_url))
            .bearer_auth(&user_auth.tokens.access_token)
            .json(&batch)
            .send()
            .await
            .expect("rate-limited ingest attempt");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "request {} should succeed",
            i + 1
        );
    }

    let limited = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&user_auth.tokens.access_token)
        .json(&batch)
        .send()
        .await
        .expect("exceeding rate limit");
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    let err: ApiError = limited.json().await.expect("rate limit err json");
    assert_eq!(err.code, ErrorCode::RateLimited);
}
