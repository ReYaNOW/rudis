//! Real Postgres integration tests for call decline cleanup, admin disable/delete
//! during active calls, reconciler LiveKit participant eviction, and offline
//! participant WS snapshot consistency.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test evo_server_calls_real -- --ignored --test-threads=4`.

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
    AuthResponse, CallParticipantState, ChatDto, ClientWsFrame, CreateDmRequest,
    CreateGroupRequest, RegisterRequest, ServerWsFrame, StartCallResponse, UpdateAdminUserRequest,
    WsTicketResponse,
};
use rudis_server::config::{ServerConfig, init_crypto_provider};
use rudis_server::livekit::HttpLiveKitClient;
use rudis_server::routes_calls::reconcile_calls_once;
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Mock HTTP LiveKit Twirp server (same test-double pattern as `ws_calls.rs`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum RoomQueryBehavior {
    Participants(Vec<String>),
}

#[derive(Debug, Default)]
struct MockLiveKitState {
    rooms: HashMap<String, RoomQueryBehavior>,
    deleted_rooms: Vec<String>,
    removed_participants: Vec<(String, String)>,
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

    fn set_room_participants(&self, room: &str, participants: Vec<String>) {
        self.state.lock().expect("lock").rooms.insert(
            room.to_owned(),
            RoomQueryBehavior::Participants(participants),
        );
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

async fn mock_lk_health() -> AxumStatusCode {
    AxumStatusCode::OK
}

async fn mock_lk_list_participants(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
    AxumJson(req): AxumJson<MockRoomReq>,
) -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    let guard = state.lock().expect("lock");
    match guard.rooms.get(&req.room) {
        Some(RoomQueryBehavior::Participants(ids)) => {
            let list: Vec<serde_json::Value> = ids
                .iter()
                .map(|id| json!({"identity": id, "sid": format!("PA_{id}")}))
                .collect();
            (AxumStatusCode::OK, AxumJson(json!({"participants": list})))
        }
        None => (
            AxumStatusCode::NOT_FOUND,
            AxumJson(json!({"code": "not_found", "msg": "room does not exist"})),
        ),
    }
}

async fn mock_lk_remove_participant(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
    AxumJson(req): AxumJson<MockRemoveReq>,
) -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    state
        .lock()
        .expect("lock")
        .removed_participants
        .push((req.room, req.identity));
    (AxumStatusCode::OK, AxumJson(json!({})))
}

async fn mock_lk_delete_room(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
    AxumJson(req): AxumJson<MockRoomReq>,
) -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    state.lock().expect("lock").deleted_rooms.push(req.room);
    (AxumStatusCode::OK, AxumJson(json!({})))
}

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

