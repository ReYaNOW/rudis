//! Integration tests for `rudis-server` diagnostic reports, sanitization, size/rate limits,
//! retention pruning, admin telemetry event filtering/pagination, v0.2.0 backward compatibility,
//! RBAC, and `x-request-id` correlation headers.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test observability_diagnostics -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::sync::Arc;

use chrono::Utc;
use reqwest::{Client, StatusCode};
use rudis_proto::{
    AdminDiagnosticReportDetailDto, AdminDiagnosticReportsResponse, AdminTelemetryEventsResponse,
    AdminTelemetrySummaryDto, ApiError, AuthResponse, DiagnosticReportKind,
    DiagnosticReportRequest, DiagnosticReportResponse, ErrorCode, LoginRequest,
    MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES, RegisterRequest, TelemetryBatchRequest,
    TelemetryBatchResponse, TelemetryEventInput, TelemetryEventKind,
};
use rudis_server::auth::{DIAGNOSTIC_REPORT_RPM, hash_password};
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::routes_diagnostics::{
    MAX_DIAGNOSTIC_REPORT_BODY_BYTES, prune_old_diagnostic_reports,
};
use rudis_server::{AppState, bootstrap_db, build_internal_router, build_router};
use serde_json::json;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

struct TestServer {
    base_url: String,
    internal_base_url: String,
    client: Client,
    static_invite: String,
}

