//! Integration tests for `rudis-server` WebSocket per-chat sync, presence refcount,
//! DM/group call FSM, multi-device `session_id` RBAC, LiveKit webhook verification,
//! and background reconciler.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test ws_calls -- --ignored --test-threads=4`.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State as AxumState;
use axum::http::StatusCode as AxumStatusCode;
use axum::routing::{get, post};
use axum::{Json as AxumJson, Router};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AddChatMemberRequest, ApiError, AuthResponse, CallDto, CallKind, CallParticipantState,
    CallStatus, CallTokenResponse, ChatDto, ClientWsFrame, CreateDmRequest, CreateGroupRequest,
    DependencyStatus, ErrorCode, LoginRequest, MessageDto, ReadyResponse, RegisterRequest,
    SendMessageRequest, ServerWsFrame, StartCallRequest, StartCallResponse, UpdateCallStateRequest,
    WsTicketResponse,
};
use rudis_server::config::{ServerConfig, init_crypto_provider};
use rudis_server::livekit::{HttpLiveKitClient, room_name_for_call, sign_webhook_jwt};
use rudis_server::routes_calls::reconcile_calls_once;
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_internal_router, build_router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Mock HTTP LiveKit Twirp server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum RoomQueryBehavior {
    Participants(Vec<String>),
    NotFound404,
    ServerError500,
}

#[derive(Debug)]
struct MockLiveKitState {
    healthy: bool,
    rooms: HashMap<String, RoomQueryBehavior>,
    deleted_rooms: Vec<String>,
    removed_participants: Vec<(String, String)>,
}

impl Default for MockLiveKitState {
    fn default() -> Self {
        Self {
            healthy: true,
            rooms: HashMap::new(),
            deleted_rooms: Vec::new(),
            removed_participants: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct MockLiveKitHandle {
    base_url: String,
    state: Arc<Mutex<MockLiveKitState>>,
}

impl MockLiveKitHandle {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(MockLiveKitState::default()));
        let app = Router::new()
            .route("/", get(mock_lk_health))
            .route(
                "/twirp/livekit.RoomService/ListParticipants",
                post(mock_lk_list_participants),
            )
            .route(
                "/twirp/livekit.RoomService/RemoveParticipant",
                post(mock_lk_remove_participant),
            )
            .route(
                "/twirp/livekit.RoomService/DeleteRoom",
                post(mock_lk_delete_room),
            )
            .with_state(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock livekit");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            base_url: format!("http://{addr}"),
            state,
        }
    }

    fn set_healthy(&self, healthy: bool) {
        self.state.lock().expect("lock").healthy = healthy;
    }

    fn set_room_participants(&self, room: &str, participants: Vec<String>) {
        self.state.lock().expect("lock").rooms.insert(
            room.to_owned(),
            RoomQueryBehavior::Participants(participants),
        );
    }

    fn set_room_not_found(&self, room: &str) {
        self.state
            .lock()
            .expect("lock")
            .rooms
            .insert(room.to_owned(), RoomQueryBehavior::NotFound404);
    }

    fn set_room_server_error(&self, room: &str) {
        self.state
            .lock()
            .expect("lock")
            .rooms
            .insert(room.to_owned(), RoomQueryBehavior::ServerError500);
    }

    fn deleted_rooms(&self) -> Vec<String> {
        self.state.lock().expect("lock").deleted_rooms.clone()
    }

    fn removed_participants(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .expect("lock")
            .removed_participants
            .clone()
    }
}

#[derive(Deserialize)]
struct MockRoomReq {
    room: String,
}

#[derive(Deserialize)]
struct MockRemoveReq {
    room: String,
    identity: String,
}

async fn mock_lk_health(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
) -> AxumStatusCode {
    if state.lock().expect("lock").healthy {
        AxumStatusCode::OK
    } else {
        AxumStatusCode::SERVICE_UNAVAILABLE
    }
}

async fn mock_lk_list_participants(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
    AxumJson(req): AxumJson<MockRoomReq>,
) -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    let guard = state.lock().expect("lock");
    if !guard.healthy {
        return (
            AxumStatusCode::SERVICE_UNAVAILABLE,
            AxumJson(json!({"code": "unavailable", "msg": "livekit down"})),
        );
    }
    match guard.rooms.get(&req.room) {
        Some(RoomQueryBehavior::Participants(ids)) => {
            let list: Vec<serde_json::Value> = ids
                .iter()
                .map(|id| json!({"identity": id, "sid": format!("PA_{id}")}))
                .collect();
            (AxumStatusCode::OK, AxumJson(json!({"participants": list})))
        }
        Some(RoomQueryBehavior::NotFound404) | None => (
            AxumStatusCode::NOT_FOUND,
            AxumJson(json!({"code": "not_found", "msg": "room does not exist"})),
        ),
        Some(RoomQueryBehavior::ServerError500) => (
            AxumStatusCode::INTERNAL_SERVER_ERROR,
            AxumJson(json!({"code": "internal", "msg": "boom"})),
        ),
    }
}

