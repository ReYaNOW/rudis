//! Regression tests for `WsHub` fixes I3, I4, and I5.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test ws_calls_regressions_ws -- --ignored --test-threads=4`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AuthResponse, ChatDto, ClientWsFrame, CreateDmRequest, EditMessageRequest, ErrorCode,
    LoginRequest, MessageDto, RegisterRequest, SendMessageRequest, ServerWsFrame, WsTicketResponse,
};
use rudis_server::config::{EventHub, ServerConfig, init_crypto_provider};
use rudis_server::livekit::HttpLiveKitClient;
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::PgPool;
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
    state: AppState,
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
            std::env::temp_dir().join(format!("rudis-ws-reg-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x5Du8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_internal_url = "http://127.0.0.1:1".to_owned();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "test-lk-key".to_owned();
        cfg.livekit_api_secret = "test-lk-secret-32-bytes-minimum!!".to_owned();

        let lk_client = Arc::new(HttpLiveKitClient::from_config(&cfg));
        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), ws_cfg));
        let state = AppState::with_ws_hub(pool.clone(), cfg, lk_client, ws_hub).expect("app state");
        bootstrap_db(&pool, &state.keys)
            .await
            .expect("bootstrap_db");

        let row: (Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT static_invite_code_encrypted, static_invite_nonce FROM server_settings WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .expect("load static invite");
        let static_invite = state
            .keys
            .decrypt_invite(&row.0, &row.1)
            .expect("decrypt static invite");

        let app = build_router(state.clone());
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
            client: Client::new(),
            static_invite,
            storage_dir,
            state,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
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

    async fn register(&self, username: &str, display_name: &str) -> AuthResponse {
        let resp = self
            .client
            .post(self.url("/api/v1/auth/register"))
            .json(&RegisterRequest {
                username: username.to_owned(),
                display_name: display_name.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: "device-1".to_owned(),
                invite_code: Some(self.static_invite.clone()),
            })
            .send()
            .await
            .expect("register");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("register json")
    }

    async fn login(&self, username: &str, device_label: &str) -> AuthResponse {
        let resp = self
            .client
            .post(self.url("/api/v1/auth/login"))
            .json(&LoginRequest {
                username: username.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: device_label.to_owned(),
            })
            .send()
            .await
            .expect("login");
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.expect("login json")
    }

    async fn create_dm(&self, token: &str, peer_user_id: Uuid) -> ChatDto {
        let resp = self
            .post_json(token, "/api/v1/chats/dm", &CreateDmRequest { peer_user_id })
            .await;
        assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK);
        resp.json().await.expect("dm json")
    }

    async fn ws_ticket(&self, token: &str) -> String {
        let resp = self.post_empty(token, "/api/v1/ws-ticket").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let parsed: WsTicketResponse = resp.json().await.expect("ws ticket json");
        parsed.ticket
    }

    async fn ws_connect_raw(&self) -> WsClient {
        let (ws, _) = connect_async(&self.ws_url).await.expect("ws connect");
        ws
    }

    async fn ws_connect_hello(
        &self,
        token: &str,
        cursors: BTreeMap<Uuid, i64>,
    ) -> (WsClient, ServerWsFrame) {
        let ticket = self.ws_ticket(token).await;
        let mut ws = self.ws_connect_raw().await;
        ws_send(
            &mut ws,
            &ClientWsFrame::Hello {
                ticket,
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
            Some(Ok(WsMessage::Ping(p))) => {
                let _ = ws.send(WsMessage::Pong(p)).await;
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

// ---------------------------------------------------------------------------
// I3: Full outbound queue closes slow consumer and never drops SessionRevoked
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn ws_i3_slow_consumer_and_revoke_close_even_when_outbound_queue_full(pool: PgPool) {
    let srv = TestServer::start(pool, WsHubConfig::default()).await;
    let alice = srv.register("alice_i3", "Alice").await;
    let bob = srv.register("bob_i3", "Bob").await;
    let alice2 = srv.login("alice_i3", "device-2").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let (mut ws1, _) = srv
        .ws_connect_hello(&alice.tokens.access_token, BTreeMap::new())
        .await;
    let (mut ws2, _) = srv
        .ws_connect_hello(&alice2.tokens.access_token, BTreeMap::new())
        .await;

    // Overflow CONN_CHANNEL_CAPACITY (512) without reading on either socket.
    for seq in 1..=600_i64 {
        srv.state
            .ws_hub
            .publish_chat_event(
                dm.id,
                ServerWsFrame::ChatUpdated {
                    chat_id: dm.id,
                    event_seq: seq,
                    title: None,
                },
            )
            .await;
    }

    // Revoke session 2 even though its bounded mpsc queue is already full.
    srv.state
        .ws_hub
        .revoke_sessions(alice.user.id, vec![alice2.tokens.session_id])
        .await;

    let revoked = ws_wait_for(&mut ws2, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::SessionRevoked { session_id } if *session_id == alice2.tokens.session_id
        )
    })
    .await;
    assert!(
        revoked.is_some(),
        "revoked session must receive SessionRevoked even when outbound queue is full"
    );
    assert!(
        ws_recv_timeout(&mut ws2, Duration::from_millis(300))
            .await
            .is_none(),
        "revoked socket must close"
    );

    let slow_err = ws_wait_for(&mut ws1, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::Error { error } if error.code == ErrorCode::ServiceUnavailable
        )
    })
    .await;
    assert!(
        slow_err.is_some(),
        "slow consumer must receive ServiceUnavailable close frame on queue overflow"
    );
    assert!(
        ws_recv_timeout(&mut ws1, Duration::from_millis(300))
            .await
            .is_none(),
        "slow consumer socket must close"
    );
}

