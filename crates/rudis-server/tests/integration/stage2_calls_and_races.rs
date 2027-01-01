//! Integration tests for Stage 2 call controls, WS peer telemetry relay & throttling,
//! LiveKit `room_finished` webhook, profile update broadcast & user directory,
//! concurrent edit/delete and reaction races, and `chat_events` pruning.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test stage2_calls_and_races -- --ignored --test-threads=4`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    ApiError, AuthResponse, CallDto, CallParticipantState, ChatDto, ClientWsFrame, CreateDmRequest,
    CreateGroupRequest, EditMessageRequest, ErrorCode, LoginRequest, MessageDto, RegisterRequest,
    SendMessageRequest, ServerWsFrame, StartCallResponse, UpdateCallStateRequest,
    UpdateProfileRequest, UpdateRemoteAudioRequest, UpdateRemoteAudioResponse, UserDto,
    UserSummaryDto, WS_CAP_CALL_TELEMETRY, WS_CAP_USER_UPDATED, WsTicketResponse,
};
use rudis_server::auth::{REMOTE_AUDIO_CONTROL_RPS, hash_password};
use rudis_server::config::{NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::livekit::{room_name_for_call, sign_webhook_jwt};
use rudis_server::routes_attachments::prune_old_chat_events_once;
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_internal_router, build_router};
use serde::Serialize;
use serde_json::json;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