async fn mock_lk_remove_participant(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
    AxumJson(req): AxumJson<MockRemoveReq>,
) -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    let mut guard = state.lock().expect("lock");
    if !guard.healthy {
        return (
            AxumStatusCode::SERVICE_UNAVAILABLE,
            AxumJson(json!({"code": "unavailable"})),
        );
    }
    guard.removed_participants.push((req.room, req.identity));
    (AxumStatusCode::OK, AxumJson(json!({})))
}

async fn mock_lk_delete_room(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
    AxumJson(req): AxumJson<MockRoomReq>,
) -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    let mut guard = state.lock().expect("lock");
    if !guard.healthy {
        return (
            AxumStatusCode::SERVICE_UNAVAILABLE,
            AxumJson(json!({"code": "unavailable"})),
        );
    }
    guard.deleted_rooms.push(req.room);
    (AxumStatusCode::OK, AxumJson(json!({})))
}

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

type WsClient = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct TestServer {
    base_url: String,
    ws_url: String,
    internal_url: String,
    client: Client,
    static_invite: String,
    storage_dir: PathBuf,
    state: AppState,
    livekit: MockLiveKitHandle,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
    }
}

impl TestServer {
    async fn start(pool: PgPool, ws_cfg: WsHubConfig) -> Self {
        init_crypto_provider();
        let livekit = MockLiveKitHandle::start().await;

        let storage_dir =
            std::env::temp_dir().join(format!("rudis-ws-calls-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x5Cu8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_internal_url = livekit.base_url.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "test-lk-key".to_owned();
        cfg.livekit_api_secret = "test-lk-secret-32-bytes-minimum!!".to_owned();

        let lk_client = Arc::new(HttpLiveKitClient::from_config(&cfg));
        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), ws_cfg));
        let state = AppState::with_ws_hub(pool.clone(), cfg, lk_client, ws_hub).expect("app state");
        bootstrap_db(&pool, &state.keys)
            .await
            .expect("bootstrap_db");

        // Decrypt static invite code from server_settings.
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

        let internal_app = build_internal_router(state.clone());
        let internal_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind internal");
        let internal_addr = internal_listener.local_addr().expect("internal addr");
        tokio::spawn(async move {
            let _ = axum::serve(internal_listener, internal_app).await;
        });

        Self {
            base_url: format!("http://{addr}"),
            ws_url: format!("ws://{addr}/api/v1/ws"),
            internal_url: format!("http://{internal_addr}"),
            client: Client::new(),
            static_invite,
            storage_dir,
            state,
            livekit,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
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

    async fn post_call(&self, token: &str, call_id: Uuid, action: &str) -> Response {
        self.post_empty(token, &format!("/api/v1/calls/{call_id}/{action}"))
            .await
    }

    async fn start_call_empty(&self, token: &str, chat_id: Uuid) -> StartCallResponse {
        self.post_empty(token, &format!("/api/v1/chats/{chat_id}/calls"))
            .await
            .json()
            .await
            .expect("start call json")
    }

    async fn call_status(&self, call_id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&self.state.pool)
            .await
            .expect("call status")
    }

