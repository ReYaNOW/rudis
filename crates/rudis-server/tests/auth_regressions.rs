//! Regression tests for auth TOCTOU fixes (`routes_auth.rs`).
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test auth_regressions -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode};
use rudis_proto::{
    ApiError, AuthResponse, ErrorCode, GuestLoginRequest, LoginRequest, UpgradeGuestRequest,
};
use rudis_server::auth::hash_password;
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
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
        Arc::new(NoopLiveKitClient { healthy: true }),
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

async fn seed_registered_user(pool: &PgPool, username: &str, password: &str) -> Uuid {
    let id = Uuid::new_v4();
    let hash = hash_password(password.to_owned())
        .await
        .expect("hash password");
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
         VALUES ($1, $2, $3, $4, 'registered', FALSE)",
    )
    .bind(id)
    .bind(username)
    .bind("Test User")
    .bind(&hash)
    .execute(pool)
    .await
    .expect("seed user");
    id
}

async fn wait_for_lock_waiter(pool: &PgPool, query_substring: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let pattern = format!("%{query_substring}%");
    while Instant::now() < deadline {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() \
                   AND pid <> pg_backend_pid() \
                   AND wait_event_type = 'Lock' \
                   AND query ILIKE $1 \
             )",
        )
        .bind(&pattern)
        .fetch_one(pool)
        .await
        .expect("pg_stat_activity");
        if waiting {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    type PgActivityRow = (
        i32,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let active: Vec<PgActivityRow> = sqlx::query_as(
        "SELECT pid, state, wait_event_type, wait_event, query \
             FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid()",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    panic!(
        "timed out waiting for lock waiter matching {query_substring:?}; pg_stat_activity={active:?}"
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn login_rechecks_disabled_at_under_for_share_after_password_verify(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let user_id = seed_registered_user(&pool, "alice_toctou_dis", "correct-password-123").await;

    // Hold FOR UPDATE on the user row and set disabled_at, without committing yet.
    // `login`'s initial unlocked SELECT sees disabled_at IS NULL, runs Argon2id,
    // and then must block on `FOR SHARE` until this transaction commits.
    let mut admin_tx = pool.begin().await.expect("begin admin tx");
    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(&mut *admin_tx)
        .await
        .expect("disable user in tx");

    let client = srv.client.clone();
    let url = format!("{}/api/v1/auth/login", srv.base_url);
    let login_task = tokio::spawn(async move {
        client
            .post(&url)
            .json(&LoginRequest {
                username: "alice_toctou_dis".to_owned(),
                password: "correct-password-123".to_owned(),
                device_label: "linux-desktop".to_owned(),
            })
            .send()
            .await
            .expect("send login")
    });

    // Wait until `login` finishes initial SELECT + Argon2id and blocks on `FOR SHARE`.
    wait_for_lock_waiter(&pool, "FROM users WHERE id = $1 FOR SHARE").await;
    admin_tx.commit().await.expect("commit admin disable");

    let resp = login_task.await.expect("join login");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let err: ApiError = resp.json().await.expect("parse error");
    assert_eq!(err.code, ErrorCode::UserDisabled);

    let session_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .expect("count sessions");
    assert_eq!(session_count, 0);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn login_rechecks_deleted_at_under_for_share_after_password_verify(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let user_id = seed_registered_user(&pool, "alice_toctou_del", "correct-password-123").await;

    let mut admin_tx = pool.begin().await.expect("begin admin tx");
    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(&mut *admin_tx)
        .await
        .expect("delete user in tx");

    let client = srv.client.clone();
    let url = format!("{}/api/v1/auth/login", srv.base_url);
    let login_task = tokio::spawn(async move {
        client
            .post(&url)
            .json(&LoginRequest {
                username: "alice_toctou_del".to_owned(),
                password: "correct-password-123".to_owned(),
                device_label: "linux-desktop".to_owned(),
            })
            .send()
            .await
            .expect("send login")
    });

    wait_for_lock_waiter(&pool, "FROM users WHERE id = $1 FOR SHARE").await;
    admin_tx.commit().await.expect("commit admin delete");

    let resp = login_task.await.expect("join login");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let err: ApiError = resp.json().await.expect("parse error");
    assert_eq!(err.code, ErrorCode::InvalidCredentials);

    let session_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .expect("count sessions");
    assert_eq!(session_count, 0);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn upgrade_me_rejects_user_disabled_during_password_hash(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;

    let guest_resp = srv
        .client
        .post(format!("{}/api/v1/auth/guest", srv.base_url))
        .json(&GuestLoginRequest {
            display_name: "Guest One".to_owned(),
            device_label: "linux-desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("guest login");
    assert_eq!(guest_resp.status(), StatusCode::CREATED);
    let guest: AuthResponse = guest_resp.json().await.expect("parse guest");

    let mut admin_tx = pool.begin().await.expect("begin admin tx");
    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(guest.user.id)
        .execute(&mut *admin_tx)
        .await
        .expect("disable guest in tx");

    let client = srv.client.clone();
    let url = format!("{}/api/v1/me/upgrade", srv.base_url);
    let access_token = guest.tokens.access_token.clone();
    let upgrade_task = tokio::spawn(async move {
        client
            .post(&url)
            .bearer_auth(&access_token)
            .json(&UpgradeGuestRequest {
                username: "upgraded_guest".to_owned(),
                password: "valid-password-123".to_owned(),
                display_name: None,
            })
            .send()
            .await
            .expect("send upgrade")
    });

    wait_for_lock_waiter(
        &pool,
        "FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .await;
    admin_tx.commit().await.expect("commit admin disable");

    let resp = upgrade_task.await.expect("join upgrade");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let err: ApiError = resp.json().await.expect("parse error");
    assert_eq!(err.code, ErrorCode::UserDisabled);

    let kind: String = sqlx::query_scalar("SELECT kind FROM users WHERE id = $1")
        .bind(guest.user.id)
        .fetch_one(&pool)
        .await
        .expect("fetch kind");
    assert_eq!(kind, "guest");
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn upgrade_me_rejects_already_registered_user_with_conflict(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;

    let guest_resp = srv
        .client
        .post(format!("{}/api/v1/auth/guest", srv.base_url))
        .json(&GuestLoginRequest {
            display_name: "Guest Repeat".to_owned(),
            device_label: "linux-desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("guest login");
    assert_eq!(guest_resp.status(), StatusCode::CREATED);
    let guest: AuthResponse = guest_resp.json().await.expect("parse guest");

    let first = srv
        .client
        .post(format!("{}/api/v1/me/upgrade", srv.base_url))
        .bearer_auth(&guest.tokens.access_token)
        .json(&UpgradeGuestRequest {
            username: "upgraded_once".to_owned(),
            password: "valid-password-123".to_owned(),
            display_name: Some("Upgraded Once".to_owned()),
        })
        .send()
        .await
        .expect("first upgrade");
    assert_eq!(first.status(), StatusCode::OK);

    let second = srv
        .client
        .post(format!("{}/api/v1/me/upgrade", srv.base_url))
        .bearer_auth(&guest.tokens.access_token)
        .json(&UpgradeGuestRequest {
            username: "upgraded_twice".to_owned(),
            password: "valid-password-123".to_owned(),
            display_name: None,
        })
        .send()
        .await
        .expect("second upgrade");
    assert_eq!(second.status(), StatusCode::CONFLICT);
    let err: ApiError = second.json().await.expect("parse error");
    assert_eq!(err.code, ErrorCode::Conflict);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn upgrade_me_rejects_session_revoked_during_password_hash(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;

    let guest_resp = srv
        .client
        .post(format!("{}/api/v1/auth/guest", srv.base_url))
        .json(&GuestLoginRequest {
            display_name: "Guest Revoked".to_owned(),
            device_label: "linux-desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("guest login");
    assert_eq!(guest_resp.status(), StatusCode::CREATED);
    let guest: AuthResponse = guest_resp.json().await.expect("parse guest");

    // Mark the session token generation as already used so `AuthUser` does not block on
    // `UPDATE sessions SET new_token_used = TRUE` before `upgrade_me` reaches Argon2id and
    // `SELECT ... FROM users ... FOR UPDATE`.
    sqlx::query("UPDATE sessions SET new_token_used = TRUE WHERE id = $1")
        .bind(guest.tokens.session_id)
        .execute(&pool)
        .await
        .expect("mark session token used");

    // Hold FOR UPDATE on the user row and revoke the session in the same transaction.
    let mut admin_tx = pool.begin().await.expect("begin admin tx");
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(guest.user.id)
        .fetch_one(&mut *admin_tx)
        .await
        .expect("lock user");
    sqlx::query("UPDATE sessions SET revoked_at = now() WHERE id = $1")
        .bind(guest.tokens.session_id)
        .execute(&mut *admin_tx)
        .await
        .expect("revoke session in tx");

    let client = srv.client.clone();
    let url = format!("{}/api/v1/me/upgrade", srv.base_url);
    let access_token = guest.tokens.access_token.clone();
    let upgrade_task = tokio::spawn(async move {
        client
            .post(&url)
            .bearer_auth(&access_token)
            .json(&UpgradeGuestRequest {
                username: "upgraded_revoked".to_owned(),
                password: "valid-password-123".to_owned(),
                display_name: None,
            })
            .send()
            .await
            .expect("send upgrade")
    });

    wait_for_lock_waiter(
        &pool,
        "FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .await;
    admin_tx.commit().await.expect("commit session revoke");

    let resp = upgrade_task.await.expect("join upgrade");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let err: ApiError = resp.json().await.expect("parse error");
    assert_eq!(err.code, ErrorCode::Unauthorized);

    let kind: String = sqlx::query_scalar("SELECT kind FROM users WHERE id = $1")
        .bind(guest.user.id)
        .fetch_one(&pool)
        .await
        .expect("fetch kind");
    assert_eq!(kind, "guest");
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn upgrade_me_enforces_auth_ip_rate_limit(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;

    let guest_resp = srv
        .client
        .post(format!("{}/api/v1/auth/guest", srv.base_url))
        .json(&GuestLoginRequest {
            display_name: "Guest RL".to_owned(),
            device_label: "linux-desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("guest login");
    assert_eq!(guest_resp.status(), StatusCode::CREATED);
    let guest: AuthResponse = guest_resp.json().await.expect("parse guest");

    let mut hit_rate_limit = false;
    for _ in 0..12 {
        let resp = srv
            .client
            .post(format!("{}/api/v1/me/upgrade", srv.base_url))
            .bearer_auth(&guest.tokens.access_token)
            .json(&UpgradeGuestRequest {
                username: "rl_user".to_owned(),
                password: "short".to_owned(),
                display_name: None,
            })
            .send()
            .await
            .expect("send upgrade");
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            let err: ApiError = resp.json().await.expect("parse error");
            assert_eq!(err.code, ErrorCode::RateLimited);
            hit_rate_limit = true;
            break;
        }
    }
    assert!(
        hit_rate_limit,
        "expected upgrade_me to enforce IP rate limit"
    );
}