type WsClient = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct TestServer {
    base_url: String,
    ws_url: String,
    internal_url: String,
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
    async fn start(pool: PgPool) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-stage2-calls-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x63u8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "stage2-lk-key".to_owned();
        cfg.livekit_api_secret = "stage2-lk-secret-32-bytes-minimum".to_owned();

        let lk_client = Arc::new(NoopLiveKitClient::healthy());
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
            client: Client::builder().no_proxy().build().expect("http client"),
            static_invite,
            storage_dir,
            state,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn seed_and_login_admin(&self, username: &str, password: &str) -> AuthResponse {
        let id = Uuid::new_v4();
        let hash = hash_password(password.to_owned())
            .await
            .expect("hash admin password");
        sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
             VALUES ($1, $2, $3, $4, 'registered', TRUE)",
        )
        .bind(id)
        .bind(username)
        .bind(username)
        .bind(hash)
        .execute(&self.state.pool)
        .await
        .expect("insert admin");

        let resp = self
            .client
            .post(self.url("/api/v1/auth/login"))
            .json(&LoginRequest {
                username: username.to_owned(),
                password: password.to_owned(),
                device_label: "admin-device".to_owned(),
            })
            .send()
            .await
            .expect("admin login");
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.expect("admin login json")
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

    async fn post_empty(&self, token: &str, path: &str) -> Response {
        self.client
            .post(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("POST empty")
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

    async fn ws_connect_with_caps(&self, token: &str, capabilities: Vec<String>) -> WsClient {
        let ticket_resp = self.post_empty(token, "/api/v1/ws-ticket").await;
        assert_eq!(ticket_resp.status(), StatusCode::OK);
        let parsed: WsTicketResponse = ticket_resp.json().await.expect("ws ticket json");

        let (mut ws, _) = connect_async(&self.ws_url).await.expect("ws connect");
        ws_send(
            &mut ws,
            &ClientWsFrame::Hello {
                ticket: parsed.ticket,
                cursors: BTreeMap::new(),
                capabilities,
            },
        )
        .await;
        let ack = ws_recv_timeout(&mut ws, Duration::from_secs(3))
            .await
            .expect("HelloAck");
        assert!(matches!(ack, ServerWsFrame::HelloAck { .. }), "got {ack:?}");
        ws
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
// 1. call_state_update_remote_audio_rbac_rate_limit_and_ws_delivery
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn call_state_update_remote_audio_rbac_rate_limit_and_ws_delivery(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let admin = srv
        .seed_and_login_admin("admin_s2_call", "AdminCallPass123!")
        .await;
    let bob = srv.register("bob_s2_call", "Bob Call").await;
    let dm = srv.create_dm(&admin.tokens.access_token, bob.user.id).await;

    let caps = vec![
        WS_CAP_USER_UPDATED.to_owned(),
        WS_CAP_CALL_TELEMETRY.to_owned(),
    ];
    let mut admin_ws = srv
        .ws_connect_with_caps(&admin.tokens.access_token, caps.clone())
        .await;
    let mut bob_ws = srv
        .ws_connect_with_caps(&bob.tokens.access_token, caps)
        .await;

    // Start DM call as admin and accept as bob -> both joined, call active.
    let start_resp = srv
        .post_empty(
            &admin.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", dm.id),
        )
        .await;
    assert_eq!(start_resp.status(), StatusCode::CREATED);
    let started: StartCallResponse = start_resp.json().await.expect("start call json");
    let call_id = started.call.id;

    let accept_resp = srv
        .post_empty(
            &bob.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/accept"),
        )
        .await;
    assert_eq!(accept_resp.status(), StatusCode::OK);

    // 1. `POST /api/v1/calls/{call_id}/state` updates muted/deafened/camera_on and broadcasts WS CallUpdated.
    let state_resp = srv
        .post_json(
            &admin.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/state"),
            &UpdateCallStateRequest {
                muted: Some(true),
                deafened: Some(true),
                camera_on: Some(true),
            },
        )
        .await;
    assert_eq!(state_resp.status(), StatusCode::OK);
    let updated_call: CallDto = state_resp.json().await.expect("call dto json");
    let admin_part = updated_call
        .participants
        .iter()
        .find(|p| p.user_id == admin.user.id)
        .expect("admin participant");
    assert_eq!(admin_part.state, CallParticipantState::Joined);
    assert!(admin_part.muted);
    assert!(admin_part.deafened);
    assert!(admin_part.camera_on);

    let bob_update = ws_wait_for(&mut bob_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::CallUpdated { call, .. }
                if call.id == call_id
                    && call.participants.iter().any(|p| {
                        p.user_id == admin.user.id && p.muted && p.deafened && p.camera_on
                    })
        )
    })
    .await;
    assert!(
        bob_update.is_some(),
        "bob should receive CallUpdated with muted/deafened/camera_on=true"
    );

    // Toggle back to false and verify HTTP response reflects the cleared flags.
    let reset_resp = srv
        .post_json(
            &admin.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/state"),
            &UpdateCallStateRequest {
                muted: Some(false),
                deafened: Some(false),
                camera_on: Some(false),
            },
        )
        .await;
    assert_eq!(reset_resp.status(), StatusCode::OK);
    let reset_call: CallDto = reset_resp.json().await.expect("reset call json");
    let admin_reset = reset_call
        .participants
        .iter()
        .find(|p| p.user_id == admin.user.id)
        .expect("admin participant reset");
    assert!(!admin_reset.muted && !admin_reset.deafened && !admin_reset.camera_on);

    // 2. Remote audio control RBAC: non-admin receives 403 Forbidden.
    let non_admin_audio = srv
        .post_json(
            &bob.tokens.access_token,
            &format!(
                "/api/v1/calls/{call_id}/participants/{}/audio-control",
                admin.user.id
            ),
            &UpdateRemoteAudioRequest {
                vad_threshold_db: Some(-35.0),
                mic_gain: Some(1.2),
            },
        )
        .await;
    assert_eq!(non_admin_audio.status(), StatusCode::FORBIDDEN);
    let err_403: ApiError = non_admin_audio.json().await.expect("403 json");
    assert_eq!(err_403.code, ErrorCode::Forbidden);

    // 3. Remote audio control by admin -> 200 OK + WS `CallRemoteAudioControl` delivered to Bob.
    let audio_path = format!(
        "/api/v1/calls/{call_id}/participants/{}/audio-control",
        bob.user.id
    );
    let admin_audio = srv
        .post_json(
            &admin.tokens.access_token,
            &audio_path,
            &UpdateRemoteAudioRequest {
                vad_threshold_db: Some(-35.5),
                mic_gain: Some(1.35),
            },
        )
        .await;
    assert_eq!(admin_audio.status(), StatusCode::OK);
    let audio_dto: UpdateRemoteAudioResponse =
        admin_audio.json().await.expect("remote audio response");
    assert_eq!(audio_dto.call_id, call_id);
    assert_eq!(audio_dto.target_user_id, bob.user.id);
    assert_eq!(audio_dto.vad_threshold_db, Some(-35.5));
    assert_eq!(audio_dto.mic_gain, Some(1.35));

    let bob_ctrl = ws_wait_for(&mut bob_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::CallRemoteAudioControl {
                call_id: cid,
                actor_user_id,
                target_user_id,
                vad_threshold_db_tenths: Some(-355),
                mic_gain_permille: Some(1350),
            } if *cid == call_id
                && *actor_user_id == admin.user.id
                && *target_user_id == bob.user.id
        )
    })
    .await;
    assert!(
        bob_ctrl.is_some(),
        "bob should receive ServerWsFrame::CallRemoteAudioControl over WS"
    );

    // 4. Rate limit (`REMOTE_AUDIO_CONTROL_RPS = 4/s`): 3 more immediate requests succeed,
    //    5th request in the same second returns 429 RATE_LIMITED.
    for slot in 2..=REMOTE_AUDIO_CONTROL_RPS {
        let resp = srv
            .post_json(
                &admin.tokens.access_token,
                &audio_path,
                &UpdateRemoteAudioRequest {
                    vad_threshold_db: Some(-34.0),
                    mic_gain: Some(1.1),
                },
            )
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "slot {slot} should stay within REMOTE_AUDIO_CONTROL_RPS={REMOTE_AUDIO_CONTROL_RPS}"
        );
    }

    let rate_limited = srv
        .post_json(
            &admin.tokens.access_token,
            &audio_path,
            &UpdateRemoteAudioRequest {
                vad_threshold_db: Some(-33.0),
                mic_gain: Some(1.0),
            },
        )
        .await;
    assert_eq!(rate_limited.status(), StatusCode::TOO_MANY_REQUESTS);
    let err_429: ApiError = rate_limited.json().await.expect("429 json");
    assert_eq!(err_429.code, ErrorCode::RateLimited);

    let _ = admin_ws.close(None).await;
    let _ = bob_ws.close(None).await;
}

