//! Regression tests for Fix Round 1a call invariants (I1: group multi-device hijack &
//! reconnect flag reset; I2: reconciler per-participant `joined_at` grace and poll race).
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test ws_calls_regressions_calls -- --ignored --test-threads=4`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State as AxumState;
use axum::http::StatusCode as AxumStatusCode;
use axum::routing::{get, post};
use axum::{Json as AxumJson, Router};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    ApiError, AuthResponse, ChatDto, CreateGroupRequest, ErrorCode, LoginRequest, RegisterRequest,
    StartCallResponse, UpdateCallStateRequest,
};
use rudis_server::calls_reconciler::{
    CALL_ACTIVE_GRACE_SECS, reconcile_calls_once, should_evict_missing_participant,
};
use rudis_server::config::{ServerConfig, init_crypto_provider};
use rudis_server::livekit::{HttpLiveKitClient, sign_webhook_jwt};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_internal_router, build_router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Mock HTTP LiveKit Twirp server with optional ListParticipants barrier
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum RoomQueryBehavior {
    Participants(Vec<String>),
    NotFound404,
}

#[derive(Clone)]
struct ListBarrier {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[derive(Default)]
struct MockLiveKitState {
    rooms: HashMap<String, RoomQueryBehavior>,
    list_barrier: Option<ListBarrier>,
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
                post(mock_lk_noop),
            )
            .route("/twirp/livekit.RoomService/DeleteRoom", post(mock_lk_noop))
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

    fn set_room_not_found(&self, room: &str) {
        self.state
            .lock()
            .expect("lock")
            .rooms
            .insert(room.to_owned(), RoomQueryBehavior::NotFound404);
    }

    fn arm_list_barrier(&self) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.state.lock().expect("lock").list_barrier = Some(ListBarrier {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        (entered, release)
    }
}

#[derive(Deserialize)]
struct MockRoomReq {
    room: String,
}

async fn mock_lk_health() -> AxumStatusCode {
    AxumStatusCode::OK
}

async fn mock_lk_noop() -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    (AxumStatusCode::OK, AxumJson(json!({})))
}

async fn mock_lk_list_participants(
    AxumState(state): AxumState<Arc<Mutex<MockLiveKitState>>>,
    AxumJson(req): AxumJson<MockRoomReq>,
) -> (AxumStatusCode, AxumJson<serde_json::Value>) {
    let barrier = {
        let mut guard = state.lock().expect("lock");
        guard.list_barrier.take()
    };
    if let Some(barrier) = barrier {
        barrier.entered.notify_one();
        barrier.release.notified().await;
    }

    let guard = state.lock().expect("lock");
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
    }
}

// ---------------------------------------------------------------------------
// Minimal test harness
// ---------------------------------------------------------------------------

struct TestServer {
    base_url: String,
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
            std::env::temp_dir().join(format!("rudis-calls-reg-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x5Cu8; 32], Vec::new());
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
}

// ---------------------------------------------------------------------------
// Pure unit test (runs without DATABASE_URL)
// ---------------------------------------------------------------------------

#[test]
fn should_evict_missing_participant_boundary_and_race_cases() {
    let polled_at = Utc::now();
    // Missing joined_at is never evicted.
    assert!(!should_evict_missing_participant(None, polled_at));
    // Participant who joined after ListParticipants started (joined_at > polled_at).
    assert!(!should_evict_missing_participant(
        Some(polled_at + ChronoDuration::milliseconds(500)),
        polled_at,
    ));
    // Participant still inside 30s grace window.
    assert!(!should_evict_missing_participant(
        Some(polled_at - ChronoDuration::seconds(CALL_ACTIVE_GRACE_SECS - 1)),
        polled_at,
    ));
    // Participant at or past 30s grace window.
    assert!(should_evict_missing_participant(
        Some(polled_at - ChronoDuration::seconds(CALL_ACTIVE_GRACE_SECS)),
        polled_at,
    ));
}

// ---------------------------------------------------------------------------
// I1 regression: group call multi-device hijack prevention & reconnect reset
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn group_call_multidevice_cannot_hijack_and_reconnect_resets_flags(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let alice_dev1 = srv.register("alice_i1", "Alice").await;
    let alice_dev2 = srv.login("alice_i1", "laptop-2").await;
    let bob = srv.register("bob_i1", "Bob").await;

    let group = srv
        .create_group(
            &alice_dev1.tokens.access_token,
            "I1 Squad",
            vec![bob.user.id],
        )
        .await;

    // Alice Device 1 starts group call; Bob joins so call stays active when Alice leaves later.
    let started = srv
        .start_call_empty(&alice_dev1.tokens.access_token, group.id)
        .await;
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    // Alice Device 1 sets muted = true, deafened = true.
    let state_resp = srv
        .post_json(
            &alice_dev1.tokens.access_token,
            &format!("/api/v1/calls/{}/state", started.call.id),
            &UpdateCallStateRequest {
                muted: Some(true),
                deafened: Some(true),
                camera_on: None,
            },
        )
        .await;
    assert_eq!(state_resp.status(), StatusCode::OK);

    let (dev1_session, initial_joined_at): (Option<Uuid>, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT session_id, joined_at FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(alice_dev1.user.id)
    .fetch_one(&pool)
    .await
    .expect("dev1 participant row");
    assert!(dev1_session.is_some());
    assert!(initial_joined_at.is_some());

    // Device 2 MUST be rejected with 403 on both /calls/{id}/join and /chats/{id}/calls.
    assert_eq!(
        srv.post_call(&alice_dev2.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.post_empty(
            &alice_dev2.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );

    // Verify Device 1 still owns the participant row with muted/deafened intact.
    let (session_after_hijack, muted_after, deafened_after): (Option<Uuid>, bool, bool) =
        sqlx::query_as(
            "SELECT session_id, muted, deafened \
             FROM call_participants \
             WHERE call_id = $1 AND user_id = $2",
        )
        .bind(started.call.id)
        .bind(alice_dev1.user.id)
        .fetch_one(&pool)
        .await
        .expect("after hijack attempt");
    assert_eq!(session_after_hijack, dev1_session);
    assert!(muted_after);
    assert!(deafened_after);

    // Same-session idempotent join from Device 1 succeeds and preserves muted/deafened.
    assert_eq!(
        srv.post_call(&alice_dev1.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );
    let (muted_idem, deafened_idem): (bool, bool) = sqlx::query_as(
        "SELECT muted, deafened FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(alice_dev1.user.id)
    .fetch_one(&pool)
    .await
    .expect("idempotent join");
    assert!(muted_idem);
    assert!(deafened_idem);

    // Backdate Alice's joined_at by 60s, then Device 1 leaves.
    sqlx::query(
        "UPDATE call_participants \
         SET joined_at = now() - interval '60 seconds' \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(alice_dev1.user.id)
    .execute(&pool)
    .await
    .expect("backdate alice joined_at");

    let old_joined_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT joined_at FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(alice_dev1.user.id)
    .fetch_one(&pool)
    .await
    .expect("old joined_at");

    assert_eq!(
        srv.post_call(&alice_dev1.tokens.access_token, started.call.id, "leave")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    // Now Alice reconnects from Device 2: succeeds, transfers session_id, resets muted/deafened/joined_at.
    assert_eq!(
        srv.post_call(&alice_dev2.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );
    let (dev2_session, state_after, muted_reset, deafened_reset, new_joined_at): (
        Option<Uuid>,
        String,
        bool,
        bool,
        DateTime<Utc>,
    ) = sqlx::query_as(
        "SELECT session_id, state, muted, deafened, joined_at \
         FROM call_participants \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(alice_dev1.user.id)
    .fetch_one(&pool)
    .await
    .expect("reconnected participant");

    assert!(dev2_session.is_some());
    assert_ne!(dev2_session, dev1_session);
    assert_eq!(state_after, "joined");
    assert!(!muted_reset);
    assert!(!deafened_reset);
    assert!(new_joined_at > old_joined_at + ChronoDuration::seconds(30));

    // Device 2 now owns /token, while Device 1 is rejected.
    assert_eq!(
        srv.post_call(&alice_dev2.tokens.access_token, started.call.id, "token")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        srv.post_call(&alice_dev1.tokens.access_token, started.call.id, "token")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

// ---------------------------------------------------------------------------
// I2 regression: reconciler per-participant joined_at grace & ListParticipants race
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn reconciler_protects_fresh_participant_and_concurrent_join_race(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let alice = srv.register("alice_i2", "Alice").await;
    let bob = srv.register("bob_i2", "Bob").await;
    let carol = srv.register("carol_i2", "Carol").await;

    let group = srv
        .create_group(
            &alice.tokens.access_token,
            "I2 Squad",
            vec![bob.user.id, carol.user.id],
        )
        .await;

    // Alice starts group call; backdate call + Alice's joined_at past 30s grace.
    let started = srv
        .start_call_empty(&alice.tokens.access_token, group.id)
        .await;
    sqlx::query(
        "UPDATE calls \
         SET started_at = now() - interval '60 seconds', \
             activated_at = now() - interval '60 seconds' \
         WHERE id = $1",
    )
    .bind(started.call.id)
    .execute(&pool)
    .await
    .expect("backdate call");
    sqlx::query(
        "UPDATE call_participants \
         SET joined_at = now() - interval '60 seconds' \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(alice.user.id)
    .execute(&pool)
    .await
    .expect("backdate alice joined_at");

    // Bob joins NOW (inside 30s per-participant grace) and hasn't connected to LiveKit yet.
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    // Case 1: LiveKit only sees Alice -> Bob MUST NOT be marked left.
    srv.livekit
        .set_room_participants(&started.call.livekit_room, vec![alice.user.id.to_string()]);
    let rep1 = reconcile_calls_once(&srv.state).await.expect("reconcile 1");
    assert_eq!(rep1.updated_active, 0);
    assert_eq!(rep1.ended_active, 0);

    let bob_state: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob state");
    assert_eq!(bob_state, "joined");

    // Case 2: LiveKit returns 404 (Alice gone too) -> stale Alice is marked left,
    // fresh Bob stays joined, and the group call remains active!
    srv.livekit.set_room_not_found(&started.call.livekit_room);
    let rep2 = reconcile_calls_once(&srv.state).await.expect("reconcile 2");
    assert_eq!(rep2.updated_active, 1);
    assert_eq!(rep2.ended_active, 0);
    assert_eq!(srv.call_status(started.call.id).await, "active");

    let (alice_state2, bob_state2): (String, String) = sqlx::query_as(
        "SELECT \
             (SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2), \
             (SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $3)",
    )
    .bind(started.call.id)
    .bind(alice.user.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("states after partial eviction");
    assert_eq!(alice_state2, "left");
    assert_eq!(bob_state2, "joined");

    // Case 3: Race between ListParticipants and Carol's concurrent join_call.
    // Backdate Bob past grace, arm barrier in mock ListParticipants, start reconciler,
    // join Carol while ListParticipants is in flight, then release ListParticipants (returns 404).
    sqlx::query(
        "UPDATE call_participants \
         SET joined_at = now() - interval '60 seconds' \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .execute(&pool)
    .await
    .expect("backdate bob joined_at");

    let (entered, release) = srv.livekit.arm_list_barrier();
    let rec_state = srv.state.clone();
    let rec_task = tokio::spawn(async move { reconcile_calls_once(&rec_state).await });

    // Wait until reconciler has captured polled_at and entered ListParticipants.
    entered.notified().await;

    // Carol joins concurrently while ListParticipants is still in flight.
    assert_eq!(
        srv.post_call(&carol.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    // Release ListParticipants (returns 404 stale snapshot without Carol).
    release.notify_one();
    let rep3 = rec_task
        .await
        .expect("reconciler task join")
        .expect("reconcile 3");

    // Stale Bob is evicted, Carol (joined_at > polled_at) stays joined, call stays active!
    assert_eq!(rep3.updated_active, 1);
    assert_eq!(rep3.ended_active, 0);
    assert_eq!(srv.call_status(started.call.id).await, "active");

    let (bob_state3, carol_state3): (String, String) = sqlx::query_as(
        "SELECT \
             (SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2), \
             (SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $3)",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .bind(carol.user.id)
    .fetch_one(&pool)
    .await
    .expect("states after race");
    assert_eq!(bob_state3, "left");
    assert_eq!(carol_state3, "joined");

    // Case 4: Once Carol is also past 30s grace and still absent from LiveKit, call ends.
    sqlx::query(
        "UPDATE call_participants \
         SET joined_at = now() - interval '35 seconds' \
         WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(carol.user.id)
    .execute(&pool)
    .await
    .expect("backdate carol joined_at");

    let rep4 = reconcile_calls_once(&srv.state).await.expect("reconcile 4");
    assert_eq!(rep4.ended_active, 1);
    assert_eq!(srv.call_status(started.call.id).await, "ended");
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
    panic!("timed out waiting for lock waiter matching {query_substring:?}");
}

// ---------------------------------------------------------------------------
// A4 + S3: Concurrent kick serializes with start_call and join_call via chat_sequences
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn calls_a4_s3_concurrent_kick_serializes_with_start_and_join_call(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let alice = srv.register("alice_a4", "Alice").await;
    let bob = srv.register("bob_a4", "Bob").await;
    let carol = srv.register("carol_a4", "Carol").await;
    let group = srv
        .create_group(
            &alice.tokens.access_token,
            "A4 Group",
            vec![bob.user.id, carol.user.id],
        )
        .await;

    // 1. Race start_call against concurrent kick holding chat_sequences FOR UPDATE.
    {
        let mut blocker_tx = pool.begin().await.expect("begin blocker_tx");
        sqlx::query("SELECT last_event_seq FROM chat_sequences WHERE chat_id = $1 FOR UPDATE")
            .bind(group.id)
            .fetch_one(&mut *blocker_tx)
            .await
            .expect("lock chat_sequences");

        let client = srv.client.clone();
        let url = srv.url(&format!("/api/v1/chats/{}/calls", group.id));
        let token = bob.tokens.access_token.clone();
        let start_task = tokio::spawn(async move {
            client
                .post(url)
                .bearer_auth(token)
                .send()
                .await
                .expect("start_call request")
        });

        wait_for_lock_waiter(&pool, "FROM chat_sequences").await;

        sqlx::query("UPDATE chat_members SET left_at = now() WHERE chat_id = $1 AND user_id = $2")
            .bind(group.id)
            .bind(bob.user.id)
            .execute(&mut *blocker_tx)
            .await
            .expect("kick bob");
        blocker_tx.commit().await.expect("commit blocker_tx");

        let resp = start_task.await.expect("join start_task");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let err: ApiError = resp.json().await.expect("api error");
        assert_eq!(err.code, ErrorCode::NotMember);

        let call_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calls WHERE chat_id = $1")
            .bind(group.id)
            .fetch_one(&pool)
            .await
            .expect("count calls");
        assert_eq!(call_count, 0, "kicked user must not create a call");
    }

    // 2. Race join_call against concurrent kick holding chat_sequences FOR UPDATE.
    let started = srv
        .start_call_empty(&alice.tokens.access_token, group.id)
        .await;
    {
        let mut blocker_tx = pool.begin().await.expect("begin blocker_tx");
        sqlx::query("SELECT last_event_seq FROM chat_sequences WHERE chat_id = $1 FOR UPDATE")
            .bind(group.id)
            .fetch_one(&mut *blocker_tx)
            .await
            .expect("lock chat_sequences");

        let client = srv.client.clone();
        let url = srv.url(&format!("/api/v1/calls/{}/join", started.call.id));
        let token = carol.tokens.access_token.clone();
        let join_task = tokio::spawn(async move {
            client
                .post(url)
                .bearer_auth(token)
                .send()
                .await
                .expect("join_call request")
        });

        wait_for_lock_waiter(&pool, "FROM chat_sequences").await;

        sqlx::query("UPDATE chat_members SET left_at = now() WHERE chat_id = $1 AND user_id = $2")
            .bind(group.id)
            .bind(carol.user.id)
            .execute(&mut *blocker_tx)
            .await
            .expect("kick carol");
        blocker_tx.commit().await.expect("commit blocker_tx");

        let resp = join_task.await.expect("join join_task");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let err: ApiError = resp.json().await.expect("api error");
        assert_eq!(err.code, ErrorCode::NotMember);

        let carol_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM call_participants WHERE call_id = $1 AND user_id = $2",
        )
        .bind(started.call.id)
        .bind(carol.user.id)
        .fetch_one(&pool)
        .await
        .expect("count carol participant rows");
        assert_eq!(
            carol_rows, 0,
            "kicked user must not be inserted into call_participants"
        );
    }
}

// ---------------------------------------------------------------------------
// S2: participant_left webhook does not evict a concurrent rejoin
// ---------------------------------------------------------------------------

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn calls_s2_webhook_participant_left_does_not_evict_concurrent_rejoin(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;

    let internal_app = build_internal_router(srv.state.clone());
    let internal_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind internal");
    let internal_addr = internal_listener.local_addr().expect("internal addr");
    tokio::spawn(async move {
        let _ = axum::serve(internal_listener, internal_app).await;
    });
    let webhook_url = format!("http://{internal_addr}/internal/livekit/webhook");

    let alice = srv.register("alice_s2", "Alice").await;
    let bob = srv.register("bob_s2", "Bob").await;
    let group = srv
        .create_group(&alice.tokens.access_token, "S2 Group", vec![bob.user.id])
        .await;

    let started = srv
        .start_call_empty(&alice.tokens.access_token, group.id)
        .await;
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    // LiveKit reports only Alice (Bob briefly disconnected before rejoining).
    srv.livekit
        .set_room_participants(&started.call.livekit_room, vec![alice.user.id.to_string()]);

    let webhook_body = serde_json::to_vec(&json!({
        "event": "participant_left",
        "room": { "name": started.call.livekit_room },
        "participant": { "identity": bob.user.id.to_string() }
    }))
    .expect("webhook body");
    let jwt = sign_webhook_jwt(
        &srv.state.config.livekit_api_key,
        &srv.state.config.livekit_api_secret,
        &webhook_body,
    )
    .expect("sign webhook");

    // Arm ListParticipants barrier so we can interleave Bob's rejoin after polled_at is captured.
    let (entered, release) = srv.livekit.arm_list_barrier();
    let client = srv.client.clone();
    let wh_url = webhook_url.clone();
    let wh_body = webhook_body.clone();
    let wh_jwt = jwt.clone();
    let wh_task = tokio::spawn(async move {
        client
            .post(wh_url)
            .bearer_auth(wh_jwt)
            .header("content-type", "application/webhook+json")
            .body(wh_body)
            .send()
            .await
            .expect("webhook post")
    });

    entered.notified().await;

    // Sleep briefly so DB now() on rejoin is strictly greater than polled_at.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "leave")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    release.notify_one();
    let wh_resp = wh_task.await.expect("webhook task");
    assert_eq!(wh_resp.status(), StatusCode::OK);

    // Stale participant_left webhook MUST NOT evict Bob's fresh rejoin.
    let bob_state: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob state after stale webhook");
    assert_eq!(bob_state, "joined");

    // A subsequent webhook polled AFTER Bob's rejoin DOES mark Bob left.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let wh_resp2 = srv
        .client
        .post(&webhook_url)
        .bearer_auth(&jwt)
        .header("content-type", "application/webhook+json")
        .body(webhook_body)
        .send()
        .await
        .expect("webhook post 2");
    assert_eq!(wh_resp2.status(), StatusCode::OK);

    let bob_state2: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob state after fresh webhook");
    assert_eq!(bob_state2, "left");
}

#[sqlx::test]
#[ignore = "requires DATABASE_URL"]
async fn calls_s2_webhook_participant_left_does_not_evict_same_session_rejoin_without_leave(
    pool: PgPool,
) {
    let srv = TestServer::start(pool.clone()).await;

    let internal_app = build_internal_router(srv.state.clone());
    let internal_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind internal");
    let internal_addr = internal_listener.local_addr().expect("internal addr");
    tokio::spawn(async move {
        let _ = axum::serve(internal_listener, internal_app).await;
    });
    let webhook_url = format!("http://{internal_addr}/internal/livekit/webhook");

    let alice = srv.register("alice_s2_noleave", "Alice").await;
    let bob = srv.register("bob_s2_noleave", "Bob").await;
    let group = srv
        .create_group(
            &alice.tokens.access_token,
            "S2 NoLeave Group",
            vec![bob.user.id],
        )
        .await;

    let started = srv
        .start_call_empty(&alice.tokens.access_token, group.id)
        .await;
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    let initial_joined_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT joined_at FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob initial joined_at");

    // LiveKit reports only Alice (Bob briefly dropped from LiveKit without calling /leave).
    srv.livekit
        .set_room_participants(&started.call.livekit_room, vec![alice.user.id.to_string()]);

    let webhook_body = serde_json::to_vec(&json!({
        "event": "participant_left",
        "room": { "name": started.call.livekit_room },
        "participant": { "identity": bob.user.id.to_string() }
    }))
    .expect("webhook body");
    let jwt = sign_webhook_jwt(
        &srv.state.config.livekit_api_key,
        &srv.state.config.livekit_api_secret,
        &webhook_body,
    )
    .expect("sign webhook");

    // Arm ListParticipants barrier so Bob's same-session /join runs after polled_at is captured.
    let (entered, release) = srv.livekit.arm_list_barrier();
    let client = srv.client.clone();
    let wh_url = webhook_url.clone();
    let wh_body = webhook_body.clone();
    let wh_jwt = jwt.clone();
    let wh_task = tokio::spawn(async move {
        client
            .post(wh_url)
            .bearer_auth(wh_jwt)
            .header("content-type", "application/webhook+json")
            .body(wh_body)
            .send()
            .await
            .expect("webhook post")
    });

    entered.notified().await;

    // Sleep briefly so DB now() on repeat /join is strictly greater than polled_at.
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Repeat POST /calls/{id}/join from the same session WITHOUT prior /leave.
    assert_eq!(
        srv.post_call(&bob.tokens.access_token, started.call.id, "join")
            .await
            .status(),
        StatusCode::OK
    );

    let rejoined_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT joined_at FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob joined_at after same-session join");
    assert!(rejoined_at > initial_joined_at);

    release.notify_one();
    let wh_resp = wh_task.await.expect("webhook task");
    assert_eq!(wh_resp.status(), StatusCode::OK);

    // Stale participant_left webhook MUST NOT evict Bob's same-session rejoin.
    let bob_state: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob state after stale webhook");
    assert_eq!(bob_state, "joined");

    // A subsequent webhook polled AFTER Bob's repeat /join DOES mark Bob left.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let wh_resp2 = srv
        .client
        .post(&webhook_url)
        .bearer_auth(&jwt)
        .header("content-type", "application/webhook+json")
        .body(webhook_body)
        .send()
        .await
        .expect("webhook post 2");
    assert_eq!(wh_resp2.status(), StatusCode::OK);

    let bob_state2: String = sqlx::query_scalar(
        "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(started.call.id)
    .bind(bob.user.id)
    .fetch_one(&pool)
    .await
    .expect("bob state after fresh webhook");
    assert_eq!(bob_state2, "left");
}