// ---------------------------------------------------------------------------
// I4: Session revoked before HelloAck is rejected and unregistered cleanly
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn ws_i4_revoked_session_rejected_before_hello_ack_and_unregistered(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice = srv.register("alice_i4", "Alice").await;

    // Case A: revoked in Postgres after ticket issuance, before Hello is processed.
    let ticket_a = srv.ws_ticket(&alice.tokens.access_token).await;
    let mut ws_a = srv.ws_connect_raw().await;
    sqlx::query("UPDATE sessions SET revoked_at = now() WHERE id = $1")
        .bind(alice.tokens.session_id)
        .execute(&pool)
        .await
        .expect("revoke session in DB");
    ws_send(
        &mut ws_a,
        &ClientWsFrame::Hello {
            ticket: ticket_a,
            cursors: BTreeMap::new(),
            capabilities: Vec::new(),
        },
    )
    .await;
    let frame_a = ws_recv_timeout(&mut ws_a, Duration::from_secs(3))
        .await
        .expect("revocation frame");
    assert!(
        matches!(
            &frame_a,
            ServerWsFrame::SessionRevoked { session_id } if *session_id == alice.tokens.session_id
        ) || matches!(
            &frame_a,
            ServerWsFrame::Error { error } if error.code == ErrorCode::SessionRevoked
        ),
        "expected SessionRevoked rejection, got {frame_a:?}"
    );
    assert!(
        ws_recv_timeout(&mut ws_a, Duration::from_millis(300))
            .await
            .is_none(),
        "revoked handshake socket must close"
    );

    // Case B: revoked in-memory via SessionCache before Hello completes.
    let alice2 = srv.login("alice_i4", "device-2").await;
    let ticket_b = srv.ws_ticket(&alice2.tokens.access_token).await;
    let mut ws_b = srv.ws_connect_raw().await;
    srv.state.sessions.mark_revoked(&[alice2.tokens.session_id]);
    ws_send(
        &mut ws_b,
        &ClientWsFrame::Hello {
            ticket: ticket_b,
            cursors: BTreeMap::new(),
            capabilities: Vec::new(),
        },
    )
    .await;
    let frame_b = ws_recv_timeout(&mut ws_b, Duration::from_secs(3))
        .await
        .expect("revocation frame");
    assert!(
        matches!(
            &frame_b,
            ServerWsFrame::SessionRevoked { session_id } if *session_id == alice2.tokens.session_id
        ) || matches!(
            &frame_b,
            ServerWsFrame::Error { error } if error.code == ErrorCode::SessionRevoked
        ),
        "expected SessionRevoked rejection, got {frame_b:?}"
    );
    assert!(
        !srv.state
            .ws_hub
            .online_user_ids_sync()
            .contains(&alice.user.id),
        "rejected handshake must not leave user online"
    );
}

// ---------------------------------------------------------------------------
// I5: Presence grace timer does not emit offline after reconnect
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn ws_i5_presence_grace_does_not_emit_offline_after_reconnect(pool: PgPool) {
    let srv = TestServer::start(
        pool,
        WsHubConfig {
            presence_grace: Duration::from_millis(500),
            ..WsHubConfig::default()
        },
    )
    .await;
    let alice = srv.register("alice_i5", "Alice").await;
    let bob = srv.register("bob_i5", "Bob").await;

    let (mut bob_ws, _) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;
    let (alice_ws1, _) = srv
        .ws_connect_hello(&alice.tokens.access_token, BTreeMap::new())
        .await;

    let online_ev = ws_wait_for(&mut bob_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: true, .. }
                if *user_id == alice.user.id
        )
    })
    .await;
    assert!(online_ev.is_some(), "bob must observe alice coming online");

    // Disconnect alice, then reconnect before grace expires.
    drop(alice_ws1);
    tokio::time::sleep(Duration::from_millis(40)).await;
    let (_alice_ws2, _) = srv
        .ws_connect_hello(&alice.tokens.access_token, BTreeMap::new())
        .await;

    let stale_offline = ws_wait_for(&mut bob_ws, Duration::from_millis(700), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: false, .. }
                if *user_id == alice.user.id
        )
    })
    .await;
    assert!(
        stale_offline.is_none(),
        "stale offline broadcast must not fire after reconnect: {stale_offline:?}"
    );
    assert!(
        srv.state
            .ws_hub
            .online_user_ids_sync()
            .contains(&alice.user.id),
        "alice must remain online"
    );
}