// ---------------------------------------------------------------------------
// 2. ws_call_peer_telemetry_relay_and_throttle_and_webhook_room_finished
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn ws_call_peer_telemetry_relay_and_throttle_and_webhook_room_finished(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let admin = srv
        .seed_and_login_admin("admin_tel_relay", "AdminRelayPass123!")
        .await;
    let alice = srv.register("alice_tel_relay", "Alice Relay").await;
    let bob = srv.register("bob_tel_relay", "Bob Relay").await;

    let group = srv
        .create_group(
            &admin.tokens.access_token,
            "Telemetry Squad",
            vec![alice.user.id, bob.user.id],
        )
        .await;

    let caps = vec![WS_CAP_CALL_TELEMETRY.to_owned()];
    let mut admin_ws = srv
        .ws_connect_with_caps(&admin.tokens.access_token, caps.clone())
        .await;
    let mut alice_ws = srv
        .ws_connect_with_caps(&alice.tokens.access_token, caps.clone())
        .await;
    let mut bob_ws = srv
        .ws_connect_with_caps(&bob.tokens.access_token, caps)
        .await;

    // Start group call (immediately active) and join Alice + Bob.
    let start_resp = srv
        .post_empty(
            &admin.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
        )
        .await;
    assert_eq!(start_resp.status(), StatusCode::CREATED);
    let started: StartCallResponse = start_resp.json().await.expect("start group call");
    let call_id = started.call.id;

    assert_eq!(
        srv.post_empty(
            &alice.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/join")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        srv.post_empty(
            &bob.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/join")
        )
        .await
        .status(),
        StatusCode::OK
    );

    // 1. Alice sends CallPeerTelemetry with VAD + mic_gain:
    //    - Admin receives full fields (`vad_threshold_db_tenths` + `mic_gain_permille`)
    //    - Regular user Bob receives `rtt_ms` only (`vad`/`mic` stripped to `None`).
    ws_send(
        &mut alice_ws,
        &ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: 42,
            vad_threshold_db_tenths: Some(-380),
            mic_gain_permille: Some(1250),
        },
    )
    .await;

    let admin_frame = ws_wait_for(&mut admin_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::CallPeerTelemetry {
                call_id: cid,
                user_id,
                ..
            } if *cid == call_id && *user_id == alice.user.id
        )
    })
    .await
    .expect("admin should receive CallPeerTelemetry");
    assert_eq!(
        admin_frame,
        ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id: alice.user.id,
            rtt_ms: 42,
            vad_threshold_db_tenths: Some(-380),
            mic_gain_permille: Some(1250),
        }
    );

    let bob_frame = ws_wait_for(&mut bob_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::CallPeerTelemetry {
                call_id: cid,
                user_id,
                ..
            } if *cid == call_id && *user_id == alice.user.id
        )
    })
    .await
    .expect("bob should receive CallPeerTelemetry");
    assert_eq!(
        bob_frame,
        ServerWsFrame::CallPeerTelemetry {
            call_id,
            user_id: alice.user.id,
            rtt_ms: 42,
            vad_threshold_db_tenths: None,
            mic_gain_permille: None,
        }
    );

    // 2. Immediate follow-up (<1500 ms) from Alice is throttled by WsHub.
    ws_send(
        &mut alice_ws,
        &ClientWsFrame::CallPeerTelemetry {
            call_id,
            rtt_ms: 99,
            vad_threshold_db_tenths: Some(-300),
            mic_gain_permille: Some(1500),
        },
    )
    .await;
    let throttled = ws_wait_for(&mut admin_ws, Duration::from_millis(350), |f| {
        matches!(
            f,
            ServerWsFrame::CallPeerTelemetry {
                call_id: cid,
                user_id,
                rtt_ms: 99,
                ..
            } if *cid == call_id && *user_id == alice.user.id
        )
    })
    .await;
    assert!(
        throttled.is_none(),
        "immediate second CallPeerTelemetry should be throttled"
    );

    // 3. Signed LiveKit `room_finished` webhook ends the call in DB and broadcasts `CallEnded`.
    let webhook_body = serde_json::to_vec(&json!({
        "event": "room_finished",
        "room": {
            "name": room_name_for_call(call_id),
        }
    }))
    .expect("serialize room_finished webhook");
    let jwt = sign_webhook_jwt(
        &srv.state.config.livekit_api_key,
        &srv.state.config.livekit_api_secret,
        &webhook_body,
    )
    .expect("sign webhook jwt");

    let wh_resp = srv
        .client
        .post(format!("{}/internal/livekit/webhook", srv.internal_url))
        .header("Authorization", jwt)
        .body(webhook_body)
        .send()
        .await
        .expect("send room_finished webhook");
    assert_eq!(wh_resp.status(), StatusCode::OK);

    let db_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&pool)
        .await
        .expect("load call status");
    assert_eq!(db_status, "ended");

    let admin_ended = ws_wait_for(&mut admin_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::CallEnded {
                call_id: cid,
                chat_id,
                ..
            } if *cid == call_id && *chat_id == group.id
        )
    })
    .await;
    assert!(admin_ended.is_some(), "admin should receive CallEnded");

    let bob_ended = ws_wait_for(&mut bob_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::CallEnded {
                call_id: cid,
                chat_id,
                ..
            } if *cid == call_id && *chat_id == group.id
        )
    })
    .await;
    assert!(bob_ended.is_some(), "bob should receive CallEnded");
}

