//! Integration tests for `rudis-server` auth, sessions, rate-limit, and admin routes.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::future::BoxFuture;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use reqwest::{Client, StatusCode};
use rudis_proto::{
    AdminOverviewDto, AdminSettingsDto, ApiError, AuthResponse, AuthTokensDto, CreateInviteRequest,
    CreateInviteResponse, DependencyStatus, ErrorCode, GuestLoginRequest, InviteDto, LoginRequest,
    ReadyResponse, RefreshRequest, RegisterRequest, RotateStaticInviteResponse, ServerInfoDto,
    ServerWsFrame, UpdateAdminSettingsRequest, UpdateAdminUserRequest, UpdateProfileRequest,
    UpgradeGuestRequest, UserDto, UserKind, UserSummaryDto,
};
use rudis_server::auth::{AccessClaims, hash_password};
use rudis_server::config::{
    CryptoKeys, EventHub, IpCidr, LiveKitClient, NoopEventHub, NoopLiveKitClient, ServerConfig,
    init_crypto_provider,
};
use rudis_server::{AppState, bootstrap_db, build_router};
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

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

struct TestServer {
    base_url: String,
    client: Client,
    keys: Arc<CryptoKeys>,
    static_invite: String,
}

#[derive(Default)]
struct RecordingLiveKit {
    healthy: bool,
    removed: Mutex<Vec<(String, String)>>,
    deleted: Mutex<Vec<String>>,
}

impl LiveKitClient for RecordingLiveKit {
    fn is_healthy(&self) -> BoxFuture<'_, bool> {
        let h = self.healthy;
        Box::pin(async move { h })
    }

    fn remove_participant<'a>(
        &'a self,
        room: &'a str,
        identity: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.removed
            .lock()
            .expect("lock")
            .push((room.to_owned(), identity.to_owned()));
        Box::pin(async { Ok(()) })
    }

    fn delete_room<'a>(&'a self, room: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.deleted.lock().expect("lock").push(room.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn list_participants<'a>(
        &'a self,
        _room: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[derive(Default)]
struct RecordingEvents {
    chat_events: Mutex<Vec<(Uuid, ServerWsFrame)>>,
    removed_members: Mutex<Vec<(Uuid, Uuid)>>,
    revoked_sessions: Mutex<Vec<(Uuid, Vec<Uuid>)>>,
}

impl EventHub for RecordingEvents {
    fn publish_chat_event(&self, chat_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        self.chat_events
            .lock()
            .expect("lock")
            .push((chat_id, frame));
        Box::pin(async {})
    }

    fn publish_user_event(&self, _user_id: Uuid, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn add_chat_member(&self, _chat_id: Uuid, _user_id: Uuid) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn remove_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> BoxFuture<'_, ()> {
        self.removed_members
            .lock()
            .expect("lock")
            .push((chat_id, user_id));
        Box::pin(async {})
    }

    fn revoke_sessions(&self, user_id: Uuid, session_ids: Vec<Uuid>) -> BoxFuture<'_, ()> {
        self.revoked_sessions
            .lock()
            .expect("lock")
            .push((user_id, session_ids));
        Box::pin(async {})
    }
}

