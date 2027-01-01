//! Real Postgres integration tests for:
//! 1. Refresh-token 30-second grace rotation invariants (double-drop recovery, superseded
//!    intermediate tokens, hard 30s ceiling without extension, closure on latest access JWT,
//!    and clean `prev` shift on primary rotation).
//! 2. Full RBAC permission matrix for `routes_messages.rs` (edit, delete, reactions, search)
//!    across sender, group owner, regular member, active server admin, non-member server admin,
//!    DM peer, left/kicked member, outsider, and already-deleted messages.
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test evo_server_auth_and_messages_real -- --ignored --test-threads=4`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, ChatDto, CreateDmRequest, CreateGroupRequest,
    EditMessageRequest, ErrorCode, MessageDto, MessagesPageResponse, RefreshRequest,
    RegisterRequest, SearchMessagesResponse, SendMessageRequest,
};
use rudis_server::config::{
    CryptoKeys, IpCidr, NoopLiveKitClient, ServerConfig, generate_invite_code,
    init_crypto_provider, sha256_bytes,
};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

struct TestServer {
    base_url: String,
    client: Client,
    static_invite: String,
    storage_dir: PathBuf,
    next_ip: AtomicU32,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
    }
}

impl TestServer {
    async fn start(pool: PgPool) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-evo-auth-msg-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let trusted_proxies = vec![IpCidr::parse("127.0.0.1/32").expect("loopback cidr")];
        let mut cfg = ServerConfig::for_test([0x5Cu8; 32], trusted_proxies);
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "evo-auth-msg-lk-key".to_owned();
        cfg.livekit_api_secret = "evo-auth-msg-lk-secret-32-bytes!".to_owned();

        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), WsHubConfig::default()));
        let state = AppState::with_ws_hub(
            pool.clone(),
            cfg,
            Arc::new(NoopLiveKitClient::healthy()),
            ws_hub,
        )
        .expect("app state");
        bootstrap_db(&pool, &state.keys)
            .await
            .expect("bootstrap_db");

        let row = sqlx::query(
            "SELECT static_invite_code_encrypted, static_invite_nonce \
             FROM server_settings WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .expect("load static invite");
        let ct: Vec<u8> = row.try_get("static_invite_code_encrypted").expect("ct");
        let nonce: Vec<u8> = row.try_get("static_invite_nonce").expect("nonce");
        let static_invite = state
            .keys
            .decrypt_invite(&ct, &nonce)
            .expect("decrypt static invite");

        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind public");
        let addr = listener.local_addr().expect("public addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        Self {
            base_url: format!("http://{addr}"),
            client: Client::builder().no_proxy().build().expect("http client"),
            static_invite,
            storage_dir,
            next_ip: AtomicU32::new(1),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn alloc_ip(&self) -> String {
        let n = self.next_ip.fetch_add(1, Ordering::Relaxed);
        let third = (n / 250) % 250;
        let fourth = (n % 250) + 1;
        format!("198.51.{third}.{fourth}")
    }

    async fn register(&self, username: &str, device_label: &str) -> AuthResponse {
        let ip = self.alloc_ip();
        let resp = self
            .client
            .post(self.url("/api/v1/auth/register"))
            .header("x-forwarded-for", &ip)
            .json(&RegisterRequest {
                username: username.to_owned(),
                display_name: username.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: device_label.to_owned(),
                invite_code: Some(self.static_invite.clone()),
            })
            .send()
            .await
            .expect("register request");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("register json")
    }

    async fn refresh(&self, refresh_token: &str) -> Response {
        let ip = self.alloc_ip();
        self.client
            .post(self.url("/api/v1/auth/refresh"))
            .header("x-forwarded-for", &ip)
            .json(&RefreshRequest {
                refresh_token: refresh_token.to_owned(),
            })
            .send()
            .await
            .expect("refresh request")
    }

    async fn get(&self, token: &str, path: &str) -> Response {
        self.client
            .get(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("GET")
    }

    async fn post_json<T: Serialize>(&self, token: &str, path: &str, body: &T) -> Response {
        self.client
            .post(self.url(path))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("POST json")
    }

    async fn patch_json<T: Serialize>(&self, token: &str, path: &str, body: &T) -> Response {
        self.client
            .patch(self.url(path))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("PATCH json")
    }

    async fn put_empty(&self, token: &str, path: &str) -> Response {
        self.client
            .put(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("PUT empty")
    }

    async fn delete(&self, token: &str, path: &str) -> Response {
        self.client
            .delete(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("DELETE")
    }

    async fn create_dm(&self, token: &str, peer_user_id: Uuid) -> ChatDto {
        let resp = self
            .post_json(token, "/api/v1/chats/dm", &CreateDmRequest { peer_user_id })
            .await;
        assert!(
            resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK,
            "unexpected create_dm status: {}",
            resp.status()
        );
        resp.json().await.expect("dm json")
    }

    async fn create_group(&self, token: &str, title: &str, member_ids: Vec<Uuid>) -> ChatDto {
        let resp = self
            .post_json(
                token,
                "/api/v1/chats/group",
                &CreateGroupRequest {
                    title: title.to_owned(),
                    member_ids,
                },
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("group json")
    }

    async fn send_message(&self, token: &str, chat_id: Uuid, body: &str) -> MessageDto {
        let resp = self
            .post_json(
                token,
                &format!("/api/v1/chats/{chat_id}/messages"),
                &SendMessageRequest {
                    client_msg_id: Uuid::new_v4(),
                    body: body.to_owned(),
                    reply_to_id: None,
                    attachment_ids: Vec::new(),
                },
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("message dto")
    }
}

async fn assert_error(resp: Response, expected_status: StatusCode, expected_code: ErrorCode) {
    assert_eq!(resp.status(), expected_status);
    let err: ApiError = resp.json().await.expect("api error json");
    assert_eq!(err.code, expected_code);
}

// ---------------------------------------------------------------------------
// 1. Refresh-token 30-second grace rotation invariants
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn refresh_grace_rotation_invariants_superseded_tokens_hard_ceiling_and_closure(
    pool: PgPool,
) {
    let srv = TestServer::start(pool.clone()).await;

    // --- Case A: Double-drop grace keeps rotated_at fixed, invalidates intermediate tokens,
    // ignores old-gen access JWTs, and closes immediately once latest access JWT is used ---
    let alice = srv.register("alice_grace_inv", "alice-desk").await;
    let r0 = alice.tokens.refresh_token.clone();
    let sid = alice.tokens.session_id;

    // Primary rotation: r0 -> t1 (gen=2)
    let resp1 = srv.refresh(&r0).await;
    assert_eq!(resp1.status(), StatusCode::OK);
    let t1: AuthTokensDto = resp1.json().await.expect("t1");

    let row1 = sqlx::query("SELECT rotated_at, new_token_used FROM sessions WHERE id = $1")
        .bind(sid)
        .fetch_one(&pool)
        .await
        .expect("session row after primary rotation");
    let rotated_at_initial: Option<DateTime<Utc>> = row1.try_get("rotated_at").expect("rotated_at");
    let used_after_primary: bool = row1.try_get("new_token_used").expect("new_token_used");
    assert!(rotated_at_initial.is_some());
    assert!(!used_after_primary);

    // Grace retry #1: r0 -> t2 (gen=3)
    let resp2 = srv.refresh(&r0).await;
    assert_eq!(resp2.status(), StatusCode::OK);
    let t2: AuthTokensDto = resp2.json().await.expect("t2");
    assert_ne!(t2.refresh_token, t1.refresh_token);

    let row2 = sqlx::query("SELECT rotated_at, new_token_used FROM sessions WHERE id = $1")
        .bind(sid)
        .fetch_one(&pool)
        .await
        .expect("session row after grace 1");
    let rotated_at_grace1: Option<DateTime<Utc>> = row2.try_get("rotated_at").expect("rotated_at");
    assert_eq!(
        rotated_at_grace1, rotated_at_initial,
        "grace rotation must not extend rotated_at"
    );

    // Superseded intermediate refresh token t1 is neither current nor prev -> 401 Unauthorized
    // without revoking the active session.
    let stale_t1 = srv.refresh(&t1.refresh_token).await;
    assert_error(stale_t1, StatusCode::UNAUTHORIZED, ErrorCode::Unauthorized).await;

    // In-flight request with superseded access token t1 (gen=2 < current gen=3) succeeds
    // and must NOT flip new_token_used to TRUE.
    let me_old_gen = srv.get(&t1.access_token, "/api/v1/me").await;
    assert_eq!(me_old_gen.status(), StatusCode::OK);
    let used_after_old_gen: bool =
        sqlx::query_scalar("SELECT new_token_used FROM sessions WHERE id = $1")
            .bind(sid)
            .fetch_one(&pool)
            .await
            .expect("new_token_used after old gen");
    assert!(
        !used_after_old_gen,
        "old-gen access token must not close the grace window"
    );

    // Grace retry #2: r0 -> t3 (gen=4) still succeeds within 30s ceiling.
    let resp3 = srv.refresh(&r0).await;
    assert_eq!(resp3.status(), StatusCode::OK);
    let t3: AuthTokensDto = resp3.json().await.expect("t3");
    assert_ne!(t3.refresh_token, t2.refresh_token);

    // Superseded t2 refresh token is now also invalid (401 Unauthorized).
    let stale_t2 = srv.refresh(&t2.refresh_token).await;
    assert_error(stale_t2, StatusCode::UNAUTHORIZED, ErrorCode::Unauthorized).await;

    // Presenting the LATEST access token t3 (gen=4 == db_token_gen) closes grace.
    let me_latest = srv.get(&t3.access_token, "/api/v1/me").await;
    assert_eq!(me_latest.status(), StatusCode::OK);
    let used_after_latest: bool =
        sqlx::query_scalar("SELECT new_token_used FROM sessions WHERE id = $1")
            .bind(sid)
            .fetch_one(&pool)
            .await
            .expect("new_token_used after latest");
    assert!(used_after_latest);

    // Any further reuse of r0 now revokes the entire session.
    let reuse_after_close = srv.refresh(&r0).await;
    assert_error(
        reuse_after_close,
        StatusCode::UNAUTHORIZED,
        ErrorCode::SessionRevoked,
    )
    .await;

    let t3_refresh_revoked = srv.refresh(&t3.refresh_token).await;
    assert_error(
        t3_refresh_revoked,
        StatusCode::UNAUTHORIZED,
        ErrorCode::SessionRevoked,
    )
    .await;

    let t3_access_revoked = srv.get(&t3.access_token, "/api/v1/me").await;
    assert_error(
        t3_access_revoked,
        StatusCode::UNAUTHORIZED,
        ErrorCode::SessionRevoked,
    )
    .await;

    // --- Case B: Hard 30s ceiling after grace retry without using new access token ---
    let bob = srv.register("bob_grace_ceil", "bob-desk").await;
    let b_r0 = bob.tokens.refresh_token.clone();
    let b_sid = bob.tokens.session_id;

    assert_eq!(srv.refresh(&b_r0).await.status(), StatusCode::OK);
    let b_grace_resp = srv.refresh(&b_r0).await;
    assert_eq!(b_grace_resp.status(), StatusCode::OK);
    let b_t2: AuthTokensDto = b_grace_resp.json().await.expect("b_t2");

    // Backdate original rotated_at past 30 seconds without touching b_t2.access_token.
    sqlx::query("UPDATE sessions SET rotated_at = now() - interval '31 seconds' WHERE id = $1")
        .bind(b_sid)
        .execute(&pool)
        .await
        .expect("backdate rotated_at");

    let expired_grace = srv.refresh(&b_r0).await;
    assert_error(
        expired_grace,
        StatusCode::UNAUTHORIZED,
        ErrorCode::SessionRevoked,
    )
    .await;

    let b_t2_after = srv.refresh(&b_t2.refresh_token).await;
    assert_error(
        b_t2_after,
        StatusCode::UNAUTHORIZED,
        ErrorCode::SessionRevoked,
    )
    .await;

    // --- Case C: Primary rotation with current token shifts prev and cleanly retires r0 ---
    let carol = srv.register("carol_grace_shift", "carol-desk").await;
    let c_r0 = carol.tokens.refresh_token.clone();

    assert_eq!(srv.refresh(&c_r0).await.status(), StatusCode::OK);
    let c_t2: AuthTokensDto = srv
        .refresh(&c_r0)
        .await
        .json()
        .await
        .expect("carol grace t2");
    let c_t3_resp = srv.refresh(&c_t2.refresh_token).await;
    assert_eq!(c_t3_resp.status(), StatusCode::OK);
    let c_t3: AuthTokensDto = c_t3_resp.json().await.expect("carol primary t3");

    // c_r0 is no longer in refresh_token_hash or prev_refresh_token_hash -> 401 Unauthorized,
    // session stays alive.
    let retired_r0 = srv.refresh(&c_r0).await;
    assert_error(
        retired_r0,
        StatusCode::UNAUTHORIZED,
        ErrorCode::Unauthorized,
    )
    .await;

    let carol_me = srv.get(&c_t3.access_token, "/api/v1/me").await;
    assert_eq!(carol_me.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// 2. Group chat edit & delete permission matrix
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn group_message_edit_and_delete_permission_matrix(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;

    let owner = srv.register("grp_owner", "d1").await;
    let sender = srv.register("grp_sender", "d2").await;
    let member = srv.register("grp_member", "d3").await;
    let admin_member = srv.register("grp_admin_mem", "d4").await;
    let admin_outsider = srv.register("grp_admin_out", "d5").await;
    let left_sender = srv.register("grp_left_snd", "d6").await;
    let kicked_sender = srv.register("grp_kick_snd", "d7").await;

    for uid in [admin_member.user.id, admin_outsider.user.id] {
        sqlx::query("UPDATE users SET is_admin = TRUE WHERE id = $1")
            .bind(uid)
            .execute(&pool)
            .await
            .expect("promote admin");
    }

    let group = srv
        .create_group(
            &owner.tokens.access_token,
            "RBAC Matrix Group",
            vec![
                sender.user.id,
                member.user.id,
                admin_member.user.id,
                left_sender.user.id,
                kicked_sender.user.id,
            ],
        )
        .await;

    let m_self = srv
        .send_message(&sender.tokens.access_token, group.id, "sender msg self")
        .await;
    let m_by_owner = srv
        .send_message(&sender.tokens.access_token, group.id, "sender msg owner")
        .await;
    let m_by_admin = srv
        .send_message(&sender.tokens.access_token, group.id, "sender msg admin")
        .await;
    let m_left = srv
        .send_message(&left_sender.tokens.access_token, group.id, "left user msg")
        .await;
    let m_kicked = srv
        .send_message(
            &kicked_sender.tokens.access_token,
            group.id,
            "kicked user msg",
        )
        .await;

    // left_sender leaves; kicked_sender is kicked by owner.
    let leave_resp = srv
        .delete(
            &left_sender.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, left_sender.user.id),
        )
        .await;
    assert_eq!(leave_resp.status(), StatusCode::NO_CONTENT);

    let kick_resp = srv
        .delete(
            &owner.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/members/{}",
                group.id, kicked_sender.user.id
            ),
        )
        .await;
    assert_eq!(kick_resp.status(), StatusCode::NO_CONTENT);

    // --- EDIT matrix ---
    let edit_path = format!("/api/v1/chats/{}/messages/{}", group.id, m_self.id);
    let edit_req = EditMessageRequest {
        body: "edited by sender".to_owned(),
    };

    // Sender edits own message -> 200 OK.
    let ok_edit = srv
        .patch_json(&sender.tokens.access_token, &edit_path, &edit_req)
        .await;
    assert_eq!(ok_edit.status(), StatusCode::OK);
    let edited_dto: MessageDto = ok_edit.json().await.expect("edited dto");
    assert_eq!(edited_dto.body, "edited by sender");
    assert!(edited_dto.edited_at.is_some());

    // Group owner, regular member, and active server admin cannot edit another user's message.
    for (label, tok) in [
        ("owner", &owner.tokens.access_token),
        ("member", &member.tokens.access_token),
        ("admin_member", &admin_member.tokens.access_token),
    ] {
        let resp = srv
            .patch_json(
                tok,
                &edit_path,
                &EditMessageRequest {
                    body: format!("hijack by {label}"),
                },
            )
            .await;
        assert_error(resp, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;
    }

    // Non-member server admin -> 403 NotMember.
    let outsider_edit = srv
        .patch_json(
            &admin_outsider.tokens.access_token,
            &edit_path,
            &EditMessageRequest {
                body: "outsider admin edit".to_owned(),
            },
        )
        .await;
    assert_error(outsider_edit, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    // Left and kicked senders cannot edit even their own previous messages -> 403 NotMember.
    let left_edit = srv
        .patch_json(
            &left_sender.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, m_left.id),
            &EditMessageRequest {
                body: "left edit".to_owned(),
            },
        )
        .await;
    assert_error(left_edit, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let kicked_edit = srv
        .patch_json(
            &kicked_sender.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, m_kicked.id),
            &EditMessageRequest {
                body: "kicked edit".to_owned(),
            },
        )
        .await;
    assert_error(kicked_edit, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    // --- DELETE matrix ---
    // Regular member cannot delete another user's message -> 403 Forbidden.
    let member_del = srv.delete(&member.tokens.access_token, &edit_path).await;
    assert_error(member_del, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    // Non-member server admin cannot delete -> 403 NotMember.
    let admin_out_del = srv
        .delete(&admin_outsider.tokens.access_token, &edit_path)
        .await;
    assert_error(admin_out_del, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    // Left and kicked senders cannot delete their own previous messages -> 403 NotMember.
    let left_del = srv
        .delete(
            &left_sender.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, m_left.id),
        )
        .await;
    assert_error(left_del, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let kicked_del = srv
        .delete(
            &kicked_sender.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, m_kicked.id),
        )
        .await;
    assert_error(kicked_del, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    // Sender deletes own message -> 204 No Content.
    let sender_del = srv.delete(&sender.tokens.access_token, &edit_path).await;
    assert_eq!(sender_del.status(), StatusCode::NO_CONTENT);

    // Group owner deletes sender's message -> 204 No Content.
    let owner_del = srv
        .delete(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, m_by_owner.id),
        )
        .await;
    assert_eq!(owner_del.status(), StatusCode::NO_CONTENT);

    // Active server admin deletes sender's message -> 204 No Content.
    let admin_del = srv
        .delete(
            &admin_member.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, m_by_admin.id),
        )
        .await;
    assert_eq!(admin_del.status(), StatusCode::NO_CONTENT);

    // --- Already-deleted message matrix ---
    // Sender editing own deleted message -> 409 MessageDeleted.
    let edit_deleted_sender = srv
        .patch_json(
            &sender.tokens.access_token,
            &edit_path,
            &EditMessageRequest {
                body: "after delete".to_owned(),
            },
        )
        .await;
    assert_error(
        edit_deleted_sender,
        StatusCode::CONFLICT,
        ErrorCode::MessageDeleted,
    )
    .await;

    // Non-sender editing deleted message -> 403 Forbidden (sender check precedes deleted check).
    let edit_deleted_owner = srv
        .patch_json(
            &owner.tokens.access_token,
            &edit_path,
            &EditMessageRequest {
                body: "owner after delete".to_owned(),
            },
        )
        .await;
    assert_error(
        edit_deleted_owner,
        StatusCode::FORBIDDEN,
        ErrorCode::Forbidden,
    )
    .await;

    // Re-deleting an already deleted message returns 409 MessageDeleted for any active member.
    for tok in [
        &sender.tokens.access_token,
        &owner.tokens.access_token,
        &admin_member.tokens.access_token,
        &member.tokens.access_token,
    ] {
        let re_del = srv.delete(tok, &edit_path).await;
        assert_error(re_del, StatusCode::CONFLICT, ErrorCode::MessageDeleted).await;
    }

    // History hides body, attachments, and reactions on deleted messages.
    let page: MessagesPageResponse = srv
        .get(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", group.id),
        )
        .await
        .json()
        .await
        .expect("messages page");
    for deleted_id in [m_self.id, m_by_owner.id, m_by_admin.id] {
        let dto = page
            .messages
            .iter()
            .find(|m| m.id == deleted_id)
            .expect("deleted message present as tombstone");
        assert!(dto.deleted_at.is_some());
        assert!(dto.body.is_empty());
        assert!(dto.attachments.is_empty());
        assert!(dto.reactions.is_empty());
    }
}

// ---------------------------------------------------------------------------
// 3. DM edit & delete permission matrix (peer, outsider, active/outsider admin)
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn dm_message_edit_and_delete_permission_matrix(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;

    let alice = srv.register("dm_alice", "d1").await;
    let bob = srv.register("dm_bob", "d2").await;
    let outsider = srv.register("dm_outsider", "d3").await;
    let admin_peer = srv.register("dm_admin_peer", "d4").await;
    let admin_outsider = srv.register("dm_admin_out", "d5").await;

    for uid in [admin_peer.user.id, admin_outsider.user.id] {
        sqlx::query("UPDATE users SET is_admin = TRUE WHERE id = $1")
            .bind(uid)
            .execute(&pool)
            .await
            .expect("promote admin");
    }

    let dm_ab = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;
    let m1 = srv
        .send_message(&alice.tokens.access_token, dm_ab.id, "hello bob")
        .await;
    let m1_path = format!("/api/v1/chats/{}/messages/{}", dm_ab.id, m1.id);

    // Alice edits own DM message -> 200 OK.
    let alice_edit = srv
        .patch_json(
            &alice.tokens.access_token,
            &m1_path,
            &EditMessageRequest {
                body: "hello bob edited".to_owned(),
            },
        )
        .await;
    assert_eq!(alice_edit.status(), StatusCode::OK);

    // Bob (DM peer) cannot edit or delete Alice's message -> 403 Forbidden.
    let bob_edit = srv
        .patch_json(
            &bob.tokens.access_token,
            &m1_path,
            &EditMessageRequest {
                body: "bob hijack".to_owned(),
            },
        )
        .await;
    assert_error(bob_edit, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    let bob_del = srv.delete(&bob.tokens.access_token, &m1_path).await;
    assert_error(bob_del, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    // Outsider and non-member admin cannot edit or delete -> 403 NotMember.
    for tok in [
        &outsider.tokens.access_token,
        &admin_outsider.tokens.access_token,
    ] {
        let e_resp = srv
            .patch_json(
                tok,
                &m1_path,
                &EditMessageRequest {
                    body: "nope".to_owned(),
                },
            )
            .await;
        assert_error(e_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

        let d_resp = srv.delete(tok, &m1_path).await;
        assert_error(d_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;
    }

    // Alice deletes own DM message -> 204; subsequent edit/delete -> 409 MessageDeleted.
    assert_eq!(
        srv.delete(&alice.tokens.access_token, &m1_path)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_error(
        srv.patch_json(
            &alice.tokens.access_token,
            &m1_path,
            &EditMessageRequest {
                body: "after".to_owned(),
            },
        )
        .await,
        StatusCode::CONFLICT,
        ErrorCode::MessageDeleted,
    )
    .await;
    assert_error(
        srv.delete(&alice.tokens.access_token, &m1_path).await,
        StatusCode::CONFLICT,
        ErrorCode::MessageDeleted,
    )
    .await;

    // DM with a server admin peer: admin cannot edit Alice's message (403 Forbidden),
    // but CAN delete it because admin is an active member with `is_admin == true`.
    let dm_admin = srv
        .create_dm(&alice.tokens.access_token, admin_peer.user.id)
        .await;
    let m_adm = srv
        .send_message(&alice.tokens.access_token, dm_admin.id, "hello admin")
        .await;
    let m_adm_path = format!("/api/v1/chats/{}/messages/{}", dm_admin.id, m_adm.id);

    let admin_edit = srv
        .patch_json(
            &admin_peer.tokens.access_token,
            &m_adm_path,
            &EditMessageRequest {
                body: "admin edit".to_owned(),
            },
        )
        .await;
    assert_error(admin_edit, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    let admin_del = srv
        .delete(&admin_peer.tokens.access_token, &m_adm_path)
        .await;
    assert_eq!(admin_del.status(), StatusCode::NO_CONTENT);
}

// ---------------------------------------------------------------------------
// 4. Reactions & search permission matrix + deleted message redaction
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn reactions_and_search_permission_matrix_and_deleted_redaction(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;

    let owner = srv.register("rs_owner", "d1").await;
    let sender = srv.register("rs_sender", "d2").await;
    let member = srv.register("rs_member", "d3").await;
    let admin_member = srv.register("rs_admin_mem", "d4").await;
    let admin_outsider = srv.register("rs_admin_out", "d5").await;
    let left_member = srv.register("rs_left", "d6").await;
    let kicked_member = srv.register("rs_kicked", "d7").await;
    let dm_peer = srv.register("rs_dm_peer", "d8").await;

    for uid in [admin_member.user.id, admin_outsider.user.id] {
        sqlx::query("UPDATE users SET is_admin = TRUE WHERE id = $1")
            .bind(uid)
            .execute(&pool)
            .await
            .expect("promote admin");
    }

    let group = srv
        .create_group(
            &owner.tokens.access_token,
            "Reactions & Search Group",
            vec![
                sender.user.id,
                member.user.id,
                admin_member.user.id,
                left_member.user.id,
                kicked_member.user.id,
            ],
        )
        .await;

    let msg_react = srv
        .send_message(
            &sender.tokens.access_token,
            group.id,
            "alpha_unique_token_100% literal",
        )
        .await;
    let msg_edit = srv
        .send_message(
            &sender.tokens.access_token,
            group.id,
            "before_edit_needle_xyz",
        )
        .await;

    // Remove left_member (self-leave) and kicked_member (kicked by owner).
    assert_eq!(
        srv.delete(
            &left_member.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, left_member.user.id),
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        srv.delete(
            &owner.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/members/{}",
                group.id, kicked_member.user.id
            ),
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );

    // --- Reactions: active members (sender, owner, member, admin_member) ---
    let thumbs_path = format!(
        "/api/v1/chats/{}/messages/{}/reactions/%F0%9F%91%8D",
        group.id, msg_react.id
    );
    let fire_path = format!(
        "/api/v1/chats/{}/messages/{}/reactions/%F0%9F%94%A5",
        group.id, msg_react.id
    );

    for tok in [
        &sender.tokens.access_token,
        &owner.tokens.access_token,
        &member.tokens.access_token,
        &admin_member.tokens.access_token,
    ] {
        assert_eq!(
            srv.put_empty(tok, &thumbs_path).await.status(),
            StatusCode::NO_CONTENT
        );
    }
    // Idempotent duplicate add by sender -> 204 No Content.
    assert_eq!(
        srv.put_empty(&sender.tokens.access_token, &thumbs_path)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    // Only sender adds 🔥.
    assert_eq!(
        srv.put_empty(&sender.tokens.access_token, &fire_path)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    // Member calling DELETE on 🔥 (which only sender added) is a no-op and must NOT remove
    // sender's reaction.
    assert_eq!(
        srv.delete(&member.tokens.access_token, &fire_path)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    // Member removes own 👍.
    assert_eq!(
        srv.delete(&member.tokens.access_token, &thumbs_path)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    let page: MessagesPageResponse = srv
        .get(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", group.id),
        )
        .await
        .json()
        .await
        .expect("messages page");
    let hydrated = page
        .messages
        .iter()
        .find(|m| m.id == msg_react.id)
        .expect("msg_react in page");
    let thumbs = hydrated
        .reactions
        .iter()
        .find(|r| r.emoji == "👍")
        .expect("thumbs reaction");
    assert_eq!(thumbs.user_ids.len(), 3);
    assert!(!thumbs.user_ids.contains(&member.user.id));
    let fire = hydrated
        .reactions
        .iter()
        .find(|r| r.emoji == "🔥")
        .expect("fire reaction preserved");
    assert_eq!(fire.user_ids, vec![sender.user.id]);

    // Left, kicked, and outsider (including non-member admin) cannot add or remove reactions.
    for tok in [
        &left_member.tokens.access_token,
        &kicked_member.tokens.access_token,
        &admin_outsider.tokens.access_token,
        &dm_peer.tokens.access_token,
    ] {
        assert_error(
            srv.put_empty(tok, &thumbs_path).await,
            StatusCode::FORBIDDEN,
            ErrorCode::NotMember,
        )
        .await;
        assert_error(
            srv.delete(tok, &thumbs_path).await,
            StatusCode::FORBIDDEN,
            ErrorCode::NotMember,
        )
        .await;
    }

    // --- Search: active members succeed; edited message reflects new body; LIKE escaped ---
    let edit_resp = srv
        .patch_json(
            &sender.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, msg_edit.id),
            &EditMessageRequest {
                body: "after_edit_needle_abc".to_owned(),
            },
        )
        .await;
    assert_eq!(edit_resp.status(), StatusCode::OK);

    for tok in [
        &sender.tokens.access_token,
        &owner.tokens.access_token,
        &member.tokens.access_token,
        &admin_member.tokens.access_token,
    ] {
        let found: SearchMessagesResponse = srv
            .get(
                tok,
                &format!("/api/v1/chats/{}/search?q=after_edit_needle_abc", group.id),
            )
            .await
            .json()
            .await
            .expect("search new body");
        assert_eq!(found.messages.len(), 1);
        assert_eq!(found.messages[0].id, msg_edit.id);
    }

    // Old body before edit no longer matches search.
    let old_search: SearchMessagesResponse = srv
        .get(
            &sender.tokens.access_token,
            &format!("/api/v1/chats/{}/search?q=before_edit_needle_xyz", group.id),
        )
        .await
        .json()
        .await
        .expect("search old body");
    assert!(old_search.messages.is_empty());

    // LIKE wildcard '%' is escaped: matches only the message containing a literal '%'.
    let pct_search: SearchMessagesResponse = srv
        .get(
            &sender.tokens.access_token,
            &format!("/api/v1/chats/{}/search?q=%25", group.id),
        )
        .await
        .json()
        .await
        .expect("search literal percent");
    assert_eq!(pct_search.messages.len(), 1);
    assert_eq!(pct_search.messages[0].id, msg_react.id);

    // Left, kicked, and non-member (including admin_outsider) cannot search -> 403 NotMember.
    for tok in [
        &left_member.tokens.access_token,
        &kicked_member.tokens.access_token,
        &admin_outsider.tokens.access_token,
        &dm_peer.tokens.access_token,
    ] {
        assert_error(
            srv.get(
                tok,
                &format!("/api/v1/chats/{}/search?q=alpha_unique_token", group.id),
            )
            .await,
            StatusCode::FORBIDDEN,
            ErrorCode::NotMember,
        )
        .await;
    }

    // --- Delete msg_react: reactions become 409 MessageDeleted and search excludes it ---
    assert_eq!(
        srv.delete(
            &sender.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", group.id, msg_react.id),
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );

    for tok in [
        &sender.tokens.access_token,
        &owner.tokens.access_token,
        &member.tokens.access_token,
        &admin_member.tokens.access_token,
    ] {
        assert_error(
            srv.put_empty(tok, &thumbs_path).await,
            StatusCode::CONFLICT,
            ErrorCode::MessageDeleted,
        )
        .await;
        assert_error(
            srv.delete(tok, &thumbs_path).await,
            StatusCode::CONFLICT,
            ErrorCode::MessageDeleted,
        )
        .await;
    }

    // Left/kicked members still get 403 NotMember even on a deleted message.
    assert_error(
        srv.put_empty(&left_member.tokens.access_token, &thumbs_path)
            .await,
        StatusCode::FORBIDDEN,
        ErrorCode::NotMember,
    )
    .await;

    let deleted_search: SearchMessagesResponse = srv
        .get(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/search?q=alpha_unique_token", group.id),
        )
        .await
        .json()
        .await
        .expect("search after delete");
    assert!(deleted_search.messages.is_empty());

    // --- DM peer reactions and search ---
    let dm = srv
        .create_dm(&sender.tokens.access_token, dm_peer.user.id)
        .await;
    let dm_msg = srv
        .send_message(&sender.tokens.access_token, dm.id, "dm_secret_needle_42")
        .await;
    let dm_react_path = format!(
        "/api/v1/chats/{}/messages/{}/reactions/%F0%9F%91%8D",
        dm.id, dm_msg.id
    );

    assert_eq!(
        srv.put_empty(&dm_peer.tokens.access_token, &dm_react_path)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        srv.delete(&dm_peer.tokens.access_token, &dm_react_path)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_error(
        srv.put_empty(&member.tokens.access_token, &dm_react_path)
            .await,
        StatusCode::FORBIDDEN,
        ErrorCode::NotMember,
    )
    .await;

    let dm_search: SearchMessagesResponse = srv
        .get(
            &dm_peer.tokens.access_token,
            &format!("/api/v1/chats/{}/search?q=dm_secret_needle_42", dm.id),
        )
        .await
        .json()
        .await
        .expect("dm search");
    assert_eq!(dm_search.messages.len(), 1);
    assert_eq!(dm_search.messages[0].id, dm_msg.id);

    assert_error(
        srv.get(
            &member.tokens.access_token,
            &format!("/api/v1/chats/{}/search?q=dm_secret_needle_42", dm.id),
        )
        .await,
        StatusCode::FORBIDDEN,
        ErrorCode::NotMember,
    )
    .await;
}

// ---------------------------------------------------------------------------
// 3. Static invite rotation TOCTOU barrier (FOR SHARE vs UPDATE)
// ---------------------------------------------------------------------------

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
async fn register_blocks_on_static_invite_rotation_and_rejects_old_code_after_commit(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let old_invite = srv.static_invite.clone();

    let keys = CryptoKeys::derive(&[0x5Cu8; 32]).expect("derive keys");
    let new_code = generate_invite_code();
    assert_ne!(new_code, old_invite);
    let new_hash = sha256_bytes(&new_code);
    let (new_encrypted, new_nonce) = keys.encrypt_invite(&new_code).expect("encrypt new invite");

    // Hold an uncommitted UPDATE on `server_settings (id = 1)` simulating an in-flight
    // static invite rotation. Concurrent registration must block on `FOR SHARE` and then
    // re-evaluate against the committed new hash instead of accepting the rotated-out code.
    let mut rotate_tx = pool.begin().await.expect("begin rotate tx");
    sqlx::query(
        "UPDATE server_settings \
         SET static_invite_code_hash = $1, \
             static_invite_code_encrypted = $2, \
             static_invite_nonce = $3, \
             updated_at = now() \
         WHERE id = 1",
    )
    .bind(new_hash.as_slice())
    .bind(new_encrypted.as_slice())
    .bind(new_nonce.as_slice())
    .execute(&mut *rotate_tx)
    .await
    .expect("update static invite in tx");

    let client = srv.client.clone();
    let register_url = srv.url("/api/v1/auth/register");
    let ip = srv.alloc_ip();
    let reg_task = tokio::spawn(async move {
        client
            .post(&register_url)
            .header("x-forwarded-for", &ip)
            .json(&RegisterRequest {
                username: "alice_invite_toctou".to_owned(),
                display_name: "Alice TOCTOU".to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: "linux-desktop".to_owned(),
                invite_code: Some(old_invite),
            })
            .send()
            .await
            .expect("send register with old invite")
    });

    wait_for_lock_waiter(&pool, "FROM server_settings WHERE id = 1 FOR SHARE").await;
    assert!(
        !reg_task.is_finished(),
        "register must remain blocked until static invite rotation commits"
    );

    rotate_tx.commit().await.expect("commit rotate tx");

    let resp = reg_task.await.expect("join register task");
    assert_error(resp, StatusCode::FORBIDDEN, ErrorCode::InviteInvalid).await;

    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = $1")
        .bind("alice_invite_toctou")
        .fetch_one(&pool)
        .await
        .expect("count users");
    assert_eq!(user_count, 0);

    // Registration with the newly committed static invite code succeeds.
    let ip2 = srv.alloc_ip();
    let ok_resp = srv
        .client
        .post(srv.url("/api/v1/auth/register"))
        .header("x-forwarded-for", &ip2)
        .json(&RegisterRequest {
            username: "alice_invite_toctou".to_owned(),
            display_name: "Alice TOCTOU".to_owned(),
            password: "StrongPassword123!".to_owned(),
            device_label: "linux-desktop".to_owned(),
            invite_code: Some(new_code),
        })
        .send()
        .await
        .expect("send register with new invite");
    assert_eq!(ok_resp.status(), StatusCode::CREATED);
}