// ---------------------------------------------------------------------------
// 3. patch_me_broadcasts_user_updated_and_lists_users
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn patch_me_broadcasts_user_updated_and_lists_users(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let alice = srv.register("alice_profile", "Alice Original").await;
    let bob = srv.register("bob_cap", "Bob Cap").await;
    let carol = srv.register("carol_legacy", "Carol Legacy").await;

    let mut bob_ws = srv
        .ws_connect_with_caps(
            &bob.tokens.access_token,
            vec![WS_CAP_USER_UPDATED.to_owned()],
        )
        .await;
    let mut carol_ws = srv
        .ws_connect_with_caps(&carol.tokens.access_token, Vec::new())
        .await;

    let patch_resp = srv
        .client
        .patch(srv.url("/api/v1/me"))
        .bearer_auth(&alice.tokens.access_token)
        .json(&UpdateProfileRequest {
            display_name: "Alice Renamed".to_owned(),
        })
        .send()
        .await
        .expect("PATCH /api/v1/me");
    assert_eq!(patch_resp.status(), StatusCode::OK);
    let updated_me: UserDto = patch_resp.json().await.expect("updated me json");
    assert_eq!(updated_me.id, alice.user.id);
    assert_eq!(updated_me.display_name, "Alice Renamed");

    // Client advertising `user_updated` receives `ServerWsFrame::UserUpdated`.
    let bob_event = ws_wait_for(&mut bob_ws, Duration::from_secs(3), |f| {
        matches!(
            f,
            ServerWsFrame::UserUpdated { user }
                if user.id == alice.user.id && user.display_name == "Alice Renamed"
        )
    })
    .await;
    assert!(
        bob_event.is_some(),
        "capable client should receive UserUpdated"
    );

    // Client without `user_updated` capability must NOT receive `UserUpdated`.
    ws_send(&mut carol_ws, &ClientWsFrame::Ping { seq: 77 }).await;
    let mut saw_user_updated = false;
    let mut saw_pong = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let slice = remaining.min(Duration::from_millis(300));
        let Some(frame) = ws_recv_timeout(&mut carol_ws, slice).await else {
            continue;
        };
        match frame {
            ServerWsFrame::UserUpdated { .. } => saw_user_updated = true,
            ServerWsFrame::Pong { seq: 77 } => {
                saw_pong = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_pong, "legacy client should still receive Pong");
    assert!(
        !saw_user_updated,
        "client without user_updated capability must not receive UserUpdated"
    );

    // `GET /api/v1/users` reflects the updated display_name.
    let users_resp = srv
        .client
        .get(srv.url("/api/v1/users"))
        .bearer_auth(&bob.tokens.access_token)
        .send()
        .await
        .expect("GET /api/v1/users");
    assert_eq!(users_resp.status(), StatusCode::OK);
    let users: Vec<UserSummaryDto> = users_resp.json().await.expect("users json");
    let alice_summary = users
        .iter()
        .find(|u| u.id == alice.user.id)
        .expect("alice in /api/v1/users");
    assert_eq!(alice_summary.display_name, "Alice Renamed");
}

// ---------------------------------------------------------------------------
// 4. concurrent_edit_vs_delete_and_reactions_and_prune_chat_events
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_edit_vs_delete_and_reactions_and_prune_chat_events(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let alice = srv.register("alice_race", "Alice Race").await;
    let bob = srv.register("bob_race", "Bob Race").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let msg_ed = srv
        .send_message(&alice.tokens.access_token, dm.id, "race target edit/delete")
        .await;
    let msg_react = srv
        .send_message(&alice.tokens.access_token, dm.id, "race target reactions")
        .await;

    // 1. Concurrent PATCH (edit) and DELETE on the same message -> no 500, final state is deleted.
    let edit_url = srv.url(&format!("/api/v1/chats/{}/messages/{}", dm.id, msg_ed.id));
    let del_url = edit_url.clone();
    let (edit_resp, del_resp) = tokio::join!(
        srv.client
            .patch(&edit_url)
            .bearer_auth(&alice.tokens.access_token)
            .json(&EditMessageRequest {
                body: "edited concurrently".to_owned(),
            })
            .send(),
        srv.client
            .delete(&del_url)
            .bearer_auth(&alice.tokens.access_token)
            .send(),
    );
    let edit_resp = edit_resp.expect("concurrent edit");
    let del_resp = del_resp.expect("concurrent delete");

    assert!(
        !edit_resp.status().is_server_error(),
        "concurrent edit must not 5xx, got {}",
        edit_resp.status()
    );
    assert!(
        !del_resp.status().is_server_error(),
        "concurrent delete must not 5xx, got {}",
        del_resp.status()
    );
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);
    assert!(
        edit_resp.status() == StatusCode::OK || edit_resp.status() == StatusCode::CONFLICT,
        "unexpected concurrent edit status: {}",
        edit_resp.status()
    );

    // After concurrent operations finish, the message is deleted and any subsequent edit returns 409 MESSAGE_DELETED.
    let is_deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM messages WHERE id = $1")
            .bind(msg_ed.id)
            .fetch_one(&pool)
            .await
            .expect("check deleted_at");
    assert!(is_deleted);

    let post_del_edit = srv
        .client
        .patch(&edit_url)
        .bearer_auth(&alice.tokens.access_token)
        .json(&EditMessageRequest {
            body: "edit after delete".to_owned(),
        })
        .send()
        .await
        .expect("post-delete edit");
    assert_eq!(post_del_edit.status(), StatusCode::CONFLICT);
    let del_err: ApiError = post_del_edit.json().await.expect("deleted err json");
    assert_eq!(del_err.code, ErrorCode::MessageDeleted);

    // 2. Concurrent PUT/DELETE reactions on one message -> no 500 or deadlock, clean DB state.
    let fire_url = srv.url(&format!(
        "/api/v1/chats/{}/messages/{}/reactions/🔥",
        dm.id, msg_react.id
    ));
    let thumb_url = srv.url(&format!(
        "/api/v1/chats/{}/messages/{}/reactions/👍",
        dm.id, msg_react.id
    ));
    let party_url = srv.url(&format!(
        "/api/v1/chats/{}/messages/{}/reactions/🎉",
        dm.id, msg_react.id
    ));

    let (r1, r2, r3, r4, r5) = tokio::join!(
        srv.client
            .put(&fire_url)
            .bearer_auth(&alice.tokens.access_token)
            .send(),
        srv.client
            .delete(&fire_url)
            .bearer_auth(&alice.tokens.access_token)
            .send(),
        srv.client
            .put(&fire_url)
            .bearer_auth(&bob.tokens.access_token)
            .send(),
        srv.client
            .put(&thumb_url)
            .bearer_auth(&alice.tokens.access_token)
            .send(),
        srv.client
            .put(&party_url)
            .bearer_auth(&bob.tokens.access_token)
            .send(),
    );
    for (idx, resp) in [r1, r2, r3, r4, r5].into_iter().enumerate() {
        let resp = resp.expect("concurrent reaction request");
        assert!(
            !resp.status().is_server_error(),
            "reaction request #{idx} returned {}",
            resp.status()
        );
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    let db_reactions: Vec<(Uuid, String)> = sqlx::query(
        "SELECT user_id, emoji FROM message_reactions WHERE message_id = $1 ORDER BY user_id, emoji",
    )
    .bind(msg_react.id)
    .fetch_all(&pool)
    .await
    .expect("load reactions")
    .into_iter()
    .map(|row| {
        (
            row.try_get::<Uuid, _>("user_id").expect("uid"),
            row.try_get::<String, _>("emoji").expect("emoji"),
        )
    })
    .collect();
    assert!(db_reactions.contains(&(bob.user.id, "🔥".to_owned())));
    assert!(db_reactions.contains(&(bob.user.id, "🎉".to_owned())));
    assert!(db_reactions.contains(&(alice.user.id, "👍".to_owned())));

    // 3. `prune_old_chat_events_once`: rows older than 7 days are pruned, fresh rows remain.
    let oldest_seq: i64 =
        sqlx::query_scalar("SELECT MIN(event_seq) FROM chat_events WHERE chat_id = $1")
            .bind(dm.id)
            .fetch_one(&pool)
            .await
            .expect("min event_seq");
    let before_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM chat_events WHERE chat_id = $1")
            .bind(dm.id)
            .fetch_one(&pool)
            .await
            .expect("count chat_events before");
    assert!(before_count >= 2);

    sqlx::query(
        "UPDATE chat_events \
         SET created_at = now() - interval '8 days' \
         WHERE chat_id = $1 AND event_seq = $2",
    )
    .bind(dm.id)
    .bind(oldest_seq)
    .execute(&pool)
    .await
    .expect("backdate oldest chat_event");

    let pruned = prune_old_chat_events_once(&pool)
        .await
        .expect("prune old chat_events");
    assert_eq!(pruned, 1);

    let after_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM chat_events WHERE chat_id = $1")
            .bind(dm.id)
            .fetch_one(&pool)
            .await
            .expect("count chat_events after");
    assert_eq!(after_count, before_count - 1);
}