async fn spawn_server(
    pool: PgPool,
    trusted_proxy_cidrs: Vec<IpCidr>,
    livekit: Arc<dyn LiveKitClient>,
    events: Arc<dyn EventHub>,
) -> TestServer {
    init_crypto_provider();
    let cfg = ServerConfig::for_test([0x5Au8; 32], trusted_proxy_cidrs);
    let state = AppState::new(pool.clone(), cfg, livekit, events).expect("app state");
    bootstrap_db(&pool, &state.keys)
        .await
        .expect("bootstrap_db");
    // Second call must be idempotent and preserve the static invite code.
    bootstrap_db(&pool, &state.keys)
        .await
        .expect("idempotent bootstrap_db");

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

    let keys = Arc::clone(&state.keys);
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
        keys,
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

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn register_guest_login_upgrade_flow(pool: PgPool) {
    let srv = spawn_server(
        pool,
        Vec::new(),
        Arc::new(NoopLiveKitClient::degraded()),
        Arc::new(NoopEventHub),
    )
    .await;

    // Health, readiness (LiveKit degraded -> still 200), and server info.
    let health = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .send()
        .await
        .expect("healthz");
    assert_eq!(health.status(), StatusCode::OK);

    let ready_resp = srv
        .client
        .get(format!("{}/readyz", srv.base_url))
        .send()
        .await
        .expect("readyz");
    assert_eq!(ready_resp.status(), StatusCode::OK);
    let ready: ReadyResponse = ready_resp.json().await.expect("ready json");
    assert_eq!(ready.postgres, DependencyStatus::Ok);
    assert_eq!(ready.livekit, DependencyStatus::Degraded);

    let info: ServerInfoDto = srv
        .client
        .get(format!("{}/api/v1/server/info", srv.base_url))
        .send()
        .await
        .expect("info")
        .json()
        .await
        .expect("info json");
    assert!(info.require_invite_code);
    assert!(info.allow_guest_join);

    // Register with static invite code.
    let reg_resp = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "Alice_01".to_owned(),
            display_name: "Alice".to_owned(),
            password: "correct-horse-battery".to_owned(),
            device_label: "Linux Desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register");
    assert_eq!(reg_resp.status(), StatusCode::CREATED);
    let reg: AuthResponse = reg_resp.json().await.expect("reg json");
    assert_eq!(reg.user.username.as_deref(), Some("alice_01"));
    assert_eq!(reg.user.kind, UserKind::Registered);

    // Login with registered credentials.
    let login_resp = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "alice_01".to_owned(),
            password: "correct-horse-battery".to_owned(),
            device_label: "Laptop".to_owned(),
        })
        .send()
        .await
        .expect("login");
    assert_eq!(login_resp.status(), StatusCode::OK);
    let logged: AuthResponse = login_resp.json().await.expect("login json");
    assert_eq!(logged.user.id, reg.user.id);

    // Guest login + PATCH /me + POST /me/upgrade + GET /users + logout.
    let guest_resp = srv
        .client
        .post(format!("{}/api/v1/auth/guest", srv.base_url))
        .json(&GuestLoginRequest {
            display_name: "Temp Guest".to_owned(),
            device_label: "Browser".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("guest");
    assert_eq!(guest_resp.status(), StatusCode::CREATED);
    let guest: AuthResponse = guest_resp.json().await.expect("guest json");
    assert_eq!(guest.user.kind, UserKind::Guest);
    assert!(guest.user.username.is_none());

    let patched: UserDto = srv
        .client
        .patch(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(&guest.tokens.access_token)
        .json(&UpdateProfileRequest {
            display_name: "Guest Renamed".to_owned(),
        })
        .send()
        .await
        .expect("patch me")
        .json()
        .await
        .expect("patch json");
    assert_eq!(patched.display_name, "Guest Renamed");

    let upgraded_resp = srv
        .client
        .post(format!("{}/api/v1/me/upgrade", srv.base_url))
        .bearer_auth(&guest.tokens.access_token)
        .json(&UpgradeGuestRequest {
            username: "bob_upgraded".to_owned(),
            password: "super-secret-password".to_owned(),
            display_name: Some("Bob".to_owned()),
        })
        .send()
        .await
        .expect("upgrade");
    assert_eq!(upgraded_resp.status(), StatusCode::OK);
    let upgraded: UserDto = upgraded_resp.json().await.expect("upgrade json");
    assert_eq!(upgraded.kind, UserKind::Registered);
    assert_eq!(upgraded.username.as_deref(), Some("bob_upgraded"));

    let users: Vec<UserSummaryDto> = srv
        .client
        .get(format!("{}/api/v1/users", srv.base_url))
        .bearer_auth(&guest.tokens.access_token)
        .send()
        .await
        .expect("users")
        .json()
        .await
        .expect("users json");
    assert_eq!(users.len(), 2);

    let logout = srv
        .client
        .post(format!("{}/api/v1/auth/logout", srv.base_url))
        .bearer_auth(&guest.tokens.access_token)
        .send()
        .await
        .expect("logout");
    assert_eq!(logout.status(), StatusCode::NO_CONTENT);

    let after_logout = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(&guest.tokens.access_token)
        .send()
        .await
        .expect("me after logout");
    assert_eq!(after_logout.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn refresh_30s_grace_survives_old_access_jwt_and_double_drop(pool: PgPool) {
    let srv = spawn_server(
        pool,
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    let reg: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "grace_user".to_owned(),
            display_name: "Grace".to_owned(),
            password: "strong-password-1".to_owned(),
            device_label: "Desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register")
        .json()
        .await
        .expect("json");

    let old_access = reg.tokens.access_token.clone();
    let r0 = reg.tokens.refresh_token.clone();

    // First refresh rotates r0 -> r1 (response "dropped" by network).
    let resp1 = srv
        .client
        .post(format!("{}/api/v1/auth/refresh", srv.base_url))
        .json(&RefreshRequest {
            refresh_token: r0.clone(),
        })
        .send()
        .await
        .expect("refresh 1");
    assert_eq!(resp1.status(), StatusCode::OK);
    let _t1: AuthTokensDto = resp1.json().await.expect("t1");

    // In-flight request with old access JWT (gen=1 < current gen=2) must succeed
    // AND must NOT set `new_token_used = TRUE`.
    let me_old = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(&old_access)
        .send()
        .await
        .expect("me with old jwt");
    assert_eq!(me_old.status(), StatusCode::OK);

    // Retry with r0 within 30s grace window -> succeeds (drop #1 recovered).
    let resp2 = srv
        .client
        .post(format!("{}/api/v1/auth/refresh", srv.base_url))
        .json(&RefreshRequest {
            refresh_token: r0.clone(),
        })
        .send()
        .await
        .expect("refresh grace 1");
    assert_eq!(resp2.status(), StatusCode::OK);
    let _t2: AuthTokensDto = resp2.json().await.expect("t2");

    // Second drop: retry with r0 again within 30s -> STILL succeeds because
    // prev_refresh_token_hash and rotated_at were preserved.
    let resp3 = srv
        .client
        .post(format!("{}/api/v1/auth/refresh", srv.base_url))
        .json(&RefreshRequest { refresh_token: r0 })
        .send()
        .await
        .expect("refresh grace 2");
    assert_eq!(resp3.status(), StatusCode::OK);
    let t3: AuthTokensDto = resp3.json().await.expect("t3");

    // Using latest access token works.
    let me_new = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(&t3.access_token)
        .send()
        .await
        .expect("me new");
    assert_eq!(me_new.status(), StatusCode::OK);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn refresh_reuse_after_new_token_used_revokes_session(pool: PgPool) {
    let srv = spawn_server(
        pool,
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    let reg: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "reuse_user".to_owned(),
            display_name: "Reuse".to_owned(),
            password: "strong-password-2".to_owned(),
            device_label: "Desktop".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register")
        .json()
        .await
        .expect("json");

    let r0 = reg.tokens.refresh_token.clone();
    let t1: AuthTokensDto = srv
        .client
        .post(format!("{}/api/v1/auth/refresh", srv.base_url))
        .json(&RefreshRequest {
            refresh_token: r0.clone(),
        })
        .send()
        .await
        .expect("refresh 1")
        .json()
        .await
        .expect("t1");

    // Use the new access JWT (gen == db token_gen) -> marks new_token_used = TRUE.
    let me_ok = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(&t1.access_token)
        .send()
        .await
        .expect("me");
    assert_eq!(me_ok.status(), StatusCode::OK);

    // Replaying r0 now MUST revoke the entire session and return 401.
    let reuse = srv
        .client
        .post(format!("{}/api/v1/auth/refresh", srv.base_url))
        .json(&RefreshRequest { refresh_token: r0 })
        .send()
        .await
        .expect("reuse refresh");
    assert_eq!(reuse.status(), StatusCode::UNAUTHORIZED);
    let err: ApiError = reuse.json().await.expect("err json");
    assert_eq!(err.code, ErrorCode::SessionRevoked);

    // Both the latest access token and latest refresh token are now rejected.
    let me_revoked = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(&t1.access_token)
        .send()
        .await
        .expect("me revoked");
    assert_eq!(me_revoked.status(), StatusCode::UNAUTHORIZED);

    let r1_revoked = srv
        .client
        .post(format!("{}/api/v1/auth/refresh", srv.base_url))
        .json(&RefreshRequest {
            refresh_token: t1.refresh_token,
        })
        .send()
        .await
        .expect("r1 revoked");
    assert_eq!(r1_revoked.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn invite_use_rolls_back_on_username_conflict(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    seed_admin(&pool, "existing_admin", "admin-password-123").await;
    let admin_login: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "existing_admin".to_owned(),
            password: "admin-password-123".to_owned(),
            device_label: "CLI".to_owned(),
        })
        .send()
        .await
        .expect("admin login")
        .json()
        .await
        .expect("json");

    // Create a single-use invite.
    let created: CreateInviteResponse = srv
        .client
        .post(format!("{}/api/v1/admin/invites", srv.base_url))
        .bearer_auth(&admin_login.tokens.access_token)
        .json(&CreateInviteRequest {
            max_uses: Some(1),
            expires_in_hours: Some(24),
        })
        .send()
        .await
        .expect("create invite")
        .json()
        .await
        .expect("invite json");

    // Attempt registration with conflicting username -> 409 USERNAME_TAKEN.
    let conflict = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "existing_admin".to_owned(),
            display_name: "Dup".to_owned(),
            password: "another-password-1".to_owned(),
            device_label: "PC".to_owned(),
            invite_code: Some(created.plaintext_code.clone()),
        })
        .send()
        .await
        .expect("conflict register");
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let err: ApiError = conflict.json().await.expect("err json");
    assert_eq!(err.code, ErrorCode::UsernameTaken);

    // Single-use invite must still have uses_count == 0 and succeed for a free username.
    let uses_after_conflict: i32 =
        sqlx::query_scalar("SELECT uses_count FROM invites WHERE id = $1")
            .bind(created.invite.id)
            .fetch_one(&pool)
            .await
            .expect("uses_count");
    assert_eq!(uses_after_conflict, 0);

    let ok_reg = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "fresh_user".to_owned(),
            display_name: "Fresh".to_owned(),
            password: "another-password-1".to_owned(),
            device_label: "PC".to_owned(),
            invite_code: Some(created.plaintext_code.clone()),
        })
        .send()
        .await
        .expect("ok register");
    assert_eq!(ok_reg.status(), StatusCode::CREATED);

    // Second attempt with the exhausted single-use invite -> 403 INVITE_INVALID.
    let exhausted = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "third_user".to_owned(),
            display_name: "Third".to_owned(),
            password: "another-password-1".to_owned(),
            device_label: "PC".to_owned(),
            invite_code: Some(created.plaintext_code),
        })
        .send()
        .await
        .expect("exhausted");
    assert_eq!(exhausted.status(), StatusCode::FORBIDDEN);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn admin_routes_require_is_admin_and_guard_last_admin(pool: PgPool) {
    let lk = Arc::new(RecordingLiveKit {
        healthy: true,
        ..Default::default()
    });
    let events = Arc::new(RecordingEvents::default());
    let srv = spawn_server(
        pool.clone(),
        Vec::new(),
        Arc::clone(&lk) as Arc<dyn LiveKitClient>,
        Arc::clone(&events) as Arc<dyn EventHub>,
    )
    .await;

    let admin_id = seed_admin(&pool, "root_admin", "root-password-123").await;
    let admin_auth: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "root_admin".to_owned(),
            password: "root-password-123".to_owned(),
            device_label: "AdminPC".to_owned(),
        })
        .send()
        .await
        .expect("admin login")
        .json()
        .await
        .expect("json");

    // Regular user gets 403 on admin routes.
    let regular: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "normal_user".to_owned(),
            display_name: "Normal".to_owned(),
            password: "normal-password-1".to_owned(),
            device_label: "PC".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register")
        .json()
        .await
        .expect("json");

    let forbidden = srv
        .client
        .get(format!("{}/api/v1/admin/overview", srv.base_url))
        .bearer_auth(&regular.tokens.access_token)
        .send()
        .await
        .expect("forbidden");
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    // Last admin cannot demote, disable, or delete themselves -> 409 LAST_ADMIN.
    let demote = srv
        .client
        .patch(format!("{}/api/v1/admin/users/{admin_id}", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .json(&UpdateAdminUserRequest {
            is_admin: Some(false),
            disabled: None,
        })
        .send()
        .await
        .expect("demote");
    assert_eq!(demote.status(), StatusCode::CONFLICT);
    let err: ApiError = demote.json().await.expect("err");
    assert_eq!(err.code, ErrorCode::LastAdmin);

    let disable_last = srv
        .client
        .patch(format!("{}/api/v1/admin/users/{admin_id}", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .json(&UpdateAdminUserRequest {
            is_admin: None,
            disabled: Some(true),
        })
        .send()
        .await
        .expect("disable last");
    assert_eq!(disable_last.status(), StatusCode::CONFLICT);

    let delete_last = srv
        .client
        .delete(format!("{}/api/v1/admin/users/{admin_id}", srv.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("delete last");
    assert_eq!(delete_last.status(), StatusCode::CONFLICT);

    // Seed a group owned by `regular` and an active DM call involving `regular`.
    let group_id = Uuid::new_v4();
    sqlx::query("INSERT INTO chats (id, kind, title, created_by) VALUES ($1, 'group', 'Ops', $2)")
        .bind(group_id)
        .bind(regular.user.id)
        .execute(&pool)
        .await
        .expect("group");
    sqlx::query("INSERT INTO chat_sequences (chat_id) VALUES ($1)")
        .bind(group_id)
        .execute(&pool)
        .await
        .expect("seq");
    sqlx::query(
        "INSERT INTO chat_members (chat_id, user_id, role) VALUES ($1, $2, 'owner'), ($1, $3, 'member')",
    )
    .bind(group_id)
    .bind(regular.user.id)
    .bind(admin_id)
    .execute(&pool)
    .await
    .expect("members");

    let call_id = Uuid::new_v4();
    let dm_id = Uuid::new_v4();
    let (low, high) = if regular.user.id < admin_id {
        (regular.user.id, admin_id)
    } else {
        (admin_id, regular.user.id)
    };
    sqlx::query(
        "INSERT INTO chats (id, kind, dm_user_low, dm_user_high, created_by) \
         VALUES ($1, 'dm', $2, $3, $4)",
    )
    .bind(dm_id)
    .bind(low)
    .bind(high)
    .bind(regular.user.id)
    .execute(&pool)
    .await
    .expect("dm");
    sqlx::query(
        "INSERT INTO calls (id, chat_id, kind, status, livekit_room, started_by, activated_at) \
         VALUES ($1, $2, 'dm', 'active', $3, $4, now())",
    )
    .bind(call_id)
    .bind(dm_id)
    .bind(format!("call:{call_id}"))
    .bind(regular.user.id)
    .execute(&pool)
    .await
    .expect("call");
    sqlx::query(
        "INSERT INTO call_participants (call_id, user_id, state, joined_at) \
         VALUES ($1, $2, 'joined', now()), ($1, $3, 'joined', now())",
    )
    .bind(call_id)
    .bind(regular.user.id)
    .bind(admin_id)
    .execute(&pool)
    .await
    .expect("participants");

    // Ban `regular` -> revokes sessions, transfers group ownership to admin, ends DM call.
    let ban = srv
        .client
        .patch(format!(
            "{}/api/v1/admin/users/{}",
            srv.base_url, regular.user.id
        ))
        .bearer_auth(&admin_auth.tokens.access_token)
        .json(&UpdateAdminUserRequest {
            is_admin: None,
            disabled: Some(true),
        })
        .send()
        .await
        .expect("ban");
    assert_eq!(ban.status(), StatusCode::OK);

    let new_role: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group_id)
            .bind(admin_id)
            .fetch_one(&pool)
            .await
            .expect("new owner");
    assert_eq!(new_role, "owner");

    let call_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&pool)
        .await
        .expect("call status");
    assert_eq!(call_status, "ended");

    assert_eq!(lk.removed.lock().expect("lock").len(), 1);
    assert_eq!(lk.deleted.lock().expect("lock").len(), 1);
    assert!(!events.removed_members.lock().expect("lock").is_empty());
    assert!(!events.revoked_sessions.lock().expect("lock").is_empty());
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn admin_invites_plaintext_once_and_rotate_keeps_sessions(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    seed_admin(&pool, "invite_admin", "admin-password-123").await;
    let admin: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "invite_admin".to_owned(),
            password: "admin-password-123".to_owned(),
            device_label: "AdminPC".to_owned(),
        })
        .send()
        .await
        .expect("login")
        .json()
        .await
        .expect("json");

    let overview: AdminOverviewDto = srv
        .client
        .get(format!("{}/api/v1/admin/overview", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("overview")
        .json()
        .await
        .expect("overview json");
    assert_eq!(overview.static_invite_code, srv.static_invite);

    // Create invite -> plaintext returned once; GET /admin/invites only shows preview.
    let created: CreateInviteResponse = srv
        .client
        .post(format!("{}/api/v1/admin/invites", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .json(&CreateInviteRequest {
            max_uses: Some(3),
            expires_in_hours: None,
        })
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("json");
    assert_ne!(created.plaintext_code, created.invite.code_preview);

    let listed: Vec<InviteDto> = srv
        .client
        .get(format!("{}/api/v1/admin/invites", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].code_preview, created.invite.code_preview);

    // Rotate static invite -> old static code stops working, existing admin session stays valid.
    let rotated: RotateStaticInviteResponse = srv
        .client
        .post(format!("{}/api/v1/admin/invite/rotate", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("rotate")
        .json()
        .await
        .expect("json");
    assert_ne!(rotated.static_invite_code, srv.static_invite);

    let me_still_ok = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .send()
        .await
        .expect("me after rotate");
    assert_eq!(me_still_ok.status(), StatusCode::OK);

    // Settings update works.
    let updated_settings: AdminSettingsDto = srv
        .client
        .patch(format!("{}/api/v1/admin/settings", srv.base_url))
        .bearer_auth(&admin.tokens.access_token)
        .json(&UpdateAdminSettingsRequest {
            require_invite_code: Some(true),
            allow_guest_join: Some(false),
            max_attachment_bytes: Some(2 * 1024 * 1024),
        })
        .send()
        .await
        .expect("patch settings")
        .json()
        .await
        .expect("json");
    assert!(!updated_settings.allow_guest_join);
    assert_eq!(updated_settings.max_attachment_bytes, 2 * 1024 * 1024);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn rate_limit_enforced_with_trusted_proxy_xff(pool: PgPool) {
    // 1. Trusted proxy mode: 127.0.0.1/32 is trusted, so X-Forwarded-For separates clients.
    let srv_trusted = spawn_server(
        pool.clone(),
        vec![IpCidr::parse("127.0.0.1/32").expect("cidr")],
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    for _ in 0..10 {
        let resp = srv_trusted
            .client
            .post(format!("{}/api/v1/auth/login", srv_trusted.base_url))
            .header("X-Forwarded-For", "198.51.100.10")
            .json(&LoginRequest {
                username: "nobody".to_owned(),
                password: "wrong-password-1".to_owned(),
                device_label: "PC".to_owned(),
            })
            .send()
            .await
            .expect("login");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // 11th request from same XFF IP hits 429 RATE_LIMITED.
    let limited = srv_trusted
        .client
        .post(format!("{}/api/v1/auth/login", srv_trusted.base_url))
        .header("X-Forwarded-For", "198.51.100.10")
        .json(&LoginRequest {
            username: "nobody".to_owned(),
            password: "wrong-password-1".to_owned(),
            device_label: "PC".to_owned(),
        })
        .send()
        .await
        .expect("limited");
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);

    // Different XFF IP is not rate-limited.
    let other_ip = srv_trusted
        .client
        .post(format!("{}/api/v1/auth/login", srv_trusted.base_url))
        .header("X-Forwarded-For", "198.51.100.11")
        .json(&LoginRequest {
            username: "nobody".to_owned(),
            password: "wrong-password-1".to_owned(),
            device_label: "PC".to_owned(),
        })
        .send()
        .await
        .expect("other ip");
    assert_eq!(other_ip.status(), StatusCode::UNAUTHORIZED);

    // 2. Untrusted peer mode: X-Forwarded-For is ignored; spoofing different IPs still hits 429.
    let srv_untrusted = spawn_server(
        pool,
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    for i in 0..10 {
        let resp = srv_untrusted
            .client
            .post(format!("{}/api/v1/auth/login", srv_untrusted.base_url))
            .header("X-Forwarded-For", format!("203.0.113.{i}"))
            .json(&LoginRequest {
                username: "nobody".to_owned(),
                password: "wrong-password-1".to_owned(),
                device_label: "PC".to_owned(),
            })
            .send()
            .await
            .expect("untrusted login");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    let spoof_blocked = srv_untrusted
        .client
        .post(format!("{}/api/v1/auth/login", srv_untrusted.base_url))
        .header("X-Forwarded-For", "203.0.113.99")
        .json(&LoginRequest {
            username: "nobody".to_owned(),
            password: "wrong-password-1".to_owned(),
            device_label: "PC".to_owned(),
        })
        .send()
        .await
        .expect("spoof blocked");
    assert_eq!(spoof_blocked.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn negative_inputs_invalid_json_password_and_expired_jwt(pool: PgPool) {
    let srv = spawn_server(
        pool,
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    // 1. Garbage JSON -> 400 BAD_REQUEST with ApiError envelope.
    let bad_json = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .header("Content-Type", "application/json")
        .body("{not valid json")
        .send()
        .await
        .expect("bad json");
    assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);
    let err: ApiError = bad_json.json().await.expect("err");
    assert_eq!(err.code, ErrorCode::BadRequest);

    // 2. Password too short (<8 bytes) and too long (>128 bytes) -> 400 VALIDATION_ERROR.
    for bad_pw in ["short".to_owned(), "x".repeat(129)] {
        let resp = srv
            .client
            .post(format!("{}/api/v1/auth/register", srv.base_url))
            .json(&RegisterRequest {
                username: "valid_name".to_owned(),
                display_name: "Valid".to_owned(),
                password: bad_pw,
                device_label: "PC".to_owned(),
                invite_code: Some(srv.static_invite.clone()),
            })
            .send()
            .await
            .expect("bad pw");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let err: ApiError = resp.json().await.expect("err");
        assert_eq!(err.code, ErrorCode::ValidationError);
    }

    // 3. Invalid username -> 400 VALIDATION_ERROR.
    let bad_user = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "bad name!".to_owned(),
            display_name: "Valid".to_owned(),
            password: "valid-password-1".to_owned(),
            device_label: "PC".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("bad user");
    assert_eq!(bad_user.status(), StatusCode::BAD_REQUEST);

    // 4. Expired JWT and forged JWT -> 401 UNAUTHORIZED.
    let expired_claims = AccessClaims {
        sub: Uuid::new_v4(),
        sid: Uuid::new_v4(),
        token_gen: 1,
        iat: Utc::now().timestamp() - 600,
        exp: Utc::now().timestamp() - 10,
    };
    let expired_jwt = encode(
        &Header::new(Algorithm::HS256),
        &expired_claims,
        &EncodingKey::from_secret(srv.keys.jwt_hs256_key()),
    )
    .expect("encode expired");
    let exp_resp = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth(expired_jwt)
        .send()
        .await
        .expect("expired jwt");
    assert_eq!(exp_resp.status(), StatusCode::UNAUTHORIZED);

    let forged_resp = srv
        .client
        .get(format!("{}/api/v1/me", srv.base_url))
        .bearer_auth("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJmb3JnZWQifQ.invalidsig")
        .send()
        .await
        .expect("forged jwt");
    assert_eq!(forged_resp.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn create_invite_rejects_out_of_range_expires_in_hours(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    seed_admin(&pool, "invite_bounds_admin", "admin-password-123").await;
    let admin: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "invite_bounds_admin".to_owned(),
            password: "admin-password-123".to_owned(),
            device_label: "AdminPC".to_owned(),
        })
        .send()
        .await
        .expect("login")
        .json()
        .await
        .expect("json");

    for bad_hours in [0_u32, 87_601_u32, u32::MAX] {
        let resp = srv
            .client
            .post(format!("{}/api/v1/admin/invites", srv.base_url))
            .bearer_auth(&admin.tokens.access_token)
            .json(&CreateInviteRequest {
                max_uses: Some(1),
                expires_in_hours: Some(bad_hours),
            })
            .send()
            .await
            .expect("create invite");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let err: ApiError = resp.json().await.expect("err");
        assert_eq!(err.code, ErrorCode::ValidationError);
    }
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_admin_demote_and_delete_preserves_last_admin_without_deadlock(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    let admin_a_id = seed_admin(&pool, "admin_race_a", "admin-password-123").await;
    let admin_b_id = seed_admin(&pool, "admin_race_b", "admin-password-123").await;

    let admin_a: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "admin_race_a".to_owned(),
            password: "admin-password-123".to_owned(),
            device_label: "AdminA".to_owned(),
        })
        .send()
        .await
        .expect("login a")
        .json()
        .await
        .expect("json a");

    let admin_b: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "admin_race_b".to_owned(),
            password: "admin-password-123".to_owned(),
            device_label: "AdminB".to_owned(),
        })
        .send()
        .await
        .expect("login b")
        .json()
        .await
        .expect("json b");

    // Admin A demotes B while Admin B deletes A concurrently.
    let req_demote_b = srv
        .client
        .patch(format!("{}/api/v1/admin/users/{admin_b_id}", srv.base_url))
        .bearer_auth(&admin_a.tokens.access_token)
        .json(&UpdateAdminUserRequest {
            is_admin: Some(false),
            disabled: None,
        })
        .send();

    let req_delete_a = srv
        .client
        .delete(format!("{}/api/v1/admin/users/{admin_a_id}", srv.base_url))
        .bearer_auth(&admin_b.tokens.access_token)
        .send();

    let (resp_b, resp_a) = tokio::join!(req_demote_b, req_delete_a);
    let resp_b = resp_b.expect("resp b");
    let resp_a = resp_a.expect("resp a");

    let status_b = resp_b.status();
    let status_a = resp_a.status();

    // Depending on scheduling, the losing request either reaches the DB lock
    // and fails with 409 LAST_ADMIN, or reaches the `AdminUser` extractor after
    // the winning commit and is rejected as demoted (403) / deleted (401).
    match (status_b, status_a) {
        (StatusCode::OK, StatusCode::CONFLICT) => {
            let err: ApiError = resp_a.json().await.expect("err a");
            assert_eq!(err.code, ErrorCode::LastAdmin);
        }
        (StatusCode::OK, StatusCode::FORBIDDEN) => {
            let err: ApiError = resp_a.json().await.expect("err a");
            assert_eq!(err.code, ErrorCode::Forbidden);
        }
        (StatusCode::CONFLICT, StatusCode::NO_CONTENT) => {
            let err: ApiError = resp_b.json().await.expect("err b");
            assert_eq!(err.code, ErrorCode::LastAdmin);
        }
        (StatusCode::UNAUTHORIZED, StatusCode::NO_CONTENT) => {
            let err: ApiError = resp_b.json().await.expect("err b");
            assert!(
                matches!(
                    err.code,
                    ErrorCode::SessionRevoked | ErrorCode::Unauthorized
                ),
                "unexpected 401 code after admin_a deletion: {:?}",
                err.code
            );
        }
        _ => panic!(
            "expected one success and one 409 LAST_ADMIN (or post-commit auth rejection) without deadlock, got patch={status_b} delete={status_a}"
        ),
    }

    let remaining_admins: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users \
         WHERE is_admin = TRUE AND disabled_at IS NULL AND deleted_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .expect("count admins");
    assert_eq!(remaining_admins, 1);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn cleanup_group_memberships_skips_already_left_and_uses_fresh_role(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Vec::new(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(NoopEventHub),
    )
    .await;

    let admin_id = seed_admin(&pool, "group_cleanup_admin", "admin-password-123").await;
    let admin: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/login", srv.base_url))
        .json(&LoginRequest {
            username: "group_cleanup_admin".to_owned(),
            password: "admin-password-123".to_owned(),
            device_label: "AdminPC".to_owned(),
        })
        .send()
        .await
        .expect("login")
        .json()
        .await
        .expect("json");

    // Register two regular users.
    let target_left: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "target_already_left".to_owned(),
            display_name: "Left".to_owned(),
            password: "user-password-123".to_owned(),
            device_label: "PC".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register left")
        .json()
        .await
        .expect("json left");

    let target_promoted: AuthResponse = srv
        .client
        .post(format!("{}/api/v1/auth/register", srv.base_url))
        .json(&RegisterRequest {
            username: "target_promoted".to_owned(),
            display_name: "Promoted".to_owned(),
            password: "user-password-123".to_owned(),
            device_label: "PC".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register promoted")
        .json()
        .await
        .expect("json promoted");

    // Case 1: user leaves concurrently while ban waits on `chat_sequences FOR UPDATE`.
    let group_left = Uuid::new_v4();
    sqlx::query("INSERT INTO chats (id, kind, title, created_by) VALUES ($1, 'group', 'G1', $2)")
        .bind(group_left)
        .bind(admin_id)
        .execute(&pool)
        .await
        .expect("group_left");
    sqlx::query("INSERT INTO chat_sequences (chat_id) VALUES ($1)")
        .bind(group_left)
        .execute(&pool)
        .await
        .expect("seq1");
    sqlx::query(
        "INSERT INTO chat_members (chat_id, user_id, role) \
         VALUES ($1, $2, 'owner'), ($1, $3, 'member')",
    )
    .bind(group_left)
    .bind(admin_id)
    .bind(target_left.user.id)
    .execute(&pool)
    .await
    .expect("members1");

    let mut tx_lock1 = pool.begin().await.expect("tx1");
    let _: i64 = sqlx::query_scalar(
        "SELECT last_event_seq FROM chat_sequences WHERE chat_id = $1 FOR UPDATE",
    )
    .bind(group_left)
    .fetch_one(&mut *tx_lock1)
    .await
    .expect("lock seq1");

    let ban_client = srv.client.clone();
    let ban_url = format!(
        "{}/api/v1/admin/users/{}",
        srv.base_url, target_left.user.id
    );
    let ban_token = admin.tokens.access_token.clone();
    let ban_task = tokio::spawn(async move {
        ban_client
            .patch(ban_url)
            .bearer_auth(ban_token)
            .json(&UpdateAdminUserRequest {
                is_admin: None,
                disabled: Some(true),
            })
            .send()
            .await
            .expect("ban left")
    });

    wait_for_lock_waiter(&pool, "FROM chat_sequences").await;
    sqlx::query("UPDATE chat_members SET left_at = now() WHERE chat_id = $1 AND user_id = $2")
        .bind(group_left)
        .bind(target_left.user.id)
        .execute(&mut *tx_lock1)
        .await
        .expect("concurrent leave");
    tx_lock1.commit().await.expect("commit tx1");

    let ban_resp = ban_task.await.expect("join ban1");
    assert_eq!(ban_resp.status(), StatusCode::OK);

    let seq1: i64 =
        sqlx::query_scalar("SELECT last_event_seq FROM chat_sequences WHERE chat_id = $1")
            .bind(group_left)
            .fetch_one(&pool)
            .await
            .expect("read seq1");
    let events1: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_events WHERE chat_id = $1")
        .bind(group_left)
        .fetch_one(&pool)
        .await
        .expect("count events1");
    assert_eq!(
        seq1, 0,
        "already-left member must not advance chat_sequences"
    );
    assert_eq!(events1, 0, "already-left member must not emit chat_events");

    // Case 2: user is promoted to owner concurrently before ban acquires `chat_sequences FOR UPDATE`.
    let group_owner = Uuid::new_v4();
    sqlx::query("INSERT INTO chats (id, kind, title, created_by) VALUES ($1, 'group', 'G2', $2)")
        .bind(group_owner)
        .bind(admin_id)
        .execute(&pool)
        .await
        .expect("group_owner");
    sqlx::query("INSERT INTO chat_sequences (chat_id) VALUES ($1)")
        .bind(group_owner)
        .execute(&pool)
        .await
        .expect("seq2");
    sqlx::query(
        "INSERT INTO chat_members (chat_id, user_id, role) \
         VALUES ($1, $2, 'owner'), ($1, $3, 'member')",
    )
    .bind(group_owner)
    .bind(admin_id)
    .bind(target_promoted.user.id)
    .execute(&pool)
    .await
    .expect("members2");

    let mut tx_lock2 = pool.begin().await.expect("tx2");
    let _: i64 = sqlx::query_scalar(
        "SELECT last_event_seq FROM chat_sequences WHERE chat_id = $1 FOR UPDATE",
    )
    .bind(group_owner)
    .fetch_one(&mut *tx_lock2)
    .await
    .expect("lock seq2");

    let ban_client2 = srv.client.clone();
    let ban_url2 = format!(
        "{}/api/v1/admin/users/{}",
        srv.base_url, target_promoted.user.id
    );
    let ban_token2 = admin.tokens.access_token.clone();
    let ban_task2 = tokio::spawn(async move {
        ban_client2
            .patch(ban_url2)
            .bearer_auth(ban_token2)
            .json(&UpdateAdminUserRequest {
                is_admin: None,
                disabled: Some(true),
            })
            .send()
            .await
            .expect("ban promoted")
    });

    wait_for_lock_waiter(&pool, "FROM chat_sequences").await;
    sqlx::query("UPDATE chat_members SET role = 'member' WHERE chat_id = $1 AND user_id = $2")
        .bind(group_owner)
        .bind(admin_id)
        .execute(&mut *tx_lock2)
        .await
        .expect("demote admin");
    sqlx::query("UPDATE chat_members SET role = 'owner' WHERE chat_id = $1 AND user_id = $2")
        .bind(group_owner)
        .bind(target_promoted.user.id)
        .execute(&mut *tx_lock2)
        .await
        .expect("promote target");
    tx_lock2.commit().await.expect("commit tx2");

    let ban_resp2 = ban_task2.await.expect("join ban2");
    assert_eq!(ban_resp2.status(), StatusCode::OK);

    let admin_role: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group_owner)
            .bind(admin_id)
            .fetch_one(&pool)
            .await
            .expect("admin role");
    assert_eq!(
        admin_role, "owner",
        "fresh RETURNING role must trigger owner transfer back to remaining member"
    );
}