    async fn ws_ticket(&self, token: &str) -> String {
        let resp = self.post_empty(token, "/api/v1/ws-ticket").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let parsed: WsTicketResponse = resp.json().await.expect("ws ticket json");
        assert_eq!(parsed.expires_in_secs, 30);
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
// 1. ws_hello_subscribe_before_snapshot_and_resync_flags
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn ws_hello_subscribe_before_snapshot_and_resync_flags(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice = srv.register("alice", "Alice").await;
    let bob = srv.register("bob", "Bob").await;
    let charlie = srv.register("charlie", "Charlie").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;
    let other_dm = srv
        .create_dm(&bob.tokens.access_token, charlie.user.id)
        .await;

    // Negative: invalid JSON on first frame -> Error(BadRequest).
    let mut bad_ws = srv.ws_connect_raw().await;
    bad_ws
        .send(WsMessage::Text("{not-json".into()))
        .await
        .expect("send bad json");
    let err = ws_recv_timeout(&mut bad_ws, Duration::from_secs(2))
        .await
        .expect("error frame");
    assert!(matches!(
        err,
        ServerWsFrame::Error { error } if error.code == ErrorCode::BadRequest
    ));

    // Negative: single-use ticket cannot be reused.
    let ticket = srv.ws_ticket(&alice.tokens.access_token).await;
    let mut ws1 = srv.ws_connect_raw().await;
    ws_send(
        &mut ws1,
        &ClientWsFrame::Hello {
            ticket: ticket.clone(),
            cursors: BTreeMap::new(),
            capabilities: Vec::new(),
        },
    )
    .await;
    let ack1 = ws_recv_timeout(&mut ws1, Duration::from_secs(3))
        .await
        .expect("ack1");
    // New chat for client (empty cursors) -> resync_required = true.
    let ServerWsFrame::HelloAck { chats, .. } = ack1 else {
        panic!("expected HelloAck");
    };
    let summary = chats
        .iter()
        .find(|c| c.chat_id == dm.id)
        .expect("dm summary");
    assert!(summary.resync_required);

    // Reusing the same ticket must fail with Unauthorized.
    let mut reuse_ws = srv.ws_connect_raw().await;
    ws_send(
        &mut reuse_ws,
        &ClientWsFrame::Hello {
            ticket,
            cursors: BTreeMap::new(),
            capabilities: Vec::new(),
        },
    )
    .await;
    let reuse_err = ws_recv_timeout(&mut reuse_ws, Duration::from_secs(2))
        .await
        .expect("reuse err");
    assert!(matches!(
        reuse_err,
        ServerWsFrame::Error { error } if error.code == ErrorCode::Unauthorized
    ));

    // Negative: Typing in a chat Alice is NOT a member of -> Error(Forbidden).
    ws_send(
        &mut ws1,
        &ClientWsFrame::Typing {
            chat_id: other_dm.id,
        },
    )
    .await;
    let typing_err = ws_wait_for(&mut ws1, Duration::from_secs(2), |f| {
        matches!(f, ServerWsFrame::Error { .. })
    })
    .await
    .expect("typing forbidden error");
    assert!(matches!(
        typing_err,
        ServerWsFrame::Error { error } if error.code == ErrorCode::Forbidden
    ));
    drop(ws1);

    // Send 3 messages while Alice is offline; reconnect with cursor = 1 -> replays events 2 and 3.
    let _m1 = srv
        .send_message(&bob.tokens.access_token, dm.id, "msg-1")
        .await;
    let m2 = srv
        .send_message(&bob.tokens.access_token, dm.id, "msg-2")
        .await;
    let m3 = srv
        .send_message(&bob.tokens.access_token, dm.id, "msg-3")
        .await;

    let mut cursors = BTreeMap::new();
    cursors.insert(dm.id, 1);
    let (mut ws2, ack2) = srv
        .ws_connect_hello(&alice.tokens.access_token, cursors)
        .await;
    let ServerWsFrame::HelloAck { chats, .. } = ack2 else {
        panic!("expected HelloAck");
    };
    let s2 = chats.iter().find(|c| c.chat_id == dm.id).expect("dm");
    assert!(!s2.resync_required);
    assert_eq!(s2.last_event_seq, 3);

    let r2 = ws_wait_for(&mut ws2, Duration::from_secs(2), |f| {
        matches!(f, ServerWsFrame::MessageCreated { .. })
    })
    .await
    .expect("replay m2");
    let r3 = ws_wait_for(&mut ws2, Duration::from_secs(2), |f| {
        matches!(f, ServerWsFrame::MessageCreated { .. })
    })
    .await
    .expect("replay m3");
    assert!(
        matches!(r2, ServerWsFrame::MessageCreated { event_seq: 2, message, .. } if message.id == m2.id)
    );
    assert!(
        matches!(r3, ServerWsFrame::MessageCreated { event_seq: 3, message, .. } if message.id == m3.id)
    );

    // Concurrent live publish right after connect is delivered without loss or duplication.
    let m4 = srv
        .send_message(&bob.tokens.access_token, dm.id, "msg-4")
        .await;
    let r4 = ws_wait_for(&mut ws2, Duration::from_secs(2), |f| {
        matches!(f, ServerWsFrame::MessageCreated { event_seq: 4, .. })
    })
    .await
    .expect("live m4");
    assert!(matches!(r4, ServerWsFrame::MessageCreated { message, .. } if message.id == m4.id));
    drop(ws2);

    // R3-M1: client_cursor > last_event_seq (DB rollback) -> resync_required = true.
    let mut future_cursors = BTreeMap::new();
    future_cursors.insert(dm.id, 999);
    let (_ws_r3, ack_r3) = srv
        .ws_connect_hello(&alice.tokens.access_token, future_cursors)
        .await;
    let ServerWsFrame::HelloAck { chats, .. } = ack_r3 else {
        panic!("expected HelloAck");
    };
    assert!(
        chats
            .iter()
            .find(|c| c.chat_id == dm.id)
            .expect("dm")
            .resync_required
    );

    // >500 events gap -> resync_required = true.
    sqlx::query("UPDATE chat_sequences SET last_event_seq = 600 WHERE chat_id = $1")
        .bind(dm.id)
        .execute(&pool)
        .await
        .expect("bump seq");
    let mut behind_cursors = BTreeMap::new();
    behind_cursors.insert(dm.id, 10);
    let (_ws_gap, ack_gap) = srv
        .ws_connect_hello(&alice.tokens.access_token, behind_cursors)
        .await;
    let ServerWsFrame::HelloAck { chats, .. } = ack_gap else {
        panic!("expected HelloAck");
    };
    assert!(
        chats
            .iter()
            .find(|c| c.chat_id == dm.id)
            .expect("dm")
            .resync_required
    );
}

// ---------------------------------------------------------------------------
// 2. ws_online_kick_stops_delivery_and_offline_pruning_resync
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn ws_online_kick_stops_delivery_and_offline_pruning_resync(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let owner = srv.register("owner", "Owner").await;
    let bob = srv.register("bob", "Bob").await;
    let carol = srv.register("carol", "Carol").await;

    let group = srv
        .create_group(&owner.tokens.access_token, "Crew", vec![bob.user.id])
        .await;

    // Connect Bob (member) and Carol (not yet member).
    let (mut bob_ws, _) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;
    let (mut carol_ws, _) = srv
        .ws_connect_hello(&carol.tokens.access_token, BTreeMap::new())
        .await;

    // Owner adds Carol while Carol is already online -> Carol gets live messages without reconnect!
    let add_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group.id),
            &AddChatMemberRequest {
                user_id: carol.user.id,
            },
        )
        .await;
    assert_eq!(add_resp.status(), StatusCode::OK);