async fn spawn_server(pool: PgPool) -> TestServer {
    init_crypto_provider();
    let cfg = ServerConfig::for_test([0x62u8; 32], Vec::new());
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

    let internal_app = build_internal_router(state.clone());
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

    let internal_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind internal listener");
    let internal_addr = internal_listener.local_addr().expect("internal local addr");
    tokio::spawn(async move {
        let _ = axum::serve(
            internal_listener,
            internal_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    TestServer {
        base_url: format!("http://{addr}"),
        internal_base_url: format!("http://{internal_addr}"),
        client: Client::builder().no_proxy().build().expect("http client"),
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

async fn login_user(srv: &TestServer, username: &str, password: &str) -> AuthResponse {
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
        .expect("login");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json().await.expect("login json")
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
async fn diagnostics_report_sanitize_size_limit_rate_limit_and_prune(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let user = register_user(&srv, "alice_diag_sec").await;
    let endpoint = format!("{}/api/v1/diagnostics/report", srv.base_url);

    // 1. Report containing Bearer token, JWT, refresh_token, and password is sanitized before DB insert.
    //    (Consumes rate-limit slot #1 of DIAGNOSTIC_REPORT_RPM = 6)
    let dirty_req = DiagnosticReportRequest {
        kind: DiagnosticReportKind::ManualBundle,
        occurred_at: Utc::now(),
        client_version: Some("0.3.0".to_owned()),
        platform: Some("linux".to_owned()),
        os_version: Some("Ubuntu Bearer os_secret_tok".to_owned()),
        call_id: None,
        summary: "Auth failure with Bearer secret123 and password=qwerty".to_owned(),
        log_excerpt: concat!(
            "line1 Authorization: Bearer secret123\n",
            "line2 jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig123\n",
            "line3 refresh_token=abc&ok=1 password=qwerty\n",
            r#"line4 {\"refresh_token\":\"rt_live\",\"ok\":true}"#,
            "\n",
            r#"line5 refresh_token=\"rt_live2\" Bearer "tok_123" Bearer \"tok_456\" Basic dXNlcjpwYXNz"#,
        )
        .to_owned(),
        metadata_json: Some(json!({
            "refresh_token": "abc",
            "Bearer meta_key_tok": "meta_plain",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.key_sig": "jwt_key_val",
            "note": "Bearer secret123",
            "ok": true,
        })),
    };
    let resp = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .json(&dirty_req)
        .send()
        .await
        .expect("submit dirty diagnostic report");
    assert_eq!(resp.status(), StatusCode::OK);
    let created: DiagnosticReportResponse = resp.json().await.expect("diagnostic response json");
    assert!(created.id > 0);

    let row = sqlx::query(
        "SELECT os_version, summary, log_excerpt, metadata_json \
         FROM client_diagnostic_reports \
         WHERE id = $1",
    )
    .bind(created.id)
    .fetch_one(&pool)
    .await
    .expect("load diagnostic row");
    let db_os_version: Option<String> = row.try_get("os_version").expect("os_version");
    let db_summary: String = row.try_get("summary").expect("summary");
    let db_excerpt: String = row.try_get("log_excerpt").expect("log_excerpt");
    let db_meta: serde_json::Value = row.try_get("metadata_json").expect("metadata_json");

    assert_eq!(
        db_os_version.as_deref(),
        Some("Ubuntu Bearer [REDACTED]"),
        "os_version must sanitize secrets"
    );
    for secret in [
        "secret123",
        "eyJhbGciOiJIUzI1NiJ9",
        "sig123",
        "qwerty",
        "rt_live",
        "rt_live2",
        "tok_123",
        "tok_456",
        "dXNlcjpwYXNz",
    ] {
        assert!(!db_summary.contains(secret), "summary leaked {secret}");
        assert!(!db_excerpt.contains(secret), "log_excerpt leaked {secret}");
    }
    assert!(
        !db_excerpt.contains("refresh_token=abc"),
        "log_excerpt leaked refresh_token"
    );
    assert!(db_summary.contains("[REDACTED]"));
    assert!(db_excerpt.contains("[REDACTED]"));
    assert!(db_excerpt.contains("&ok=1"));
    assert!(db_excerpt.contains(r#"\"refresh_token\":\"[REDACTED]\""#));
    assert!(db_excerpt.contains(r#"refresh_token=\"[REDACTED]\""#));
    assert!(db_excerpt.contains("Bearer \"[REDACTED]\""));
    assert!(db_excerpt.contains(r#"Bearer \"[REDACTED]\""#));
    assert!(db_excerpt.contains("Basic [REDACTED]"));

    let db_meta_str = db_meta.to_string();
    for leaked in ["meta_key_tok", "key_sig", "secret123", "\"abc\""] {
        assert!(
            !db_meta_str.contains(leaked),
            "metadata_json leaked {leaked}: {db_meta_str}"
        );
    }
    assert_eq!(db_meta["refresh_token"], "[REDACTED]");
    assert_eq!(db_meta["Bearer [REDACTED]"], "meta_plain");
    assert_eq!(db_meta["[REDACTED]"], "jwt_key_val");
    assert_eq!(db_meta["note"], "Bearer [REDACTED]");
    assert_eq!(db_meta["ok"], true);

    // 2. Body > 256 KiB -> 413 Payload Too Large (enforced by DefaultBodyLimit before handler,
    //    so it does not consume a user rate-limit slot).
    let oversized_body = vec![b'a'; MAX_DIAGNOSTIC_REPORT_BODY_BYTES + 1024];
    let resp_413 = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(oversized_body)
        .send()
        .await
        .expect("oversized body request");
    assert_eq!(resp_413.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 3. `log_excerpt` > 128 KiB (inside a <256 KiB JSON body) -> 400 ValidationError (slot #2).
    let long_excerpt_req = DiagnosticReportRequest {
        kind: DiagnosticReportKind::ManualBundle,
        occurred_at: Utc::now(),
        client_version: Some("0.3.0".to_owned()),
        platform: Some("linux".to_owned()),
        os_version: None,
        call_id: None,
        summary: "Too long excerpt".to_owned(),
        log_excerpt: "x".repeat(MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES + 1),
        metadata_json: None,
    };
    let resp_long_log = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .json(&long_excerpt_req)
        .send()
        .await
        .expect("long log_excerpt request");
    assert_eq!(resp_long_log.status(), StatusCode::BAD_REQUEST);
    let err_long: ApiError = resp_long_log.json().await.expect("long log err json");
    assert_eq!(err_long.code, ErrorCode::ValidationError);

    // 4. Empty/whitespace `summary` -> 400 ValidationError (slot #3).
    let empty_summary_req = DiagnosticReportRequest {
        kind: DiagnosticReportKind::ManualBundle,
        occurred_at: Utc::now(),
        client_version: None,
        platform: None,
        os_version: None,
        call_id: None,
        summary: "   ".to_owned(),
        log_excerpt: "some logs".to_owned(),
        metadata_json: None,
    };
    let resp_empty = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .json(&empty_summary_req)
        .send()
        .await
        .expect("empty summary request");
    assert_eq!(resp_empty.status(), StatusCode::BAD_REQUEST);
    let err_empty: ApiError = resp_empty.json().await.expect("empty summary err json");
    assert_eq!(err_empty.code, ErrorCode::ValidationError);

    // 5. Rate limit: consume remaining slots (#4..=#6 of DIAGNOSTIC_REPORT_RPM = 6) -> 200 OK,
    //    then 7th request -> 429 RATE_LIMITED.
    let mut fresh_id = created.id;
    for slot in 4..=DIAGNOSTIC_REPORT_RPM {
        let ok_req = DiagnosticReportRequest {
            kind: DiagnosticReportKind::ManualBundle,
            occurred_at: Utc::now(),
            client_version: Some("0.3.0".to_owned()),
            platform: Some("linux".to_owned()),
            os_version: None,
            call_id: None,
            summary: format!("valid report slot {slot}"),
            log_excerpt: format!("log body {slot}"),
            metadata_json: None,
        };
        let resp_ok = srv
            .client
            .post(&endpoint)
            .bearer_auth(&user.tokens.access_token)
            .json(&ok_req)
            .send()
            .await
            .expect("valid report within rate limit");
        assert_eq!(
            resp_ok.status(),
            StatusCode::OK,
            "slot {slot} should succeed under DIAGNOSTIC_REPORT_RPM={DIAGNOSTIC_REPORT_RPM}"
        );
        let parsed: DiagnosticReportResponse = resp_ok.json().await.expect("ok report json");
        fresh_id = parsed.id;
    }

    let limited_req = DiagnosticReportRequest {
        kind: DiagnosticReportKind::ManualBundle,
        occurred_at: Utc::now(),
        client_version: Some("0.3.0".to_owned()),
        platform: Some("linux".to_owned()),
        os_version: None,
        call_id: None,
        summary: "over rate limit".to_owned(),
        log_excerpt: "log".to_owned(),
        metadata_json: None,
    };
    let resp_429 = srv
        .client
        .post(&endpoint)
        .bearer_auth(&user.tokens.access_token)
        .json(&limited_req)
        .send()
        .await
        .expect("rate-limited diagnostic report");
    assert_eq!(resp_429.status(), StatusCode::TOO_MANY_REQUESTS);
    let err_429: ApiError = resp_429.json().await.expect("429 err json");
    assert_eq!(err_429.code, ErrorCode::RateLimited);

    // 6. Retention pruning: reports older than 30 days are removed, fresh reports survive.
    sqlx::query(
        "UPDATE client_diagnostic_reports \
         SET received_at = now() - interval '31 days' \
         WHERE id = $1",
    )
    .bind(created.id)
    .execute(&pool)
    .await
    .expect("backdate report");

    let pruned = prune_old_diagnostic_reports(&pool)
        .await
        .expect("prune old diagnostic reports");
    assert_eq!(pruned, 1);

    let old_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM client_diagnostic_reports WHERE id = $1)")
            .bind(created.id)
            .fetch_one(&pool)
            .await
            .expect("check old report");
    let fresh_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM client_diagnostic_reports WHERE id = $1)")
            .bind(fresh_id)
            .fetch_one(&pool)
            .await
            .expect("check fresh report");
    assert!(!old_exists);
    assert!(fresh_exists);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn admin_telemetry_events_filters_pagination_rbac_and_v020_compat(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let _admin_id = seed_admin(&pool, "admin_obs_ev", "AdminObsPass123!").await;
    let admin = login_user(&srv, "admin_obs_ev", "AdminObsPass123!").await;
    let alice = register_user(&srv, "alice_obs_ev").await;
    let bob = register_user(&srv, "bob_obs_ev").await;

    let now = Utc::now();
    let call_a = Uuid::new_v4();
    let call_b = Uuid::new_v4();

    // 1. v0.2.0 backward-compatibility: raw JSON payload without the new optional columns.
    let legacy_json = json!({
        "events": [
            {
                "kind": "call_sample",
                "occurred_at": now.to_rfc3339(),
                "rtt_ms": 35,
                "jitter_ms": 4,
                "packet_loss_pct": 0.5,
                "client_version": "0.2.0",
                "platform": "linux"
            }
        ]
    });
    let legacy_resp = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&alice.tokens.access_token)
        .json(&legacy_json)
        .send()
        .await
        .expect("v0.2.0 telemetry batch");
    assert_eq!(legacy_resp.status(), StatusCode::OK);
    let legacy_body: TelemetryBatchResponse = legacy_resp.json().await.expect("legacy json");
    assert_eq!(legacy_body.accepted, 1);

    // 2. Extended Stage 2.1 events from Alice and Bob across multiple kinds/platforms/versions.
    let alice_batch = TelemetryBatchRequest {
        events: vec![
            TelemetryEventInput {
                kind: TelemetryEventKind::AuthError,
                occurred_at: now,
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("session_revoked".to_owned()),
                client_version: Some("0.3.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: None,
                session_id: Some("sess-alice-1".to_owned()),
                os_version: Some("Ubuntu 24.04".to_owned()),
                detail: Some("token rejected Bearer secret_leak".to_owned()),
                metrics_json: Some(json!({"attempt": 1})),
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::AudioGlitch,
                occurred_at: now,
                rtt_ms: Some(48),
                jitter_ms: Some(9),
                packet_loss_pct: Some(1.2),
                message_e2e_ms: None,
                error_code: Some("playout_underrun".to_owned()),
                client_version: Some("0.3.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: Some(call_a),
                session_id: Some("sess-alice-1".to_owned()),
                os_version: Some("Ubuntu 24.04".to_owned()),
                detail: Some("playout underrun spike".to_owned()),
                metrics_json: Some(json!({"underruns": 3})),
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::ScreenShareEvent,
                occurred_at: now,
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: None,
                client_version: Some("0.3.0".to_owned()),
                platform: Some("linux".to_owned()),
                call_id: Some(call_a),
                session_id: Some("sess-alice-1".to_owned()),
                os_version: Some("Ubuntu 24.04".to_owned()),
                detail: Some("started".to_owned()),
                metrics_json: Some(json!({"fps": 60, "hw": true})),
            },
        ],
    };
    let resp_alice = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&alice.tokens.access_token)
        .json(&alice_batch)
        .send()
        .await
        .expect("alice telemetry");
    assert_eq!(resp_alice.status(), StatusCode::OK);

    let bob_batch = TelemetryBatchRequest {
        events: vec![
            TelemetryEventInput {
                kind: TelemetryEventKind::ScreenShareEvent,
                occurred_at: now,
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("win_screen_capture_failed".to_owned()),
                client_version: Some("0.3.1".to_owned()),
                platform: Some("windows".to_owned()),
                call_id: Some(call_b),
                session_id: Some("sess-bob-1".to_owned()),
                os_version: Some("Windows 11".to_owned()),
                detail: Some("DXGI capture error".to_owned()),
                metrics_json: Some(json!({"codec": "vp9"})),
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::CallSample,
                occurred_at: now,
                rtt_ms: Some(25),
                jitter_ms: Some(2),
                packet_loss_pct: Some(0.0),
                message_e2e_ms: None,
                error_code: None,
                client_version: Some("0.3.1".to_owned()),
                platform: Some("windows".to_owned()),
                call_id: Some(call_b),
                session_id: Some("sess-bob-1".to_owned()),
                os_version: Some("Windows 11".to_owned()),
                detail: None,
                metrics_json: Some(json!({"transport": "udp"})),
            },
        ],
    };
    let resp_bob = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&bob.tokens.access_token)
        .json(&bob_batch)
        .send()
        .await
        .expect("bob telemetry");
    assert_eq!(resp_bob.status(), StatusCode::OK);

    // 3. RBAC: non-admin receives 403 Forbidden.
    let non_admin_resp = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry/events", srv.base_url))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("non-admin telemetry events");
    assert_eq!(non_admin_resp.status(), StatusCode::FORBIDDEN);

    // 4. Filter checks: hours, kind, username, user_id, call_id, platform, client_version, error_only.
    let by_kind: AdminTelemetryEventsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/telemetry/events?hours=24&kind=auth_error",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("filter by kind")
        .json()
        .await
        .expect("kind json");
    assert_eq!(by_kind.events.len(), 1);
    assert_eq!(by_kind.events[0].username, "alice_obs_ev");
    assert_eq!(
        by_kind.events[0].session_id.as_deref(),
        Some("sess-alice-1")
    );
    assert_eq!(
        by_kind.events[0].os_version.as_deref(),
        Some("Ubuntu 24.04")
    );
    assert!(
        by_kind.events[0]
            .detail
            .as_deref()
            .is_some_and(|d| !d.contains("secret_leak") && d.contains("[REDACTED]"))
    );

    let by_call: AdminTelemetryEventsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/telemetry/events?call_id={call_a}",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("filter by call_id")
        .json()
        .await
        .expect("call_id json");
    assert_eq!(by_call.events.len(), 2);
    assert!(by_call.events.iter().all(|e| e.call_id == Some(call_a)));

    let by_user_and_platform: AdminTelemetryEventsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/telemetry/events?user_id={}&platform=windows&client_version=0.3.1",
            srv.base_url, bob.user.id
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("filter by user_id/platform/version")
        .json()
        .await
        .expect("user/platform json");
    assert_eq!(by_user_and_platform.events.len(), 2);
    assert!(
        by_user_and_platform
            .events
            .iter()
            .all(|e| e.user_id == bob.user.id && e.platform.as_deref() == Some("windows"))
    );

    let by_username: AdminTelemetryEventsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/telemetry/events?username=ALICE_OBS_EV",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("filter by username")
        .json()
        .await
        .expect("username json");
    assert_eq!(by_username.events.len(), 4);

    let errors_only: AdminTelemetryEventsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/telemetry/events?error_only=true",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("filter error_only")
        .json()
        .await
        .expect("error_only json");
    // auth_error + audio_glitch + bob's screen_share_event (has error_code) = 3 events.
    assert_eq!(errors_only.events.len(), 3);
    assert!(
        errors_only
            .events
            .iter()
            .all(|e| e.kind != "call_sample" && e.error_code.is_some())
    );

    // 5. Keyset pagination (`limit=2` + `cursor=next_cursor`) covers all 6 events in descending id order.
    let mut collected_ids = Vec::new();
    let mut cursor: Option<i64> = None;
    let mut pages = 0usize;
    loop {
        let url = match cursor {
            Some(c) => format!(
                "{}/api/v1/admin/telemetry/events?hours=24&limit=2&cursor={c}",
                srv.base_url
            ),
            None => format!(
                "{}/api/v1/admin/telemetry/events?hours=24&limit=2",
                srv.base_url
            ),
        };
        let page: AdminTelemetryEventsResponse = srv
            .client
            .get(&url)
            .bearer_auth(&admin.tokens.access_token)
            .send()
            .await
            .expect("paginated events")
            .json()
            .await
            .expect("page json");
        pages += 1;
        assert!(page.events.len() <= 2);
        collected_ids.extend(page.events.iter().map(|e| e.id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(collected_ids.len(), 6);
    assert!(collected_ids.windows(2).all(|w| w[0] > w[1]));

    // 6. Legacy `admin_telemetry_summary` keeps `recent_errors` restricted to v0.2.0 kinds
    //    (`ws_error`, `rtc_error`, `upload_error`), while `admin_telemetry_events` includes
    //    `auth_error` / `update_error` and sanitizes `session_id`, `os_version`, `error_code`,
    //    and JSON keys/values in `metrics_json`.
    let compat_and_sanitize_batch = TelemetryBatchRequest {
        events: vec![
            TelemetryEventInput {
                kind: TelemetryEventKind::WsError,
                occurred_at: now,
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("ws_err ticket=ec_tok".to_owned()),
                client_version: Some("0.3.1".to_owned()),
                platform: Some("windows".to_owned()),
                call_id: None,
                session_id: Some("sess Bearer sid_tok".to_owned()),
                os_version: Some("Win password=os_pw".to_owned()),
                detail: Some("ws error detail".to_owned()),
                metrics_json: Some(json!({
                    "refresh_token": "metric_rt",
                    "Bearer metric_key_tok": "ok_val",
                })),
            },
            TelemetryEventInput {
                kind: TelemetryEventKind::UpdateError,
                occurred_at: now,
                rtt_ms: None,
                jitter_ms: None,
                packet_loss_pct: None,
                message_e2e_ms: None,
                error_code: Some("manifest_sig_invalid".to_owned()),
                client_version: Some("0.3.1".to_owned()),
                platform: Some("windows".to_owned()),
                call_id: None,
                session_id: Some("sess-bob-2".to_owned()),
                os_version: Some("Windows 11".to_owned()),
                detail: Some("signature verification failed".to_owned()),
                metrics_json: None,
            },
        ],
    };
    let resp_compat = srv
        .client
        .post(format!("{}/api/v1/telemetry", srv.base_url))
        .bearer_auth(&bob.tokens.access_token)
        .json(&compat_and_sanitize_batch)
        .send()
        .await
        .expect("bob compat/sanitize telemetry");
    assert_eq!(resp_compat.status(), StatusCode::OK);

    let summary: AdminTelemetrySummaryDto = srv
        .client
        .get(format!("{}/api/v1/admin/telemetry?hours=24", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("admin telemetry summary")
        .json()
        .await
        .expect("summary json");
    assert_eq!(summary.ws_errors, 1);
    assert_eq!(summary.recent_errors.len(), 1);
    assert_eq!(summary.recent_errors[0].kind, TelemetryEventKind::WsError);
    assert_eq!(
        summary.recent_errors[0].error_code.as_deref(),
        Some("ws_err ticket=[REDACTED]")
    );

    let all_errors: AdminTelemetryEventsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/telemetry/events?hours=24&error_only=true",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("all error events")
        .json()
        .await
        .expect("all error events json");
    assert!(all_errors.events.iter().any(|e| e.kind == "auth_error"));
    assert!(all_errors.events.iter().any(|e| e.kind == "update_error"));
    let ws_ev = all_errors
        .events
        .iter()
        .find(|e| e.kind == "ws_error")
        .expect("ws_error event present");
    assert_eq!(ws_ev.session_id.as_deref(), Some("sess Bearer [REDACTED]"));
    assert_eq!(ws_ev.os_version.as_deref(), Some("Win password=[REDACTED]"));
    assert_eq!(
        ws_ev.error_code.as_deref(),
        Some("ws_err ticket=[REDACTED]")
    );
    let ws_metrics = ws_ev.metrics_json.as_ref().expect("ws metrics_json");
    let ws_metrics_str = ws_metrics.to_string();
    assert!(!ws_metrics_str.contains("metric_rt"));
    assert!(!ws_metrics_str.contains("metric_key_tok"));
    assert_eq!(ws_metrics["refresh_token"], "[REDACTED]");
    assert_eq!(ws_metrics["Bearer [REDACTED]"], "ok_val");
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn admin_diagnostics_list_detail_rbac_and_request_id(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let _admin_id = seed_admin(&pool, "admin_diag_view", "AdminDiagPass123!").await;
    let admin = login_user(&srv, "admin_diag_view", "AdminDiagPass123!").await;
    let alice = register_user(&srv, "alice_diag_view").await;
    let bob = register_user(&srv, "bob_diag_view").await;

    let call_id = Uuid::new_v4();
    let crash_log = "panic at call_fsm.rs:42\nstack frame 1\nstack frame 2";
    let manual_log = "manual diagnostic excerpt from bob";

    let crash_resp: DiagnosticReportResponse = srv
        .client
        .post(format!("{}/api/v1/diagnostics/report", srv.base_url))
        .bearer_auth(&alice.tokens.access_token)
        .json(&DiagnosticReportRequest {
            kind: DiagnosticReportKind::Crash,
            occurred_at: Utc::now(),
            client_version: Some("0.3.0".to_owned()),
            platform: Some("linux".to_owned()),
            os_version: Some("Ubuntu 24.04".to_owned()),
            call_id: Some(call_id),
            summary: "Media worker crashed".to_owned(),
            log_excerpt: crash_log.to_owned(),
            metadata_json: Some(json!({"arch": "x86_64"})),
        })
        .send()
        .await
        .expect("submit crash report")
        .json()
        .await
        .expect("crash report json");

    let manual_resp: DiagnosticReportResponse = srv
        .client
        .post(format!("{}/api/v1/diagnostics/report", srv.base_url))
        .bearer_auth(&bob.tokens.access_token)
        .json(&DiagnosticReportRequest {
            kind: DiagnosticReportKind::ManualBundle,
            occurred_at: Utc::now(),
            client_version: Some("0.3.0".to_owned()),
            platform: Some("windows".to_owned()),
            os_version: Some("Windows 11".to_owned()),
            call_id: None,
            summary: "Audio stutter report".to_owned(),
            log_excerpt: manual_log.to_owned(),
            metadata_json: None,
        })
        .send()
        .await
        .expect("submit manual report")
        .json()
        .await
        .expect("manual report json");

    // 1. RBAC: non-admin receives 403 on list and detail.
    let list_403 = srv
        .client
        .get(format!("{}/api/v1/admin/diagnostics", srv.base_url))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("non-admin list diagnostics");
    assert_eq!(list_403.status(), StatusCode::FORBIDDEN);

    let detail_403 = srv
        .client
        .get(format!(
            "{}/api/v1/admin/diagnostics/{}",
            srv.base_url, crash_resp.id
        ))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("non-admin detail diagnostics");
    assert_eq!(detail_403.status(), StatusCode::FORBIDDEN);

    // 2. Admin list filters (`kind`, `call_id`, `username`) and `log_excerpt_bytes`.
    let filtered_crash: AdminDiagnosticReportsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/diagnostics?kind=crash&call_id={call_id}&username=alice_diag_view",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("filtered diagnostics")
        .json()
        .await
        .expect("filtered diagnostics json");
    assert_eq!(filtered_crash.reports.len(), 1);
    let summary_item = &filtered_crash.reports[0];
    assert_eq!(summary_item.id, crash_resp.id);
    assert_eq!(summary_item.kind, DiagnosticReportKind::Crash);
    assert_eq!(summary_item.call_id, Some(call_id));
    assert_eq!(summary_item.username, "alice_diag_view");
    assert_eq!(summary_item.log_excerpt_bytes, crash_log.len());

    let filtered_bob: AdminDiagnosticReportsResponse = srv
        .client
        .get(format!(
            "{}/api/v1/admin/diagnostics?kind=manual_bundle&username=bob_diag_view",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("filtered bob diagnostics")
        .json()
        .await
        .expect("filtered bob json");
    assert_eq!(filtered_bob.reports.len(), 1);
    assert_eq!(filtered_bob.reports[0].id, manual_resp.id);
    assert_eq!(filtered_bob.reports[0].log_excerpt_bytes, manual_log.len());

    // 3. Admin detail returns full `log_excerpt`; unknown id returns 404 NOT_FOUND.
    let detail: AdminDiagnosticReportDetailDto = srv
        .client
        .get(format!(
            "{}/api/v1/admin/diagnostics/{}",
            srv.base_url, crash_resp.id
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("detail diagnostic")
        .json()
        .await
        .expect("detail json");
    assert_eq!(detail.id, crash_resp.id);
    assert_eq!(detail.log_excerpt, crash_log);
    assert_eq!(detail.summary, "Media worker crashed");

    let missing = srv
        .client
        .get(format!(
            "{}/api/v1/admin/diagnostics/999999999",
            srv.base_url
        ))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("missing diagnostic");
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let missing_err: ApiError = missing.json().await.expect("404 json");
    assert_eq!(missing_err.code, ErrorCode::NotFound);

    // 4. `x-request-id`: generated UUID when absent or invalid, echoed verbatim when valid,
    //    on both public (`build_router`) and internal (`build_internal_router`) routers.
    let auto_id_resp = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .send()
        .await
        .expect("healthz without x-request-id");
    assert_eq!(auto_id_resp.status(), StatusCode::OK);
    let generated_id = auto_id_resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .expect("generated x-request-id header");
    assert!(
        Uuid::parse_str(generated_id).is_ok(),
        "expected UUID x-request-id, got {generated_id}"
    );

    let echoed_resp = srv
        .client
        .get(format!("{}/api/v1/admin/diagnostics", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .header("x-request-id", "req-test-123")
        .send()
        .await
        .expect("diagnostics with x-request-id");
    assert_eq!(echoed_resp.status(), StatusCode::OK);
    assert_eq!(
        echoed_resp
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok()),
        Some("req-test-123")
    );

    let invalid_space_resp = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .header("x-request-id", "x call_id=abc")
        .send()
        .await
        .expect("healthz with invalid spaced x-request-id");
    assert_eq!(invalid_space_resp.status(), StatusCode::OK);
    let replaced_space_id = invalid_space_resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .expect("replaced x-request-id header");
    assert_ne!(replaced_space_id, "x call_id=abc");
    assert!(
        Uuid::parse_str(replaced_space_id).is_ok(),
        "expected UUID replacement for invalid x-request-id, got {replaced_space_id}"
    );

    let too_long_id = "a".repeat(129);
    let invalid_long_resp = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .header("x-request-id", &too_long_id)
        .send()
        .await
        .expect("healthz with oversized x-request-id");
    assert_eq!(invalid_long_resp.status(), StatusCode::OK);
    let replaced_long_id = invalid_long_resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .expect("replaced oversized x-request-id header");
    assert_ne!(replaced_long_id, too_long_id);
    assert!(
        Uuid::parse_str(replaced_long_id).is_ok(),
        "expected UUID replacement for oversized x-request-id, got {replaced_long_id}"
    );

    // Internal router (`build_internal_router`) enforces the same `x-request-id` invariant.
    let internal_bad_resp = srv
        .client
        .get(format!(
            "{}/internal/livekit/webhook",
            srv.internal_base_url
        ))
        .header("x-request-id", "x call_id=abc")
        .send()
        .await
        .expect("internal router with invalid x-request-id");
    let internal_replaced_id = internal_bad_resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .expect("internal replaced x-request-id header");
    assert!(
        Uuid::parse_str(internal_replaced_id).is_ok(),
        "expected UUID replacement on internal router, got {internal_replaced_id}"
    );

    let internal_good_resp = srv
        .client
        .get(format!(
            "{}/internal/livekit/webhook",
            srv.internal_base_url
        ))
        .header("x-request-id", "internal.req:1-2_3")
        .send()
        .await
        .expect("internal router with valid x-request-id");
    assert_eq!(
        internal_good_resp
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok()),
        Some("internal.req:1-2_3")
    );
}
