//! Deep integration tests for multi-device WebSocket hub delivery & presence refcount,
//! auth refresh rotation / reuse revocation / concurrent refresh / logout,
//! admin user deactivation (immediate session revocation & WS close),
//! and attachment download security headers (`nosniff`, `ETag`, active-MIME sanitization,
//! and `Content-Disposition` / filename sanitization).
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test evo_server_ws_auth_attachments -- --ignored --test-threads=4`

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderValue;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, ETAG, X_CONTENT_TYPE_OPTIONS};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    ApiError, AttachmentDto, AuthResponse, AuthTokensDto, ChatDto, ClientWsFrame, CreateDmRequest,
    ErrorCode, LoginRequest, MarkReadRequest, MarkReadResponse, MessageDto, RefreshRequest,
    RegisterRequest, SendMessageRequest, ServerWsFrame, UpdateAdminUserRequest, UserDto,
    UserSummaryDto, WsTicketResponse, sanitize_filename,
};
use rudis_server::config::{IpCidr, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::routes_attachments::format_content_disposition;
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tokio::sync::Barrier;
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
    async fn start(pool: PgPool, ws_cfg: WsHubConfig) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-evo-ws-auth-att-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let trusted_proxies = vec![IpCidr::parse("127.0.0.1/32").expect("loopback cidr")];
        let mut cfg = ServerConfig::for_test([0x79u8; 32], trusted_proxies);
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "evo-ws-lk-key".to_owned();
        cfg.livekit_api_secret = "evo-ws-lk-secret-32-bytes-min!!".to_owned();

        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), ws_cfg));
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
        self.register_with_ip(username, device_label, None).await
    }

    async fn register_with_ip(
        &self,
        username: &str,
        device_label: &str,
        client_ip: Option<&str>,
    ) -> AuthResponse {
        let mut req = self
            .client
            .post(self.url("/api/v1/auth/register"))
            .json(&RegisterRequest {
                username: username.to_owned(),
                display_name: username.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: device_label.to_owned(),
                invite_code: Some(self.static_invite.clone()),
            });
        if let Some(ip) = client_ip {
            req = req.header("x-forwarded-for", ip);
        }
        let resp = req.send().await.expect("register request");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("register json")
    }

    async fn login(&self, username: &str, device_label: &str) -> Response {
        self.client
            .post(self.url("/api/v1/auth/login"))
            .json(&LoginRequest {
                username: username.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: device_label.to_owned(),
            })
            .send()
            .await
            .expect("login request")
    }

    async fn refresh(&self, refresh_token: &str) -> Response {
        self.refresh_with_ip(refresh_token, None).await
    }

    async fn refresh_with_ip(&self, refresh_token: &str, client_ip: Option<&str>) -> Response {
        let mut req = self
            .client
            .post(self.url("/api/v1/auth/refresh"))
            .json(&RefreshRequest {
                refresh_token: refresh_token.to_owned(),
            });
        if let Some(ip) = client_ip {
            req = req.header("x-forwarded-for", ip);
        }
        req.send().await.expect("refresh request")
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

    async fn create_dm(&self, token: &str, peer_user_id: Uuid) -> ChatDto {
        let resp = self
            .post_json(token, "/api/v1/chats/dm", &CreateDmRequest { peer_user_id })
            .await;
        assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK);
        resp.json().await.expect("dm json")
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
        resp.json().await.expect("message json")
    }

    async fn upload_file(
        &self,
        token: &str,
        chat_id: Uuid,
        filename: &str,
        mime: &str,
        bytes: Vec<u8>,
    ) -> Response {
        let part = Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str(mime)
            .expect("valid mime");
        let form = Form::new().part("file", part);
        self.client
            .post(self.url(&format!("/api/v1/chats/{chat_id}/attachments?mode=file")))
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await
            .expect("upload file")
    }

    async fn ws_connect_hello(
        &self,
        token: &str,
        cursors: BTreeMap<Uuid, i64>,
    ) -> (WsClient, ServerWsFrame) {
        let ticket_resp = self.post_empty(token, "/api/v1/ws-ticket").await;
        assert_eq!(ticket_resp.status(), StatusCode::OK);
        let ticket: WsTicketResponse = ticket_resp.json().await.expect("ws ticket json");
        assert_eq!(ticket.expires_in_secs, 30);

        let (mut ws, _) = connect_async(&self.ws_url).await.expect("ws connect");
        ws_send(
            &mut ws,
            &ClientWsFrame::Hello {
                ticket: ticket.ticket,
                cursors,
                capabilities: Vec::new(),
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

async fn ws_wait_closed(ws: &mut WsClient, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let Ok(next) = tokio::time::timeout(remaining, ws.next()).await else {
            return false;
        };
        match next {
            Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => return true,
            Some(Ok(WsMessage::Ping(payload))) => {
                let _ = ws.send(WsMessage::Pong(payload)).await;
            }
            Some(Ok(_)) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Multi-device WebSocket hub delivery & presence refcount
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn multi_device_ws_delivery_and_presence_survives_single_disconnect(pool: PgPool) {
    let ws_cfg = WsHubConfig {
        presence_grace: Duration::from_millis(150),
        ..WsHubConfig::default()
    };
    let srv = TestServer::start(pool, ws_cfg).await;

    let alice_a = srv.register("alice_md", "device-a").await;
    let alice_b_resp = srv.login("alice_md", "device-b").await;
    assert_eq!(alice_b_resp.status(), StatusCode::OK);
    let alice_b: AuthResponse = alice_b_resp.json().await.expect("alice_b json");
    assert_ne!(alice_a.tokens.session_id, alice_b.tokens.session_id);

    let bob = srv.register("bob_md", "bob-device").await;
    let dm = srv
        .create_dm(&alice_a.tokens.access_token, bob.user.id)
        .await;

    // Bob connects first so he observes Alice's presence transitions.
    let (mut ws_bob, _) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;

    // Alice opens 2 simultaneous WS connections (device A and device B).
    let (mut ws_alice_a, _) = srv
        .ws_connect_hello(&alice_a.tokens.access_token, BTreeMap::new())
        .await;
    let (mut ws_alice_b, _) = srv
        .ws_connect_hello(&alice_b.tokens.access_token, BTreeMap::new())
        .await;

    let online_frame = ws_wait_for(&mut ws_bob, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: true, .. }
            if *user_id == alice_a.user.id
        )
    })
    .await;
    assert!(
        online_frame.is_some(),
        "Bob should observe Alice going online"
    );

    // Bob sends a message -> MessageCreated arrives on BOTH Alice device A and device B.
    let m1 = srv
        .send_message(&bob.tokens.access_token, dm.id, "hello both devices")
        .await;

    let recv_a = ws_wait_for(&mut ws_alice_a, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::MessageCreated { chat_id, message, .. }
            if *chat_id == dm.id && message.id == m1.id
        )
    })
    .await;
    assert!(recv_a.is_some(), "device A must receive MessageCreated m1");

    let recv_b = ws_wait_for(&mut ws_alice_b, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::MessageCreated { chat_id, message, .. }
            if *chat_id == dm.id && message.id == m1.id
        )
    })
    .await;
    assert!(recv_b.is_some(), "device B must receive MessageCreated m1");

    // Device A disconnects -> Alice must remain online past presence_grace (150ms).
    let _ = ws_alice_a.close(None).await;
    drop(ws_alice_a);

    let spurious_offline = ws_wait_for(&mut ws_bob, Duration::from_millis(400), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: false, .. }
            if *user_id == alice_a.user.id
        )
    })
    .await;
    assert!(
        spurious_offline.is_none(),
        "Bob must NOT receive offline presence while Alice device B is still connected"
    );

    // Directory endpoint also reports Alice as still online.
    let users_resp = srv.get(&bob.tokens.access_token, "/api/v1/users").await;
    assert_eq!(users_resp.status(), StatusCode::OK);
    let users: Vec<UserSummaryDto> = users_resp.json().await.expect("users list");
    let alice_summary = users
        .iter()
        .find(|u| u.id == alice_a.user.id)
        .expect("alice in user list");
    assert!(
        alice_summary.online,
        "Alice must remain online after single-device disconnect"
    );

    // Bob's next message continues arriving on device B.
    let m2 = srv
        .send_message(&bob.tokens.access_token, dm.id, "still reaching device B")
        .await;
    let recv_b2 = ws_wait_for(&mut ws_alice_b, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::MessageCreated { chat_id, message, .. }
            if *chat_id == dm.id && message.id == m2.id
        )
    })
    .await;
    assert!(recv_b2.is_some(), "device B must receive MessageCreated m2");

    // Typing from Bob is delivered to Alice's surviving device B.
    ws_send(&mut ws_bob, &ClientWsFrame::Typing { chat_id: dm.id }).await;
    let typing_frame = ws_wait_for(&mut ws_alice_b, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::Typing { chat_id, user_id }
            if *chat_id == dm.id && *user_id == bob.user.id
        )
    })
    .await;
    assert!(
        typing_frame.is_some(),
        "device B must receive Typing from Bob"
    );

    // Marking the chat read delivers ReadReceipt to Alice's surviving device B.
    let read_resp = srv
        .post_json(
            &alice_b.tokens.access_token,
            &format!("/api/v1/chats/{}/read", dm.id),
            &MarkReadRequest {
                last_read_seq: m2.seq,
            },
        )
        .await;
    assert_eq!(read_resp.status(), StatusCode::OK);
    let read_dto: MarkReadResponse = read_resp.json().await.expect("mark read json");
    assert_eq!(read_dto.chat_id, dm.id);
    assert_eq!(read_dto.last_read_seq, m2.seq);
    assert_eq!(read_dto.unread_count, 0);

    let receipt_frame = ws_wait_for(&mut ws_alice_b, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::ReadReceipt {
                chat_id,
                last_read_seq,
                unread_count,
            } if *chat_id == dm.id && *last_read_seq == m2.seq && *unread_count == 0
        )
    })
    .await;
    assert!(
        receipt_frame.is_some(),
        "device B must receive ReadReceipt after mark_read"
    );

    // Once device B also disconnects, Bob observes PresenceChanged(offline) after grace.
    let _ = ws_alice_b.close(None).await;
    drop(ws_alice_b);

    let offline_frame = ws_wait_for(&mut ws_bob, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: false, last_seen_at }
            if *user_id == alice_a.user.id && last_seen_at.is_some()
        )
    })
    .await;
    assert!(
        offline_frame.is_some(),
        "Bob must observe Alice going offline after her last device disconnects"
    );
}

// ---------------------------------------------------------------------------
// 2. Refresh rotation, reuse revocation, concurrent refresh, and logout
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn auth_refresh_rotation_reuse_revocation_and_logout(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;

    // --- Part A: Reuse after new_token_used revokes the entire session ---
    let alice = srv.register("alice_auth", "alice-laptop").await;
    let refresh_1 = alice.tokens.refresh_token.clone();

    let rot_resp = srv.refresh(&refresh_1).await;
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let tokens_2: AuthTokensDto = rot_resp.json().await.expect("rotated tokens");
    assert_eq!(tokens_2.session_id, alice.tokens.session_id);
    assert_ne!(tokens_2.refresh_token, refresh_1);

    // Using the new access token marks `new_token_used = TRUE`, closing the grace window.
    let me_ok = srv.get(&tokens_2.access_token, "/api/v1/me").await;
    assert_eq!(me_ok.status(), StatusCode::OK);

    // Reusing old `refresh_1` must be rejected with 401 SessionRevoked and revoke the session.
    let reuse_resp = srv.refresh(&refresh_1).await;
    assert_eq!(reuse_resp.status(), StatusCode::UNAUTHORIZED);
    let reuse_err: ApiError = reuse_resp.json().await.expect("reuse error");
    assert_eq!(reuse_err.code, ErrorCode::SessionRevoked);

    // Both the newer refresh token and access token for that session are now revoked.
    let refresh_2_after = srv.refresh(&tokens_2.refresh_token).await;
    assert_eq!(refresh_2_after.status(), StatusCode::UNAUTHORIZED);
    let refresh_2_err: ApiError = refresh_2_after.json().await.expect("refresh_2 error");
    assert_eq!(refresh_2_err.code, ErrorCode::SessionRevoked);

    let me_revoked = srv.get(&tokens_2.access_token, "/api/v1/me").await;
    assert_eq!(me_revoked.status(), StatusCode::UNAUTHORIZED);
    let me_err: ApiError = me_revoked.json().await.expect("me revoked error");
    assert_eq!(me_err.code, ErrorCode::SessionRevoked);

    // --- Part B: Reuse after grace window expires (without new_token_used) also revokes ---
    let grace_login = srv.login("alice_auth", "alice-phone").await;
    assert_eq!(grace_login.status(), StatusCode::OK);
    let grace_auth: AuthResponse = grace_login.json().await.expect("grace login");
    let grace_r1 = grace_auth.tokens.refresh_token.clone();

    let grace_rot = srv.refresh(&grace_r1).await;
    assert_eq!(grace_rot.status(), StatusCode::OK);
    let grace_t2: AuthTokensDto = grace_rot.json().await.expect("grace rotated");

    // Backdate `rotated_at` beyond the 30-second grace window without using `grace_t2.access_token`.
    sqlx::query("UPDATE sessions SET rotated_at = now() - interval '60 seconds' WHERE id = $1")
        .bind(grace_auth.tokens.session_id)
        .execute(&pool)
        .await
        .expect("backdate rotated_at");

    let expired_reuse = srv.refresh(&grace_r1).await;
    assert_eq!(expired_reuse.status(), StatusCode::UNAUTHORIZED);
    let expired_err: ApiError = expired_reuse.json().await.expect("expired reuse error");
    assert_eq!(expired_err.code, ErrorCode::SessionRevoked);

    let grace_t2_after = srv.refresh(&grace_t2.refresh_token).await;
    assert_eq!(grace_t2_after.status(), StatusCode::UNAUTHORIZED);

    // --- Part C: Concurrent POST /auth/refresh (2 simultaneous via Barrier) never returns 500 ---
    // Use a distinct forwarded client IP so Parts A+B+C+D do not exhaust AUTH_MUTATION_RPM (10/min).
    let bob_ip = "198.51.100.10";
    let bob = srv
        .register_with_ip("bob_race", "bob-desktop", Some(bob_ip))
        .await;
    let refresh_url = srv.url("/api/v1/auth/refresh");
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::with_capacity(2);
    for _ in 0..2 {
        let client = srv.client.clone();
        let url = refresh_url.clone();
        let token = bob.tokens.refresh_token.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            client
                .post(url)
                .header("x-forwarded-for", bob_ip)
                .json(&RefreshRequest {
                    refresh_token: token,
                })
                .send()
                .await
                .expect("concurrent refresh")
        }));
    }

    let mut race_tokens = Vec::with_capacity(2);
    for handle in handles {
        let resp = handle.await.expect("join concurrent refresh");
        let status = resp.status();
        assert_ne!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "concurrent refresh must never fail with 500"
        );
        assert_eq!(
            status,
            StatusCode::OK,
            "concurrent refresh within grace window should succeed cleanly"
        );
        let tokens: AuthTokensDto = resp.json().await.expect("race tokens json");
        assert_eq!(tokens.session_id, bob.tokens.session_id);
        race_tokens.push(tokens);
    }
    assert_ne!(
        race_tokens[0].refresh_token, race_tokens[1].refresh_token,
        "each concurrent rotation must mint a distinct refresh token"
    );

    // Both access tokens from the concurrent grace rotation remain usable on /me.
    for tokens in &race_tokens {
        let me = srv.get(&tokens.access_token, "/api/v1/me").await;
        assert_eq!(me.status(), StatusCode::OK);
    }

    // --- Part D: POST /api/v1/auth/logout immediately revokes refresh token, access token & WS ---
    let carol_ip = "198.51.100.20";
    let carol = srv
        .register_with_ip("carol_logout", "carol-desktop", Some(carol_ip))
        .await;
    let (mut ws_carol, _) = srv
        .ws_connect_hello(&carol.tokens.access_token, BTreeMap::new())
        .await;

    let logout_resp = srv
        .post_empty(&carol.tokens.access_token, "/api/v1/auth/logout")
        .await;
    assert_eq!(logout_resp.status(), StatusCode::NO_CONTENT);

    // Open WS receives SessionRevoked and closes.
    let revoked_ws = ws_wait_for(&mut ws_carol, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::SessionRevoked { session_id }
            if *session_id == carol.tokens.session_id
        )
    })
    .await;
    assert!(
        revoked_ws.is_some(),
        "logout must deliver SessionRevoked to open WS"
    );
    assert!(
        ws_wait_closed(&mut ws_carol, Duration::from_secs(2)).await,
        "server must close WS after logout"
    );

    // Subsequent refresh and authenticated REST calls are rejected with 401 SessionRevoked.
    let refresh_after_logout = srv
        .refresh_with_ip(&carol.tokens.refresh_token, Some(carol_ip))
        .await;
    assert_eq!(refresh_after_logout.status(), StatusCode::UNAUTHORIZED);
    let refresh_logout_err: ApiError = refresh_after_logout.json().await.expect("logout err");
    assert_eq!(refresh_logout_err.code, ErrorCode::SessionRevoked);

    let me_after_logout = srv.get(&carol.tokens.access_token, "/api/v1/me").await;
    assert_eq!(me_after_logout.status(), StatusCode::UNAUTHORIZED);
    let me_logout_err: ApiError = me_after_logout.json().await.expect("me logout err");
    assert_eq!(me_logout_err.code, ErrorCode::SessionRevoked);
}

// ---------------------------------------------------------------------------
// 3. Admin user ban/disable revokes sessions and closes open WebSockets
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn admin_disable_user_revokes_sessions_and_closes_ws(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;

    let admin = srv.register("admin_ban", "admin-box").await;
    sqlx::query("UPDATE users SET is_admin = TRUE WHERE id = $1")
        .bind(admin.user.id)
        .execute(&pool)
        .await
        .expect("promote admin");

    let target = srv.register("target_user", "target-device").await;

    // Sanity check: target can use REST and has an active WebSocket connection.
    let me_before = srv.get(&target.tokens.access_token, "/api/v1/me").await;
    assert_eq!(me_before.status(), StatusCode::OK);

    let (mut ws_target, _) = srv
        .ws_connect_hello(&target.tokens.access_token, BTreeMap::new())
        .await;

    // Admin disables the target user.
    let disable_resp = srv
        .patch_json(
            &admin.tokens.access_token,
            &format!("/api/v1/admin/users/{}", target.user.id),
            &UpdateAdminUserRequest {
                is_admin: None,
                disabled: Some(true),
            },
        )
        .await;
    assert_eq!(disable_resp.status(), StatusCode::OK);
    let disabled_user: UserDto = disable_resp.json().await.expect("disabled user json");
    assert!(
        disabled_user.disabled_at.is_some(),
        "disabled_at must be set"
    );

    // Server sends SessionRevoked and closes the target's WebSocket.
    let revoked_frame = ws_wait_for(&mut ws_target, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::SessionRevoked { session_id }
            if *session_id == target.tokens.session_id
        )
    })
    .await;
    assert!(
        revoked_frame.is_some(),
        "disabled user's WS must receive SessionRevoked"
    );
    assert!(
        ws_wait_closed(&mut ws_target, Duration::from_secs(3)).await,
        "disabled user's WS must be closed by server"
    );

    // Subsequent REST calls and ws-ticket issuance with target's access token fail with 401/403.
    let me_after = srv.get(&target.tokens.access_token, "/api/v1/me").await;
    assert!(
        me_after.status() == StatusCode::UNAUTHORIZED || me_after.status() == StatusCode::FORBIDDEN,
        "expected 401/403 on /me after disable, got {}",
        me_after.status()
    );

    let ticket_after = srv
        .post_empty(&target.tokens.access_token, "/api/v1/ws-ticket")
        .await;
    assert!(
        ticket_after.status() == StatusCode::UNAUTHORIZED
            || ticket_after.status() == StatusCode::FORBIDDEN,
        "expected 401/403 on /ws-ticket after disable, got {}",
        ticket_after.status()
    );

    // Subsequent refresh with target's refresh token fails with 401/403.
    let refresh_after = srv.refresh(&target.tokens.refresh_token).await;
    assert!(
        refresh_after.status() == StatusCode::UNAUTHORIZED
            || refresh_after.status() == StatusCode::FORBIDDEN,
        "expected 401/403 on /auth/refresh after disable, got {}",
        refresh_after.status()
    );

    // Disabled user also cannot log back in (403 UserDisabled).
    let login_after = srv.login("target_user", "retry-device").await;
    assert_eq!(login_after.status(), StatusCode::FORBIDDEN);
    let login_err: ApiError = login_after.json().await.expect("login disabled error");
    assert_eq!(login_err.code, ErrorCode::UserDisabled);
}

// ---------------------------------------------------------------------------
// 4. Attachment download security headers (nosniff, ETag, XSS & filename sanitization)
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn attachment_download_headers_nosniff_etag_and_xss_filename_sanitization(pool: PgPool) {
    let srv = TestServer::start(pool, WsHubConfig::default()).await;

    let alice = srv.register("alice_att", "alice-box").await;
    let bob = srv.register("bob_att", "bob-box").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // --- (a) Dangerous filename with traversal, quotes, semicolons, and CRLF ---
    let raw_evil_name = "../../evil\"name;\r\nX-Injected: yes.txt";
    let sanitized_direct = sanitize_filename(raw_evil_name).expect("sanitize_filename");
    assert!(
        !sanitized_direct.contains("..")
            && !sanitized_direct.contains('/')
            && !sanitized_direct.contains('\\')
            && !sanitized_direct.contains('\r')
            && !sanitized_direct.contains('\n'),
        "sanitize_filename must strip traversal and control chars: {sanitized_direct:?}"
    );
    let disp_direct = format_content_disposition(&sanitized_direct);
    assert!(disp_direct.starts_with("attachment; filename=\""));
    assert!(disp_direct.contains("filename*=UTF-8''"));
    assert!(
        !disp_direct.contains('\r') && !disp_direct.contains('\n'),
        "Content-Disposition must never contain CRLF: {disp_direct:?}"
    );
    assert!(
        HeaderValue::from_str(&disp_direct).is_ok(),
        "formatted Content-Disposition must be a valid HTTP header value"
    );

    // Pure traversal filename is rejected outright with 400 Bad Request.
    let pure_traversal = srv
        .upload_file(
            &alice.tokens.access_token,
            dm.id,
            "../../..",
            "text/plain",
            b"nope".to_vec(),
        )
        .await;
    assert_eq!(pure_traversal.status(), StatusCode::BAD_REQUEST);

    // Multipart upload with raw CRLF in filename is rejected outright with 400 Bad Request
    // at multipart header parsing (defense against header injection).
    let crlf_upload = srv
        .upload_file(
            &alice.tokens.access_token,
            dm.id,
            raw_evil_name,
            "text/plain",
            b"crlf-rejected".to_vec(),
        )
        .await;
    assert_eq!(crlf_upload.status(), StatusCode::BAD_REQUEST);

    // Real HTTP upload with path traversal, quotes, and semicolons in filename succeeds
    // and sanitizes stored filename + Content-Disposition headers.
    let http_evil_name = "../../evil\"name;X-Injected.txt";
    let evil_upload = srv
        .upload_file(
            &alice.tokens.access_token,
            dm.id,
            http_evil_name,
            "text/plain",
            b"safe-text-payload".to_vec(),
        )
        .await;
    assert_eq!(evil_upload.status(), StatusCode::CREATED);
    let evil_dto: AttachmentDto = evil_upload.json().await.expect("evil upload json");
    assert!(
        !evil_dto.original_filename.contains("..")
            && !evil_dto.original_filename.contains('/')
            && !evil_dto.original_filename.contains('\\')
            && !evil_dto.original_filename.contains('\r')
            && !evil_dto.original_filename.contains('\n'),
        "stored original_filename must be sanitized: {:?}",
        evil_dto.original_filename
    );

    let evil_dl = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/attachments/{}", evil_dto.id),
        )
        .await;
    assert_eq!(evil_dl.status(), StatusCode::OK);
    assert!(
        evil_dl.headers().get("x-injected").is_none(),
        "CRLF header injection must not occur"
    );
    assert_eq!(
        evil_dl
            .headers()
            .get(X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let expected_evil_etag = format!("\"{}\"", evil_dto.sha256.as_deref().expect("sha256"));
    assert_eq!(
        evil_dl.headers().get(ETAG).and_then(|v| v.to_str().ok()),
        Some(expected_evil_etag.as_str())
    );
    let evil_disp = evil_dl
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .expect("Content-Disposition header");
    assert!(
        evil_disp.starts_with("attachment; filename=\""),
        "expected attachment Content-Disposition, got {evil_disp:?}"
    );
    assert!(
        evil_disp.contains("filename*=UTF-8''"),
        "expected RFC 5987 filename* parameter, got {evil_disp:?}"
    );
    assert!(
        !evil_disp.contains('\r') && !evil_disp.contains('\n') && !evil_disp.contains(".."),
        "Content-Disposition must not contain CRLF or path traversal: {evil_disp:?}"
    );
    let evil_bytes = evil_dl.bytes().await.expect("evil download bytes");
    assert_eq!(evil_bytes.as_ref(), b"safe-text-payload");

    // --- (b) Active HTML & SVG XSS payloads forced to application/octet-stream ---
    let xss_cases: [(&str, &str, &[u8]); 2] = [
        (
            "xss.html",
            "text/html",
            b"<!doctype html><html><body><script>alert(1)</script></body></html>",
        ),
        (
            "vector.svg",
            "image/svg+xml",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"></svg>",
        ),
    ];

    for (filename, declared_mime, payload) in xss_cases {
        let up = srv
            .upload_file(
                &alice.tokens.access_token,
                dm.id,
                filename,
                declared_mime,
                payload.to_vec(),
            )
            .await;
        assert_eq!(up.status(), StatusCode::CREATED, "upload {filename}");
        let dto: AttachmentDto = up.json().await.expect("xss attachment dto");
        assert_eq!(
            dto.mime_type, "application/octet-stream",
            "active MIME {declared_mime} must be forced to application/octet-stream"
        );

        let dl = srv
            .get(
                &alice.tokens.access_token,
                &format!("/api/v1/attachments/{}", dto.id),
            )
            .await;
        assert_eq!(dl.status(), StatusCode::OK, "download {filename}");
        assert_eq!(
            dl.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("application/octet-stream"),
            "download Content-Type for {filename} must be forced to application/octet-stream"
        );
        assert_eq!(
            dl.headers()
                .get(X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff"),
            "download for {filename} must set X-Content-Type-Options: nosniff"
        );
        let expected_etag = format!("\"{}\"", dto.sha256.as_deref().expect("sha256"));
        assert_eq!(
            dl.headers().get(ETAG).and_then(|v| v.to_str().ok()),
            Some(expected_etag.as_str()),
            "download for {filename} must include matching quoted SHA-256 ETag"
        );
        let disp = dl
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .expect("Content-Disposition for active file");
        assert!(
            disp.starts_with(&format!("attachment; filename=\"{filename}\"")),
            "expected attachment Content-Disposition for {filename}, got {disp:?}"
        );
        let body = dl.bytes().await.expect("download bytes");
        assert_eq!(body.as_ref(), payload);
    }
}