    let msg_after_add = srv
        .send_message(&owner.tokens.access_token, group.id, "welcome carol")
        .await;
    let carol_ev = ws_wait_for(&mut carol_ws, Duration::from_secs(2), |f| {
        matches!(f, ServerWsFrame::MessageCreated { message, .. } if message.id == msg_after_add.id)
    })
    .await;
    assert!(
        carol_ev.is_some(),
        "online-added member must receive live chat messages without reconnect"
    );

    // Owner kicks Bob while Bob is online -> Bob immediately stops receiving new messages.
    let kick_resp = srv
        .delete(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, bob.user.id),
        )
        .await;
    assert_eq!(kick_resp.status(), StatusCode::NO_CONTENT);

    let secret_msg = srv
        .send_message(&owner.tokens.access_token, group.id, "after kick secret")
        .await;
    let leaked = ws_wait_for(&mut bob_ws, Duration::from_millis(400), |f| {
        matches!(f, ServerWsFrame::MessageCreated { message, .. } if message.id == secret_msg.id)
    })
    .await;
    assert!(
        leaked.is_none(),
        "online-kicked WS must not receive new chat messages"
    );

    // Kicked Bob also cannot send Typing into the chat.
    ws_send(&mut bob_ws, &ClientWsFrame::Typing { chat_id: group.id }).await;
    let kick_typing_err = ws_wait_for(
        &mut bob_ws,
        Duration::from_secs(2),
        |f| matches!(f, ServerWsFrame::Error { error } if error.code == ErrorCode::Forbidden),
    )
    .await;
    assert!(kick_typing_err.is_some());
    drop(bob_ws);

    // Offline kick + re-add: Bob reconnects with old cursor < joined_event_seq -> resync_required.
    let readd = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group.id),
            &AddChatMemberRequest {
                user_id: bob.user.id,
            },
        )
        .await;
    assert_eq!(readd.status(), StatusCode::OK);

    let mut old_cursor = BTreeMap::new();
    old_cursor.insert(group.id, 1);
    let (_bob_ws2, bob_ack) = srv
        .ws_connect_hello(&bob.tokens.access_token, old_cursor)
        .await;
    let ServerWsFrame::HelloAck { chats, .. } = bob_ack else {
        panic!("expected HelloAck");
    };
    assert!(
        chats
            .iter()
            .find(|c| c.chat_id == group.id)
            .expect("group")
            .resync_required,
        "client_cursor < joined_event_seq must trigger resync_required"
    );

    // 7-day pruning hole: delete an event row and reconnect with cursor before the hole.
    let m_a = srv
        .send_message(&owner.tokens.access_token, group.id, "p1")
        .await;
    let _m_b = srv
        .send_message(&owner.tokens.access_token, group.id, "p2")
        .await;
    let max_seq: i64 =
        sqlx::query_scalar("SELECT last_event_seq FROM chat_sequences WHERE chat_id = $1")
            .bind(group.id)
            .fetch_one(&pool)
            .await
            .expect("seq");
    let _ = m_a;
    // Delete the event just before max_seq to create a pruning hole.
    sqlx::query("DELETE FROM chat_events WHERE chat_id = $1 AND event_seq = $2")
        .bind(group.id)
        .bind(max_seq - 1)
        .execute(&pool)
        .await
        .expect("prune hole");

    let mut before_hole = BTreeMap::new();
    before_hole.insert(group.id, max_seq - 2);
    let (_carol_ws2, hole_ack) = srv
        .ws_connect_hello(&carol.tokens.access_token, before_hole)
        .await;
    let ServerWsFrame::HelloAck { chats, .. } = hole_ack else {
        panic!("expected HelloAck");
    };
    assert!(
        chats
            .iter()
            .find(|c| c.chat_id == group.id)
            .expect("group")
            .resync_required,
        "pruning hole must trigger resync_required"
    );

    // Session revocation closes active WS with SessionRevoked.
    let logout_resp = srv
        .post_json(
            &carol.tokens.access_token,
            "/api/v1/auth/logout",
            &json!({}),
        )
        .await;
    assert_eq!(logout_resp.status(), StatusCode::NO_CONTENT);
    let revoked_frame = ws_wait_for(&mut carol_ws, Duration::from_secs(2), |f| {
        matches!(f, ServerWsFrame::SessionRevoked { session_id } if *session_id == carol.tokens.session_id)
    })
    .await;
    assert!(
        revoked_frame.is_some(),
        "revoked session must receive SessionRevoked"
    );
}