// ---------------------------------------------------------------------------
// A3: Soft-deleted message redacts historical chat_events for WS replay
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn ws_a3_deleted_message_redacts_chat_events_replay(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice = srv.register("alice_a3", "Alice").await;
    let bob = srv.register("bob_a3", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // Baseline message (event_seq = 1).
    let resp1 = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: "public baseline".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            },
        )
        .await;
    assert_eq!(resp1.status(), StatusCode::CREATED);

    // Secret message created (event_seq = 2), edited (event_seq = 3), then soft-deleted (event_seq = 4).
    let resp2 = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: "top-secret-original".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            },
        )
        .await;
    assert_eq!(resp2.status(), StatusCode::CREATED);
    let msg2: MessageDto = resp2.json().await.expect("msg2 json");

    let edit_resp = srv
        .patch_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, msg2.id),
            &EditMessageRequest {
                body: "top-secret-edited".to_owned(),
            },
        )
        .await;
    assert_eq!(edit_resp.status(), StatusCode::OK);

    let del_resp = srv
        .delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, msg2.id),
        )
        .await;
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    // Bob reconnects from cursor 1 and replays events 2..=4.
    let mut cursors = BTreeMap::new();
    cursors.insert(dm.id, 1);
    let (mut bob_ws, ack) = srv
        .ws_connect_hello(&bob.tokens.access_token, cursors)
        .await;

    match ack {
        ServerWsFrame::HelloAck { chats, .. } => {
            let summary = chats
                .iter()
                .find(|c| c.chat_id == dm.id)
                .expect("dm summary in HelloAck");
            assert_eq!(summary.last_event_seq, 4);
            assert!(
                !summary.resync_required,
                "redacting chat_events must preserve contiguous event_seq replay"
            );
        }
        other => panic!("expected HelloAck, got {other:?}"),
    }

    let f1 = ws_recv_timeout(&mut bob_ws, Duration::from_secs(3))
        .await
        .expect("replayed message_created");
    match f1 {
        ServerWsFrame::MessageCreated {
            chat_id,
            event_seq,
            message,
        } => {
            assert_eq!(chat_id, dm.id);
            assert_eq!(event_seq, 2);
            assert_eq!(message.id, msg2.id);
            assert!(
                message.body.is_empty(),
                "deleted message body must be redacted in replayed MessageCreated"
            );
            assert!(message.attachments.is_empty());
            assert!(message.reactions.is_empty());
            assert!(
                message.deleted_at.is_some(),
                "deleted_at must be populated in replayed MessageCreated"
            );
        }
        other => panic!("expected redacted MessageCreated, got {other:?}"),
    }

    let f2 = ws_recv_timeout(&mut bob_ws, Duration::from_secs(3))
        .await
        .expect("replayed message_edited");
    match f2 {
        ServerWsFrame::MessageEdited {
            chat_id,
            event_seq,
            message_id,
            body,
            ..
        } => {
            assert_eq!(chat_id, dm.id);
            assert_eq!(event_seq, 3);
            assert_eq!(message_id, msg2.id);
            assert!(
                body.is_empty(),
                "deleted message body must be redacted in replayed MessageEdited"
            );
        }
        other => panic!("expected redacted MessageEdited, got {other:?}"),
    }

    let f3 = ws_recv_timeout(&mut bob_ws, Duration::from_secs(3))
        .await
        .expect("replayed message_deleted");
    match f3 {
        ServerWsFrame::MessageDeleted {
            chat_id,
            event_seq,
            message_id,
            ..
        } => {
            assert_eq!(chat_id, dm.id);
            assert_eq!(event_seq, 4);
            assert_eq!(message_id, msg2.id);
        }
        other => panic!("expected MessageDeleted, got {other:?}"),
    }

    let leaked_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_events \
         WHERE chat_id = $1 \
           AND (payload::text LIKE '%top-secret-original%' \
                OR payload::text LIKE '%top-secret-edited%')",
    )
    .bind(dm.id)
    .fetch_one(&pool)
    .await
    .expect("count leaked chat_events");
    assert_eq!(leaked_rows, 0, "no deleted text may remain in chat_events");
}
