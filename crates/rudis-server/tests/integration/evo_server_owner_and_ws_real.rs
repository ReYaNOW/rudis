//! Real Postgres + WebSocket integration tests for:
//! - Group owner transfer skipping disabled/deleted users on both member leave
//!   (`routes_chats.rs`) and admin deactivation (`routes_admin.rs`).
//! - Per-`(user_id, chat_id)` throttling of `ClientWsFrame::Typing` floods and
//!   rejection of non-member `Typing` frames (`ws_hub.rs`).
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test evo_server_owner_and_ws_real -- --ignored --test-threads=4`

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AddChatMemberRequest, AuthResponse, ChatDto, ChatMemberRole, ClientWsFrame, CreateDmRequest,
    CreateGroupRequest, ErrorCode, RegisterRequest, ServerWsFrame, UpdateAdminUserRequest,
    UpdateProfileRequest, UserDto, WsTicketResponse,
};
use rudis_server::config::{IpCidr, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

type WsClient = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct TestServer {
    base_url: String,
    ws_url: String,
    client: Client,
    static_invite: String,
    storage_dir: PathBuf,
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
            std::env::temp_dir().join(format!("rudis-evo-owner-ws-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let trusted_proxies = vec![IpCidr::parse("127.0.0.1/32").expect("loopback cidr")];
        let mut cfg = ServerConfig::for_test([0x7Bu8; 32], trusted_proxies);
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "evo-owner-ws-lk-key".to_owned();
        cfg.livekit_api_secret = "evo-owner-ws-lk-secret-32-bytes!".to_owned();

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
            ws_url: format!("ws://{addr}/api/v1/ws"),
            client: Client::builder().no_proxy().build().expect("http client"),
            static_invite,
            storage_dir,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn register(&self, username: &str, device_label: &str) -> AuthResponse {
        let resp = self
            .client
            .post(self.url("/api/v1/auth/register"))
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

    async fn post_empty(&self, token: &str, path: &str) -> Response {
        self.client
            .post(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("POST empty")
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
        assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK);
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

    async fn ws_connect_hello(
        &self,
        token: &str,
        cursors: BTreeMap<Uuid, i64>,
    ) -> (WsClient, ServerWsFrame) {
        let ticket_resp = self.post_empty(token, "/api/v1/ws-ticket").await;
        assert_eq!(ticket_resp.status(), StatusCode::OK);
        let ticket: WsTicketResponse = ticket_resp.json().await.expect("ws ticket json");

        let (mut ws, _) = connect_async(&self.ws_url).await.expect("ws connect");
        ws_send(
            &mut ws,
            &ClientWsFrame::Hello {
                ticket: ticket.ticket,
                cursors,
                capabilities: vec![rudis_proto::WS_CAP_USER_UPDATED.to_owned()],
            },
        )
        .await;
        let ack = ws_recv_timeout(&mut ws, Duration::from_secs(3))
            .await
            .expect("HelloAck");
        assert!(matches!(ack, ServerWsFrame::HelloAck { .. }), "got {ack:?}");
        (ws, ack)
    }
}

async fn ws_send(ws: &mut WsClient, frame: &ClientWsFrame) {
    let text = serde_json::to_string(frame).expect("serialize client frame");
    ws.send(WsMessage::Text(text.into()))
        .await
        .expect("ws send");
}

async fn ws_recv_timeout(ws: &mut WsClient, timeout: Duration) -> Option<ServerWsFrame> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let next = tokio::time::timeout(remaining, ws.next()).await.ok()?;
        match next {
            Some(Ok(WsMessage::Text(text))) => {
                let frame: ServerWsFrame =
                    serde_json::from_str(&text).expect("deserialize server frame");
                return Some(frame);
            }
            Some(Ok(WsMessage::Ping(payload))) => {
                let _ = ws.send(WsMessage::Pong(payload)).await;
            }
            Some(Ok(WsMessage::Pong(_))) => {}
            Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => return None,
            Some(Ok(WsMessage::Binary(_))) | Some(Ok(WsMessage::Frame(_))) => {}
        }
    }
}

async fn ws_wait_for<F>(ws: &mut WsClient, timeout: Duration, mut pred: F) -> Option<ServerWsFrame>
where
    F: FnMut(&ServerWsFrame) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let frame = ws_recv_timeout(ws, remaining).await?;
        if pred(&frame) {
            return Some(frame);
        }
    }
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn group_owner_leave_skips_disabled_and_deleted_members(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;

    let owner = srv.register("owner_leave", "desktop").await;
    let u2 = srv.register("oldest_disabled", "desktop").await;
    let u3 = srv.register("active_member", "desktop").await;

    // Group 1: u2 is disabled in `users` while still having `left_at IS NULL`.
    let group_disabled = srv
        .create_group(
            &owner.tokens.access_token,
            "Skip Disabled",
            vec![u2.user.id],
        )
        .await;
    let add_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group_disabled.id),
            &AddChatMemberRequest {
                user_id: u3.user.id,
            },
        )
        .await;
    assert!(add_resp.status().is_success());

    // Guarantee u2 has an earlier joined_at than u3.
    sqlx::query(
        "UPDATE chat_members \
         SET joined_at = now() - interval '10 seconds' \
         WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(group_disabled.id)
    .bind(u2.user.id)
    .execute(&pool)
    .await
    .expect("backdate u2 joined_at");

    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(u2.user.id)
        .execute(&pool)
        .await
        .expect("disable u2");

    let leave_resp = srv
        .delete(
            &owner.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/members/{}",
                group_disabled.id, owner.user.id
            ),
        )
        .await;
    assert_eq!(leave_resp.status(), StatusCode::NO_CONTENT);

    let u2_role: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group_disabled.id)
            .bind(u2.user.id)
            .fetch_one(&pool)
            .await
            .expect("u2 role");
    let u3_role: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group_disabled.id)
            .bind(u3.user.id)
            .fetch_one(&pool)
            .await
            .expect("u3 role");
    assert_eq!(u2_role, "member", "disabled u2 must not become owner");
    assert_eq!(u3_role, "owner", "active u3 must become the new owner");

    let chats_resp = srv.get(&u3.tokens.access_token, "/api/v1/chats").await;
    assert_eq!(chats_resp.status(), StatusCode::OK);
    let chats_dto: Vec<ChatDto> = chats_resp.json().await.expect("chats dto");
    let chat_dto = chats_dto
        .into_iter()
        .find(|c| c.id == group_disabled.id)
        .expect("group_disabled in chats");
    let u3_dto = chat_dto
        .members
        .iter()
        .find(|m| m.user_id == u3.user.id)
        .expect("u3 in members");
    assert_eq!(u3_dto.role, ChatMemberRole::Owner);

    // Group 2: u4 is soft-deleted (`deleted_at IS NOT NULL`) while still in `chat_members`.
    let u4 = srv.register("oldest_deleted", "desktop").await;
    let group_deleted = srv
        .create_group(&owner.tokens.access_token, "Skip Deleted", vec![u4.user.id])
        .await;
    let add_u3_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group_deleted.id),
            &AddChatMemberRequest {
                user_id: u3.user.id,
            },
        )
        .await;
    assert!(add_u3_resp.status().is_success());

    sqlx::query(
        "UPDATE chat_members \
         SET joined_at = now() - interval '10 seconds' \
         WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(group_deleted.id)
    .bind(u4.user.id)
    .execute(&pool)
    .await
    .expect("backdate u4 joined_at");

    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(u4.user.id)
        .execute(&pool)
        .await
        .expect("soft-delete u4");

    let leave_deleted_resp = srv
        .delete(
            &owner.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/members/{}",
                group_deleted.id, owner.user.id
            ),
        )
        .await;
    assert_eq!(leave_deleted_resp.status(), StatusCode::NO_CONTENT);

    let u4_role: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group_deleted.id)
            .bind(u4.user.id)
            .fetch_one(&pool)
            .await
            .expect("u4 role");
    let u3_role_2: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group_deleted.id)
            .bind(u3.user.id)
            .fetch_one(&pool)
            .await
            .expect("u3 role in group 2");
    assert_eq!(u4_role, "member", "deleted u4 must not become owner");
    assert_eq!(u3_role_2, "owner", "active u3 must become owner in group 2");
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn admin_disable_owner_skips_disabled_member(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;

    let admin = srv.register("admin_owner_xfer", "desktop").await;
    sqlx::query("UPDATE users SET is_admin = true WHERE id = $1")
        .bind(admin.user.id)
        .execute(&pool)
        .await
        .expect("promote admin");
    let owner = srv.register("group_owner_ban", "desktop").await;
    let u2 = srv.register("member_disabled", "desktop").await;
    let u3 = srv.register("member_active", "desktop").await;

    let group = srv
        .create_group(
            &owner.tokens.access_token,
            "Admin Transfer",
            vec![u2.user.id],
        )
        .await;
    let add_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group.id),
            &AddChatMemberRequest {
                user_id: u3.user.id,
            },
        )
        .await;
    assert!(add_resp.status().is_success());

    sqlx::query(
        "UPDATE chat_members \
         SET joined_at = now() - interval '10 seconds' \
         WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(group.id)
    .bind(u2.user.id)
    .execute(&pool)
    .await
    .expect("backdate u2 joined_at");

    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(u2.user.id)
        .execute(&pool)
        .await
        .expect("disable u2");

    let disable_resp = srv
        .patch_json(
            &admin.tokens.access_token,
            &format!("/api/v1/admin/users/{}", owner.user.id),
            &UpdateAdminUserRequest {
                is_admin: None,
                disabled: Some(true),
            },
        )
        .await;
    assert_eq!(disable_resp.status(), StatusCode::OK);

    let u2_role: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group.id)
            .bind(u2.user.id)
            .fetch_one(&pool)
            .await
            .expect("u2 role");
    let u3_role: String =
        sqlx::query_scalar("SELECT role FROM chat_members WHERE chat_id = $1 AND user_id = $2")
            .bind(group.id)
            .bind(u3.user.id)
            .fetch_one(&pool)
            .await
            .expect("u3 role");
    assert_eq!(
        u2_role, "member",
        "disabled u2 must not become owner on admin deactivation"
    );
    assert_eq!(
        u3_role, "owner",
        "active u3 must become owner on admin deactivation"
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn ws_typing_flood_is_throttled_and_non_member_is_rejected(pool: PgPool) {
    let srv = TestServer::start(pool).await;

    let alice = srv.register("typing_alice", "desktop").await;
    let bob = srv.register("typing_bob", "desktop").await;
    let outsider = srv.register("typing_outsider", "desktop").await;

    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let (mut ws_alice, _) = srv
        .ws_connect_hello(&alice.tokens.access_token, BTreeMap::new())
        .await;
    let (mut ws_bob, _) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;
    let (mut ws_outsider, _) = srv
        .ws_connect_hello(&outsider.tokens.access_token, BTreeMap::new())
        .await;

    // Alice floods 30 Typing frames back-to-back without pause.
    for _ in 0..30 {
        ws_send(&mut ws_alice, &ClientWsFrame::Typing { chat_id: dm.id }).await;
    }

    // Bob must receive the first Typing frame.
    let first = ws_wait_for(&mut ws_bob, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::Typing { chat_id, user_id }
                if *chat_id == dm.id && *user_id == alice.user.id
        )
    })
    .await;
    assert!(
        first.is_some(),
        "bob must receive the initial Typing frame from alice"
    );

    // No additional Typing frames should arrive within the throttle window.
    let mut extra_typing = 0usize;
    let drain_deadline = tokio::time::Instant::now() + Duration::from_millis(350);
    while let Some(remaining) = drain_deadline.checked_duration_since(tokio::time::Instant::now()) {
        let Some(frame) = ws_recv_timeout(&mut ws_bob, remaining).await else {
            break;
        };
        if matches!(
            frame,
            ServerWsFrame::Typing { chat_id, user_id }
                if chat_id == dm.id && user_id == alice.user.id
        ) {
            extra_typing += 1;
        }
    }
    assert_eq!(
        extra_typing, 0,
        "30 rapid Typing frames must be throttled to 1 delivered frame"
    );

    // Negative: non-member outsider receives Forbidden and Bob receives no Typing from outsider.
    ws_send(&mut ws_outsider, &ClientWsFrame::Typing { chat_id: dm.id }).await;
    let err_frame = ws_wait_for(&mut ws_outsider, Duration::from_secs(2), |f| {
        matches!(f, ServerWsFrame::Error { .. })
    })
    .await
    .expect("outsider must receive Error(Forbidden)");
    match err_frame {
        ServerWsFrame::Error { error } => {
            assert_eq!(error.code, ErrorCode::Forbidden);
        }
        other => panic!("expected Error frame, got {other:?}"),
    }

    let outsider_typing = ws_wait_for(&mut ws_bob, Duration::from_millis(250), |f| {
        matches!(
            f,
            ServerWsFrame::Typing { chat_id, user_id }
                if *chat_id == dm.id && *user_id == outsider.user.id
        )
    })
    .await;
    assert!(
        outsider_typing.is_none(),
        "bob must not receive Typing frames from a non-member"
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn patch_me_noop_skips_user_updated_broadcast_and_change_broadcasts_once(pool: PgPool) {
    let srv = TestServer::start(pool).await;

    let alice = srv.register("patchme_alice", "desktop").await;
    let bob = srv.register("patchme_bob", "desktop").await;

    let (mut ws_bob, _) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;

    // No-op PATCH /api/v1/me with the same display_name must return 200 OK
    // without broadcasting UserUpdated to connected WebSocket peers.
    let noop_resp = srv
        .patch_json(
            &alice.tokens.access_token,
            "/api/v1/me",
            &UpdateProfileRequest {
                display_name: alice.user.display_name.clone(),
            },
        )
        .await;
    assert_eq!(noop_resp.status(), StatusCode::OK);
    let noop_user: UserDto = noop_resp.json().await.expect("noop user dto");
    assert_eq!(noop_user.display_name, alice.user.display_name);

    let unexpected = ws_wait_for(
        &mut ws_bob,
        Duration::from_millis(300),
        |f| matches!(f, ServerWsFrame::UserUpdated { user } if user.id == alice.user.id),
    )
    .await;
    assert!(
        unexpected.is_none(),
        "no-op PATCH /me must not broadcast UserUpdated"
    );

    // Changing display_name must broadcast UserUpdated exactly once.
    let new_name = "Alice Renamed".to_owned();
    let change_resp = srv
        .patch_json(
            &alice.tokens.access_token,
            "/api/v1/me",
            &UpdateProfileRequest {
                display_name: new_name.clone(),
            },
        )
        .await;
    assert_eq!(change_resp.status(), StatusCode::OK);
    let changed_user: UserDto = change_resp.json().await.expect("changed user dto");
    assert_eq!(changed_user.display_name, new_name);

    let updated_frame = ws_wait_for(
        &mut ws_bob,
        Duration::from_secs(2),
        |f| matches!(f, ServerWsFrame::UserUpdated { user } if user.id == alice.user.id),
    )
    .await
    .expect("bob must receive UserUpdated on actual display_name change");
    match updated_frame {
        ServerWsFrame::UserUpdated { user } => {
            assert_eq!(user.display_name, new_name);
        }
        other => panic!("expected UserUpdated frame, got {other:?}"),
    }

    let duplicate = ws_wait_for(
        &mut ws_bob,
        Duration::from_millis(300),
        |f| matches!(f, ServerWsFrame::UserUpdated { user } if user.id == alice.user.id),
    )
    .await;
    assert!(
        duplicate.is_none(),
        "actual PATCH /me change must broadcast UserUpdated only once"
    );
}