type WsClient = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct TestServer {
    base_url: String,
    ws_url: String,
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
    async fn start(pool: PgPool) -> Self {
        init_crypto_provider();
        let livekit = MockLiveKitHandle::start().await;

        let storage_dir =
            std::env::temp_dir().join(format!("rudis-evo-calls-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x6Du8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_internal_url = livekit.base_url.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "test-lk-key".to_owned();
        cfg.livekit_api_secret = "test-lk-secret-32-bytes-minimum!!".to_owned();

        let lk_client = Arc::new(HttpLiveKitClient::from_config(&cfg));
        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), WsHubConfig::default()));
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
            client: Client::builder()
                .no_proxy()
                .build()
                .expect("reqwest client"),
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

    async fn start_call(&self, token: &str, chat_id: Uuid) -> StartCallResponse {
        let resp = self
            .post_empty(token, &format!("/api/v1/chats/{chat_id}/calls"))
            .await;
        assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK);
        resp.json().await.expect("start call json")
    }

    async fn post_call(&self, token: &str, call_id: Uuid, action: &str) -> Response {
        self.post_empty(token, &format!("/api/v1/calls/{call_id}/{action}"))
            .await
    }

    async fn ws_connect_hello(
        &self,
        token: &str,
        cursors: BTreeMap<Uuid, i64>,
    ) -> (WsClient, ServerWsFrame) {
        let resp = self.post_empty(token, "/api/v1/ws-ticket").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let parsed: WsTicketResponse = resp.json().await.expect("ws ticket json");
        let (mut ws, _) = connect_async(&self.ws_url).await.expect("ws connect");
        let text = serde_json::to_string(&ClientWsFrame::Hello {
            ticket: parsed.ticket,
            cursors,
            capabilities: Vec::new(),
        })
        .expect("serialize hello");
        ws.send(WsMessage::Text(text.into()))
            .await
            .expect("send hello");
        let ack = ws_recv_timeout(&mut ws, Duration::from_secs(3))
            .await
            .expect("HelloAck");
        assert!(matches!(ack, ServerWsFrame::HelloAck { .. }), "got {ack:?}");
        (ws, ack)
    }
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
// 1. DM decline transitions all participants out of ringing/joined in Postgres
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn dm_decline_marks_all_participants_inactive_in_db(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let alice = srv.register("alice_decl", "Alice").await;
    let bob = srv.register("bob_decl", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let started = srv.start_call(&alice.tokens.access_token, dm.id).await;
    let decline_resp = srv
        .post_call(&bob.tokens.access_token, started.call.id, "decline")
        .await;
    assert_eq!(decline_resp.status(), StatusCode::NO_CONTENT);

    let (call_status, end_reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, end_reason FROM calls WHERE id = $1")
            .bind(started.call.id)
            .fetch_one(&pool)
            .await
            .expect("call status");
    assert_eq!(call_status, "ended");
    assert_eq!(end_reason.as_deref(), Some("declined"));

    let active_participants: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM call_participants \
         WHERE call_id = $1 AND state IN ('ringing', 'joined')",
    )
    .bind(started.call.id)
    .fetch_one(&pool)
    .await
    .expect("active participants count");
    assert_eq!(
        active_participants, 0,
        "no participant may remain ringing/joined after DM decline"
    );

    let (alice_state, alice_left_at): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as(
            "SELECT state, left_at FROM call_participants WHERE call_id = $1 AND user_id = $2",
        )
        .bind(started.call.id)
        .bind(alice.user.id)
        .fetch_one(&pool)
        .await
        .expect("alice participant row");
    assert_eq!(alice_state, "left");
    assert!(alice_left_at.is_some());

    let bob_state: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob participant row");
    assert_eq!(bob_state, "declined");

    assert!(
        srv.livekit
            .deleted_rooms()
            .contains(&started.call.livekit_room),
        "declining DM call must delete LiveKit room"
    );
}

// ---------------------------------------------------------------------------
// 2. Admin disable/delete during active group & DM calls cleans DB, WS, LiveKit
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn admin_disable_and_delete_during_active_calls_cleans_up_db_ws_and_livekit(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let admin = srv.register("admin_calls", "Admin").await;
    sqlx::query("UPDATE users SET is_admin = true WHERE id = $1")
        .bind(admin.user.id)
        .execute(&pool)
        .await
        .expect("ensure admin");

    let alice = srv.register("alice_adm_call", "Alice").await;
    let bob = srv.register("bob_adm_call", "Bob").await;
    let charlie = srv.register("charlie_adm_call", "Charlie").await;
    let dave = srv.register("dave_adm_call", "Dave").await;

    let group = srv
        .create_group(
            &alice.tokens.access_token,
            "Active Call Group",
            vec![bob.user.id, charlie.user.id],
        )
        .await;
    let group_call = srv.start_call(&alice.tokens.access_token, group.id).await;
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, group_call.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        srv.post_call(&charlie.tokens.access_token, group_call.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    let (mut alice_ws, _) = srv
        .ws_connect_hello(&alice.tokens.access_token, BTreeMap::new())
        .await;

    // Admin disables Bob during the 3-person group call -> Bob becomes left, CallUpdated, RemoveParticipant.
    let disable_resp = srv
        .patch_json(
            &admin.tokens.access_token,
            &format!("/api/v1/admin/users/{}", bob.user.id),
            &UpdateAdminUserRequest {
                is_admin: None,
                disabled: Some(true),
            },
        )
        .await;
    assert_eq!(disable_resp.status(), StatusCode::OK);

    let bob_state: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(group_call.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob state");
    assert_eq!(bob_state, "left");

    let group_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
        .bind(group_call.call.id)
        .fetch_one(&pool)
        .await
        .expect("group call status");
    assert_eq!(group_status, "active");

    let updated_frame = ws_wait_for(
        &mut alice_ws,
        Duration::from_secs(3),
        |f| matches!(f, ServerWsFrame::CallUpdated { call, .. } if call.id == group_call.call.id),
    )
    .await
    .expect("CallUpdated after admin disable");
    if let ServerWsFrame::CallUpdated { call, .. } = updated_frame {
        let bob_dto = call
            .participants
            .iter()
            .find(|p| p.user_id == bob.user.id)
            .expect("bob in CallUpdated");
        assert_eq!(bob_dto.state, CallParticipantState::Left);
    }

    assert!(
        srv.livekit.removed_participants().contains(&(
            group_call.call.livekit_room.clone(),
            bob.user.id.to_string()
        )),
        "admin disable must call LiveKit RemoveParticipant"
    );
    assert!(
        !srv.livekit
            .deleted_rooms()
            .contains(&group_call.call.livekit_room),
        "group call with remaining participants must not delete room"
    );

    // Admin deletes Dave during an active 1-on-1 DM call -> call ends, both participants left, CallEnded, DeleteRoom.
    let dm = srv
        .create_dm(&alice.tokens.access_token, dave.user.id)
        .await;
    let dm_call = srv.start_call(&alice.tokens.access_token, dm.id).await;
    assert_eq!(
        srv.post_call(&dave.tokens.access_token, dm_call.call.id, "accept")
            .await
            .status(),
        StatusCode::OK
    );

    let delete_resp = srv
        .delete(
            &admin.tokens.access_token,
            &format!("/api/v1/admin/users/{}", dave.user.id),
        )
        .await;
    assert_eq!(delete_resp.status(), StatusCode::NO_CONTENT);

    let (dm_status, dm_reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, end_reason FROM calls WHERE id = $1")
            .bind(dm_call.call.id)
            .fetch_one(&pool)
            .await
            .expect("dm status");
    assert_eq!(dm_status, "ended");
    assert_eq!(dm_reason.as_deref(), Some("user_removed"));

    let dm_active_participants: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM call_participants \
         WHERE call_id = $1 AND state IN ('ringing', 'joined')",
    )
    .bind(dm_call.call.id)
    .fetch_one(&pool)
    .await
    .expect("dm active participants");
    assert_eq!(
        dm_active_participants, 0,
        "ending DM call on admin delete must mark remaining participant left"
    );

    let ended_frame = ws_wait_for(&mut alice_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::CallEnded { call_id, end_reason: Some(r), .. }
                if *call_id == dm_call.call.id && r == "user_removed"
        )
    })
    .await;
    assert!(ended_frame.is_some(), "expected CallEnded(user_removed)");

    assert!(
        srv.livekit
            .removed_participants()
            .contains(&(dm_call.call.livekit_room.clone(), dave.user.id.to_string())),
        "admin delete must call LiveKit RemoveParticipant"
    );
    assert!(
        srv.livekit
            .deleted_rooms()
            .contains(&dm_call.call.livekit_room),
        "admin delete ending DM call must call LiveKit DeleteRoom"
    );
}

// ---------------------------------------------------------------------------
// 3. Reconciler partial eviction skips RemoveParticipant; empty end calls DeleteRoom
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn reconciler_eviction_skips_remove_participant_and_end_calls_delete_room(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let alice = srv.register("alice_rec_evict", "Alice").await;
    let bob = srv.register("bob_rec_evict", "Bob").await;

    let group = srv
        .create_group(
            &alice.tokens.access_token,
            "Reconcile Group",
            vec![bob.user.id],
        )
        .await;
    let started = srv.start_call(&alice.tokens.access_token, group.id).await;
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    // Move past 30s active/joined grace window.
    sqlx::query(
        "WITH c AS (UPDATE calls SET activated_at = now() - interval '35 seconds' WHERE id = $1) \
         UPDATE call_participants SET joined_at = now() - interval '35 seconds' WHERE call_id = $1",
    )
    .bind(started.call.id)
    .execute(&pool)
    .await
    .expect("backdate call");

    // Partial eviction: only Alice is reported by LiveKit -> Bob is marked left in DB,
    // but RemoveParticipant must NOT be called (Bob is already absent from ListParticipants,
    // and kicking by user_id after commit would disconnect a concurrent rejoin).
    srv.livekit
        .set_room_participants(&started.call.livekit_room, vec![alice.user.id.to_string()]);
    let rep_partial = reconcile_calls_once(&srv.state)
        .await
        .expect("reconcile partial");
    assert_eq!(rep_partial.updated_active, 1);
    assert_eq!(rep_partial.ended_active, 0);

    let bob_state: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob state");
    assert_eq!(bob_state, "left");
    assert!(
        srv.livekit.removed_participants().is_empty(),
        "reconciler eviction of already-absent participant must not call RemoveParticipant in LiveKit"
    );
    assert!(
        !srv.livekit
            .deleted_rooms()
            .contains(&started.call.livekit_room),
        "partial eviction must not delete the room"
    );

    // Bob can cleanly rejoin after eviction without any stray RemoveParticipant call.
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );
    sqlx::query(
        "UPDATE call_participants SET joined_at = now() - interval '35 seconds' \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .execute(&pool)
    .await
    .expect("backdate rejoined bob");

    // Final eviction: LiveKit reports 0 participants -> call ends + DeleteRoom called.
    srv.livekit
        .set_room_participants(&started.call.livekit_room, Vec::new());
    let rep_end = reconcile_calls_once(&srv.state)
        .await
        .expect("reconcile end");
    assert_eq!(rep_end.ended_active, 1);

    let final_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
        .bind(started.call.id)
        .fetch_one(&pool)
        .await
        .expect("final status");
    assert_eq!(final_status, "ended");

    let active_left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM call_participants \
         WHERE call_id = $1 AND state IN ('ringing', 'joined')",
    )
    .bind(started.call.id)
    .fetch_one(&pool)
    .await
    .expect("remaining active participants");
    assert_eq!(active_left, 0);
    assert!(
        srv.livekit
            .deleted_rooms()
            .contains(&started.call.livekit_room),
        "reconciler ending call must call DeleteRoom in LiveKit"
    );
}