// ---------------------------------------------------------------------------
// 3. presence_multidevice_refcount_and_5s_grace
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn presence_multidevice_refcount_and_5s_grace(pool: PgPool) {
    // Use real default 5s presence grace to verify the spec window end-to-end.
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice_dev1 = srv.register("alice_p", "Alice").await;
    let alice_dev2 = srv.login("alice_p", "device-2").await;
    let bob = srv.register("bob_p", "Bob").await;

    let (mut bob_ws, _) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;

    // Device 1 connects -> 0 -> 1 -> PresenceChanged(online: true).
    let (ws_dev1, _) = srv
        .ws_connect_hello(&alice_dev1.tokens.access_token, BTreeMap::new())
        .await;
    let online_ev = ws_wait_for(&mut bob_ws, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: true, .. } if *user_id == alice_dev1.user.id
        )
    })
    .await;
    assert!(online_ev.is_some());

    // Device 2 connects -> refcount = 2.
    let (ws_dev2, _) = srv
        .ws_connect_hello(&alice_dev2.tokens.access_token, BTreeMap::new())
        .await;

    // Device 1 disconnects -> refcount = 1 -> Alice must stay online!
    drop(ws_dev1);
    let premature_offline = ws_wait_for(&mut bob_ws, Duration::from_millis(600), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: false, .. } if *user_id == alice_dev1.user.id
        )
    })
    .await;
    assert!(premature_offline.is_none());
    assert!(
        srv.state
            .ws_hub
            .online_user_ids_sync()
            .contains(&alice_dev1.user.id)
    );

    // Device 2 disconnects -> refcount = 0 -> stays online during 5s grace, then goes offline.
    drop(ws_dev2);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        srv.state
            .ws_hub
            .online_user_ids_sync()
            .contains(&alice_dev1.user.id),
        "user must remain online during 5s grace period"
    );

    let offline_ev = ws_wait_for(&mut bob_ws, Duration::from_secs(6), |f| {
        matches!(
            f,
            ServerWsFrame::PresenceChanged { user_id, online: false, last_seen_at: Some(_) }
                if *user_id == alice_dev1.user.id
        )
    })
    .await;
    assert!(
        offline_ev.is_some(),
        "user must transition to offline with last_seen_at after 5s grace"
    );
    assert!(
        !srv.state
            .ws_hub
            .online_user_ids_sync()
            .contains(&alice_dev1.user.id)
    );
}