// ---------------------------------------------------------------------------
// 4. Offline participant misses ringing -> ended; reconnect snapshot omits it
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn offline_participant_misses_ringing_to_ended_and_reconnect_snapshot_omits_ended_call(
    pool: PgPool,
) {
    let srv = TestServer::start(pool.clone()).await;
    let alice = srv.register("alice_off_snap", "Alice").await;
    let bob = srv.register("bob_off_snap", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // Bob is completely offline while Alice starts a DM call and it times out (ringing -> ended).
    let started = srv.start_call(&alice.tokens.access_token, dm.id).await;
    sqlx::query("UPDATE calls SET started_at = now() - interval '50 seconds' WHERE id = $1")
        .bind(started.call.id)
        .execute(&pool)
        .await
        .expect("backdate ringing call");

    let rep = reconcile_calls_once(&srv.state)
        .await
        .expect("reconcile timeout");
    assert_eq!(rep.timed_out_ringing, 1);

    let call_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
        .bind(started.call.id)
        .fetch_one(&pool)
        .await
        .expect("call status");
    assert_eq!(call_status, "ended");

    // Bob comes online and connects WS: HelloAck active_calls must NOT include the ended call.
    let (_bob_ws, ack) = srv
        .ws_connect_hello(&bob.tokens.access_token, BTreeMap::new())
        .await;
    match ack {
        ServerWsFrame::HelloAck { active_calls, .. } => {
            assert!(
                !active_calls.iter().any(|c| c.id == started.call.id),
                "reconnect snapshot must omit ended call, got {active_calls:?}"
            );
            assert!(active_calls.is_empty());
        }
        other => panic!("expected HelloAck, got {other:?}"),
    }
}