// ---------------------------------------------------------------------------
// 4. dm_call_ringing_accept_decline_glare_and_45s_timeout
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn dm_call_ringing_accept_decline_glare_and_45s_timeout(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice = srv.register("alice_dm", "Alice").await;
    let bob = srv.register("bob_dm", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let (mut bob_ws, _) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;

    // Alice starts DM call -> ringing.
    let start_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", dm.id),
            &StartCallRequest { with_video: true },
        )
        .await;
    assert_eq!(start_resp.status(), StatusCode::CREATED);
    let started: StartCallResponse = start_resp.json().await.expect("start call json");
    assert_eq!(started.call.kind, CallKind::Dm);
    assert_eq!(started.call.status, CallStatus::Ringing);
    assert!(started.call.activated_at.is_none());
    assert_eq!(
        started.call.livekit_room,
        room_name_for_call(started.call.id)
    );

    let ringing = ws_wait_for(
        &mut bob_ws,
        Duration::from_secs(2),
        |f| matches!(f, ServerWsFrame::CallRinging { call } if call.id == started.call.id),
    )
    .await;
    assert!(ringing.is_some());

    // DM glare: Bob starts call on same DM -> 409 CALL_ALREADY_EXISTS with active_call_id.
    let glare = srv
        .post_json(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", dm.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(glare.status(), StatusCode::CONFLICT);
    let glare_err: ApiError = glare.json().await.expect("glare err");
    assert_eq!(glare_err.code, ErrorCode::CallAlreadyExists);
    assert_eq!(glare_err.active_call_id, Some(started.call.id));

    // Initiator cannot accept their own call; Bob declines -> 204, DeleteRoom, CallEnded(declined).
    assert_eq!(
        srv.post_call(&alice.tokens.access_token, started.call.id, "accept")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "decline")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(
        srv.livekit
            .deleted_rooms()
            .contains(&started.call.livekit_room)
    );
    let ended = ws_wait_for(&mut bob_ws, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::CallEnded { call_id, end_reason: Some(r), .. }
                if *call_id == started.call.id && r == "declined"
        )
    })
    .await;
    assert!(ended.is_some());

    // Second DM call: Bob accepts -> active + activated_at set; Bob leaves -> DM ends (< 2).
    let start2 = srv
        .start_call_empty(&alice.tokens.access_token, dm.id)
        .await;
    let accept2: StartCallResponse = srv
        .post_call(&bob.tokens.access_token, start2.call.id, "accept")
        .await
        .json()
        .await
        .expect("accept2");
    assert_eq!(accept2.call.status, CallStatus::Active);
    assert!(accept2.call.activated_at.is_some());

    let updated = ws_wait_for(&mut bob_ws, Duration::from_secs(2), |f| {
        matches!(
            f,
            ServerWsFrame::CallUpdated { call, accepted_session_id }
                if call.id == start2.call.id && *accepted_session_id == Some(bob.tokens.session_id)
        )
    })
    .await;
    assert!(updated.is_some());

    assert_eq!(
        srv.post_call(&bob.tokens.access_token, start2.call.id, "leave")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(srv.call_status(start2.call.id).await, "ended");

    // Third DM call: 45s ringing timeout via reconciler.
    let start3 = srv
        .start_call_empty(&alice.tokens.access_token, dm.id)
        .await;
    sqlx::query("UPDATE calls SET started_at = now() - interval '50 seconds' WHERE id = $1")
        .bind(start3.call.id)
        .execute(&pool)
        .await
        .expect("backdate ringing");

    let rep = reconcile_calls_once(&srv.state).await.expect("reconcile");
    assert_eq!(rep.timed_out_ringing, 1);

    let (status3, reason3): (String, Option<String>) =
        sqlx::query_as("SELECT status, end_reason FROM calls WHERE id = $1")
            .bind(start3.call.id)
            .fetch_one(&pool)
            .await
            .expect("call3");
    assert_eq!(status3, "ended");
    assert_eq!(reason3.as_deref(), Some("timeout"));
}

// ---------------------------------------------------------------------------
// 5. group_call_idempotent_join_and_ends_at_zero
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn group_call_idempotent_join_and_ends_at_zero(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice = srv.register("alice_g", "Alice").await;
    let bob = srv.register("bob_g", "Bob").await;
    let carol = srv.register("carol_g", "Carol").await;
    let outsider = srv.register("outsider_g", "Outsider").await;

    let group = srv
        .create_group(
            &alice.tokens.access_token,
            "Squad",
            vec![bob.user.id, carol.user.id],
        )
        .await;

    // Alice starts group call -> 201 Created, status = active.
    let start_resp = srv
        .post_empty(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
        )
        .await;
    assert_eq!(start_resp.status(), StatusCode::CREATED);
    let started: StartCallResponse = start_resp.json().await.expect("group start");
    assert_eq!(started.call.kind, CallKind::Group);
    assert_eq!(started.call.status, CallStatus::Active);

    // Bob calls POST /chats/{id}/calls -> idempotently joins same call (200 OK).
    let bob_resp = srv
        .post_empty(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
        )
        .await;
    assert_eq!(bob_resp.status(), StatusCode::OK);
    let bob_joined: StartCallResponse = bob_resp.json().await.expect("bob join");
    assert_eq!(bob_joined.call.id, started.call.id);

    // Carol calls POST /calls/{id}/join -> 200 OK; outsider -> 403.
    assert_eq!(
        srv.post_call(&carol.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        srv.post_call(&outsider.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // Carol leaves -> 2 remain -> active.
    assert_eq!(
        srv.post_call(&carol.tokens.access_token, started.call.id, "leave")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(
        srv.livekit
            .removed_participants()
            .contains(&(started.call.livekit_room.clone(), carol.user.id.to_string()))
    );

    // Bob leaves -> 1 remains (Alice) -> STILL active!
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "leave")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(srv.call_status(started.call.id).await, "active");

    // Alice leaves -> 0 remain -> ended + DeleteRoom.
    assert_eq!(
        srv.post_call(&alice.tokens.access_token, started.call.id, "leave")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(srv.call_status(started.call.id).await, "ended");
    assert!(
        srv.livekit
            .deleted_rooms()
            .contains(&started.call.livekit_room)
    );
}

// ---------------------------------------------------------------------------
// 6. call_multidevice_session_id_rbac_enforced
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn call_multidevice_session_id_rbac_enforced(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice_dev1 = srv.register("alice_md", "Alice").await;
    let alice_dev2 = srv.login("alice_md", "laptop-2").await;
    let bob = srv.register("bob_md", "Bob").await;
    let dm = srv
        .create_dm(&bob.tokens.access_token, alice_dev1.user.id)
        .await;

    let started = srv.start_call_empty(&bob.tokens.access_token, dm.id).await;

    // Alice accepts on Device 1 (session_1).
    assert_eq!(
        srv.post_call(&alice_dev1.tokens.access_token, started.call.id, "accept")
            .await
            .status(),
        StatusCode::OK
    );

    // Device 2 (session_2) MUST be rejected on /token, /state, and /leave.
    assert_eq!(
        srv.post_call(&alice_dev2.tokens.access_token, started.call.id, "token")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let state2 = srv
        .post_json(
            &alice_dev2.tokens.access_token,
            &format!("/api/v1/calls/{}/state", started.call.id),
            &UpdateCallStateRequest {
                muted: Some(true),
                deafened: None,
                camera_on: None,
            },
        )
        .await;
    assert_eq!(state2.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        srv.post_call(&alice_dev2.tokens.access_token, started.call.id, "leave")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // Device 1 (session_1) succeeds on /token, /state, and /leave.
    let tok1 = srv
        .post_call(&alice_dev1.tokens.access_token, started.call.id, "token")
        .await;
    assert_eq!(tok1.status(), StatusCode::OK);
    let tok1_body: CallTokenResponse = tok1.json().await.expect("token json");
    assert_eq!(tok1_body.call_id, started.call.id);

    let state1 = srv
        .post_json(
            &alice_dev1.tokens.access_token,
            &format!("/api/v1/calls/{}/state", started.call.id),
            &UpdateCallStateRequest {
                muted: Some(true),
                deafened: Some(false),
                camera_on: Some(true),
            },
        )
        .await;
    assert_eq!(state1.status(), StatusCode::OK);
    let call_dto: CallDto = state1.json().await.expect("state json");
    let alice_part = call_dto
        .participants
        .iter()
        .find(|p| p.user_id == alice_dev1.user.id)
        .expect("alice participant");
    assert!(alice_part.muted);
    assert!(alice_part.camera_on);

    assert_eq!(
        srv.post_call(&alice_dev1.tokens.access_token, started.call.id, "leave")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
}

// ---------------------------------------------------------------------------
// 7. webhook_sha256_and_duplicate_identity_guards
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn webhook_sha256_and_duplicate_identity_guards(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice = srv.register("alice_wh", "Alice").await;
    let bob = srv.register("bob_wh", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let started = srv
        .start_call_empty(&alice.tokens.access_token, dm.id)
        .await;
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "accept")
            .await
            .status(),
        StatusCode::OK
    );

    let webhook_url = format!("{}/internal/livekit/webhook", srv.internal_url);
    let body = serde_json::to_vec(&json!({
        "event": "participant_left",
        "room": { "name": started.call.livekit_room },
        "participant": { "identity": alice.user.id.to_string(), "sid": "PA_old" }
    }))
    .expect("webhook body");

    // Public router must NOT expose /internal/livekit/webhook.
    let public_attempt = srv
        .client
        .post(srv.url("/internal/livekit/webhook"))
        .body(body.clone())
        .send()
        .await
        .expect("public attempt");
    assert_eq!(public_attempt.status(), StatusCode::NOT_FOUND);

    // Negative: missing auth header -> 401.
    let no_auth = srv
        .client
        .post(&webhook_url)
        .body(body.clone())
        .send()
        .await
        .expect("no auth");
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);

    // Negative: valid JWT signed for DIFFERENT body (sha256 mismatch) -> 401.
    let jwt_for_other = sign_webhook_jwt(
        &srv.state.config.livekit_api_key,
        &srv.state.config.livekit_api_secret,
        b"{}",
    )
    .expect("sign");
    let bad_sha = srv
        .client
        .post(&webhook_url)
        .header("Authorization", jwt_for_other)
        .body(body.clone())
        .send()
        .await
        .expect("bad sha");
    assert_eq!(bad_sha.status(), StatusCode::UNAUTHORIZED);

    // DUPLICATE_IDENTITY guard: Alice is still in ListParticipants -> must NOT leave or end call!
    srv.livekit.set_room_participants(
        &started.call.livekit_room,
        vec![alice.user.id.to_string(), bob.user.id.to_string()],
    );
    let valid_jwt = sign_webhook_jwt(
        &srv.state.config.livekit_api_key,
        &srv.state.config.livekit_api_secret,
        &body,
    )
    .expect("sign valid");
    let dup_resp = srv
        .client
        .post(&webhook_url)
        .header("Authorization", valid_jwt.clone())
        .body(body.clone())
        .send()
        .await
        .expect("dup webhook");
    assert_eq!(dup_resp.status(), StatusCode::OK);

    let (status_after_dup, alice_state): (String, String) = sqlx::query_as(
        "SELECT c.status, cp.state \
         FROM calls c \
         JOIN call_participants cp ON cp.call_id = c.id AND cp.user_id = $2 \
         WHERE c.id = $1",
    )
    .bind(started.call.id)
    .bind(alice.user.id)
    .fetch_one(&pool)
    .await
    .expect("query after dup");
    assert_eq!(status_after_dup, "active");
    assert_eq!(alice_state, "joined");

    // Now Alice actually left LiveKit room -> ListParticipants has only Bob -> DM ends!
    srv.livekit
        .set_room_participants(&started.call.livekit_room, vec![bob.user.id.to_string()]);
    let real_left = srv
        .client
        .post(&webhook_url)
        .header("Authorization", valid_jwt)
        .body(body)
        .send()
        .await
        .expect("real left webhook");
    assert_eq!(real_left.status(), StatusCode::OK);

    let (final_status, final_reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, end_reason FROM calls WHERE id = $1")
            .bind(started.call.id)
            .fetch_one(&pool)
            .await
            .expect("final status");
    assert_eq!(final_status, "ended");
    assert_eq!(final_reason.as_deref(), Some("participants_left"));
    let _ = CallParticipantState::Left;
}

// ---------------------------------------------------------------------------
// 8. reconciler_activated_at_grace_twirp_404_and_readyz_degraded
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn reconciler_activated_at_grace_twirp_404_and_readyz_degraded(pool: PgPool) {
    let srv = TestServer::start(pool.clone(), WsHubConfig::default()).await;
    let alice = srv.register("alice_rec", "Alice").await;
    let bob = srv.register("bob_rec", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // Start DM call, backdate started_at by 40s, then accept NOW (activated_at = now()).
    let started = srv
        .start_call_empty(&alice.tokens.access_token, dm.id)
        .await;
    sqlx::query("UPDATE calls SET started_at = now() - interval '40 seconds' WHERE id = $1")
        .bind(started.call.id)
        .execute(&pool)
        .await
        .expect("backdate started_at");
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "accept")
            .await
            .status(),
        StatusCode::OK
    );

    // DM accepted at second 40 is protected by activated_at 30s grace even if LiveKit returns 404.
    srv.livekit.set_room_not_found(&started.call.livekit_room);
    assert_eq!(
        reconcile_calls_once(&srv.state)
            .await
            .expect("reconcile grace")
            .ended_active,
        0
    );
    assert_eq!(srv.call_status(started.call.id).await, "active");

    // Past 30s grace: Twirp 500 (LiveKit error) must NOT end active call,
    // whereas Twirp 404 (not_found) is treated as 0 participants and ends the call!
    sqlx::query("WITH c AS (UPDATE calls SET activated_at = now() - interval '35 seconds' WHERE id = $1) UPDATE call_participants SET joined_at = now() - interval '35 seconds' WHERE call_id = $1")
        .bind(started.call.id)
        .execute(&pool)
        .await
        .expect("backdate call timestamps");
    srv.livekit
        .set_room_server_error(&started.call.livekit_room);
    assert_eq!(
        reconcile_calls_once(&srv.state)
            .await
            .expect("reconcile 500")
            .ended_active,
        0
    );
    srv.livekit.set_room_not_found(&started.call.livekit_room);
    assert_eq!(
        reconcile_calls_once(&srv.state)
            .await
            .expect("reconcile 404")
            .ended_active,
        1
    );
    assert_eq!(srv.call_status(started.call.id).await, "ended");

    // Degraded LiveKit: /readyz returns 200 with livekit="degraded", /calls/* returns 503,
    // while normal chat messaging keeps returning 201!
    srv.livekit.set_healthy(false);

    let ready_resp = srv
        .client
        .get(srv.url("/readyz"))
        .send()
        .await
        .expect("readyz");
    assert_eq!(ready_resp.status(), StatusCode::OK);
    let ready: ReadyResponse = ready_resp.json().await.expect("ready json");
    assert_eq!(ready.postgres, DependencyStatus::Ok);
    assert_eq!(ready.livekit, DependencyStatus::Degraded);

    let call_503 = srv
        .post_empty(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", dm.id),
        )
        .await;
    assert_eq!(call_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err_503: ApiError = call_503.json().await.expect("503 json");
    assert_eq!(err_503.code, ErrorCode::LivekitUnavailable);

    let msg_ok = srv
        .send_message(&alice.tokens.access_token, dm.id, "chat still works!")
        .await;
    assert_eq!(msg_ok.body, "chat still works!");
}
