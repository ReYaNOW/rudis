//! Cross-OS unmocked integration tests exercising real `CoreRuntime` (`HttpClient` +
//! `WsSyncClient` + `CallFsm` + GIF picker) against a real loopback `axum` HTTP + WebSocket
//! server.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime, CoreRuntimeConfig,
    CountingUiWaker, InMemorySecretStore, InMemoryStorage, MediaEngine, MockMediaEngine,
    NoopNotificationSink, WsConnectionState,
};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto,
    CallParticipantState, CallStatus, CallSummaryDto, ChatDto, ChatKind, ChatMemberDto,
    ChatMemberRole, ChatSyncSummary, ClientWsFrame, ErrorCode, GifCategoriesResponse, GifItemDto,
    GifSearchResponse, MessagesPageResponse, ServerWsFrame, StartCallRequest, StartCallResponse,
    UpdateCallStateRequest, UserDto, UserKind, UserSummaryDto, WsTicketResponse,
};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Loopback HTTP + WebSocket test server
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GifSearchMode {
    Ok,
    BadGateway,
    InvalidJson,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCallStateUpdate {
    call_id: Uuid,
    req: UpdateCallStateRequest,
}

struct ServerState {
    access_token: String,
    refresh_token: String,
    ws_tx: Option<mpsc::UnboundedSender<ServerWsFrame>>,
    started_calls: Vec<(Uuid, bool, Uuid)>,
    declined_calls: Vec<Uuid>,
    call_state_updates: Vec<RecordedCallStateUpdate>,
    gif_search_mode: GifSearchMode,
}

struct LoopbackServer {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat_id: Uuid,
    state: Mutex<ServerState>,
    ws_ticket_hits: AtomicUsize,
    messages_get_hits: AtomicUsize,
    cats_started: AtomicBool,
    cats_finished: AtomicUsize,
    release_cats: Notify,
}

impl LoopbackServer {
    fn new() -> Self {
        let me = make_user(Uuid::new_v4(), "alice", "Alice");
        let peer = make_user(Uuid::new_v4(), "bob", "Bob");
        Self {
            me,
            peer,
            session_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            state: Mutex::new(ServerState {
                access_token: "access-1".to_string(),
                refresh_token: "refresh-1".to_string(),
                ws_tx: None,
                started_calls: Vec::new(),
                declined_calls: Vec::new(),
                call_state_updates: Vec::new(),
                gif_search_mode: GifSearchMode::Ok,
            }),
            ws_ticket_hits: AtomicUsize::new(0),
            messages_get_hits: AtomicUsize::new(0),
            cats_started: AtomicBool::new(false),
            cats_finished: AtomicUsize::new(0),
            release_cats: Notify::new(),
        }
    }

    fn build_chat_dto(&self) -> ChatDto {
        ChatDto {
            id: self.chat_id,
            kind: ChatKind::Dm,
            title: None,
            members: vec![
                ChatMemberDto {
                    user_id: self.me.id,
                    username: self.me.username.clone(),
                    display_name: self.me.display_name.clone(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Owner,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                ChatMemberDto {
                    user_id: self.peer.id,
                    username: self.peer.username.clone(),
                    display_name: self.peer.display_name.clone(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
            ],
            last_msg_seq: 0,
            last_event_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message: None,
            active_call: None,
            created_at: Utc::now(),
        }
    }

    fn verify_bearer(&self, headers: &HeaderMap) -> Result<(), Response> {
        let expected = self.state.lock().unwrap().access_token.clone();
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if presented == Some(expected.as_str()) {
            Ok(())
        } else {
            Err((
                StatusCode::UNAUTHORIZED,
                Json(ApiError::new(
                    ErrorCode::Unauthorized,
                    "access token invalid",
                )),
            )
                .into_response())
        }
    }

    fn push_ws(&self, frame: ServerWsFrame) {
        if let Some(tx) = self.state.lock().unwrap().ws_tx.as_ref() {
            let _ = tx.send(frame);
        }
    }

    fn set_gif_search_mode(&self, mode: GifSearchMode) {
        self.state.lock().unwrap().gif_search_mode = mode;
    }

    fn started_calls(&self) -> Vec<(Uuid, bool, Uuid)> {
        self.state.lock().unwrap().started_calls.clone()
    }

    fn declined_calls(&self) -> Vec<Uuid> {
        self.state.lock().unwrap().declined_calls.clone()
    }

    fn call_state_updates(&self) -> Vec<RecordedCallStateUpdate> {
        self.state.lock().unwrap().call_state_updates.clone()
    }
}

fn make_user(id: Uuid, username: &str, display_name: &str) -> UserDto {
    UserDto {
        id,
        username: Some(username.to_string()),
        display_name: display_name.to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        disabled_at: None,
        created_at: Utc::now(),
        last_seen_at: None,
        avatar_hash: None,
    }
}

fn make_incoming_call_summary(
    call_id: Uuid,
    chat_id: Uuid,
    caller_id: Uuid,
    callee_id: Uuid,
    with_video: bool,
) -> CallSummaryDto {
    CallSummaryDto {
        id: call_id,
        chat_id,
        kind: CallKind::Dm,
        status: CallStatus::Ringing,
        started_by: caller_id,
        started_at: Utc::now(),
        participants: vec![
            CallParticipantDto {
                user_id: caller_id,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: with_video,
                joined_at: Some(Utc::now()),
            },
            CallParticipantDto {
                user_id: callee_id,
                state: CallParticipantState::Ringing,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: None,
            },
        ],
    }
}

fn make_gif_item(id: &str, title: &str) -> GifItemDto {
    GifItemDto {
        id: id.to_string(),
        title: title.to_string(),
        gif_url: format!("https://gifs.example.test/{id}.gif"),
        preview_url: format!("https://gifs.example.test/{id}-preview.webp"),
        width: 320,
        height: 240,
    }
}

#[derive(Deserialize)]
struct GifSearchQuery {
    q: String,
}

async fn handle_login(State(st): State<Arc<LoopbackServer>>) -> Response {
    let (access_token, refresh_token) = {
        let guard = st.state.lock().unwrap();
        (guard.access_token.clone(), guard.refresh_token.clone())
    };
    (
        StatusCode::OK,
        Json(AuthResponse {
            user: st.me.clone(),
            tokens: AuthTokensDto {
                access_token,
                refresh_token,
                expires_in_secs: 900,
                session_id: st.session_id,
            },
        }),
    )
        .into_response()
}

async fn handle_users(headers: HeaderMap, State(st): State<Arc<LoopbackServer>>) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    (
        StatusCode::OK,
        Json(vec![
            UserSummaryDto {
                id: st.me.id,
                username: st.me.username.clone(),
                display_name: st.me.display_name.clone(),
                kind: st.me.kind,
                online: true,
                last_seen_at: None,
                avatar_hash: None,
            },
            UserSummaryDto {
                id: st.peer.id,
                username: st.peer.username.clone(),
                display_name: st.peer.display_name.clone(),
                kind: st.peer.kind,
                online: true,
                last_seen_at: None,
                avatar_hash: None,
            },
        ]),
    )
        .into_response()
}

async fn handle_chats(headers: HeaderMap, State(st): State<Arc<LoopbackServer>>) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    (StatusCode::OK, Json(vec![st.build_chat_dto()])).into_response()
}

async fn handle_get_messages(
    headers: HeaderMap,
    State(st): State<Arc<LoopbackServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    st.messages_get_hits.fetch_add(1, Ordering::SeqCst);
    (
        StatusCode::OK,
        Json(MessagesPageResponse {
            messages: Vec::new(),
            has_more_before: false,
            has_more_after: false,
        }),
    )
        .into_response()
}

async fn handle_ws_ticket(headers: HeaderMap, State(st): State<Arc<LoopbackServer>>) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    let n = st.ws_ticket_hits.fetch_add(1, Ordering::SeqCst) + 1;
    (
        StatusCode::OK,
        Json(WsTicketResponse {
            ticket: format!("ticket-{n}"),
            expires_in_secs: 30,
        }),
    )
        .into_response()
}

async fn handle_start_call(
    headers: HeaderMap,
    Path(chat_id): Path<Uuid>,
    State(st): State<Arc<LoopbackServer>>,
    Json(req): Json<StartCallRequest>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    let call_id = Uuid::new_v4();
    st.state
        .lock()
        .unwrap()
        .started_calls
        .push((chat_id, req.with_video, call_id));
    let call = CallDto {
        id: call_id,
        chat_id,
        kind: CallKind::Dm,
        status: CallStatus::Ringing,
        livekit_room: format!("room-{call_id}"),
        started_by: st.me.id,
        started_at: Utc::now(),
        activated_at: None,
        ended_at: None,
        end_reason: None,
        participants: vec![
            CallParticipantDto {
                user_id: st.me.id,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: req.with_video,
                joined_at: Some(Utc::now()),
            },
            CallParticipantDto {
                user_id: st.peer.id,
                state: CallParticipantState::Ringing,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: None,
            },
        ],
    };
    (
        StatusCode::OK,
        Json(StartCallResponse {
            call,
            livekit_url: "wss://livekit.loopback.test".to_string(),
            token: format!("lk-token-{call_id}"),
            expires_in_secs: 300,
        }),
    )
        .into_response()
}

async fn handle_decline_call(
    headers: HeaderMap,
    Path(call_id): Path<Uuid>,
    State(st): State<Arc<LoopbackServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    st.state.lock().unwrap().declined_calls.push(call_id);
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_update_call_state(
    headers: HeaderMap,
    Path(call_id): Path<Uuid>,
    State(st): State<Arc<LoopbackServer>>,
    Json(req): Json<UpdateCallStateRequest>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    st.state
        .lock()
        .unwrap()
        .call_state_updates
        .push(RecordedCallStateUpdate { call_id, req });
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_leave_call(
    headers: HeaderMap,
    Path(_call_id): Path<Uuid>,
    State(st): State<Arc<LoopbackServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_gif_search(
    headers: HeaderMap,
    Query(query): Query<GifSearchQuery>,
    State(st): State<Arc<LoopbackServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    let mode = st.state.lock().unwrap().gif_search_mode;
    match mode {
        GifSearchMode::BadGateway => {
            return (StatusCode::BAD_GATEWAY, "upstream gif proxy unavailable").into_response();
        }
        GifSearchMode::InvalidJson => {
            return (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                "{invalid-json",
            )
                .into_response();
        }
        GifSearchMode::Ok => {}
    }

    if query.q == "cats" {
        st.cats_started.store(true, Ordering::SeqCst);
        st.release_cats.notified().await;
        st.cats_finished.fetch_add(1, Ordering::SeqCst);
    }

    let id = format!("gif-{}-1", query.q);
    let title = format!("Result for {}", query.q);
    (
        StatusCode::OK,
        Json(GifSearchResponse {
            configured: true,
            items: vec![make_gif_item(&id, &title)],
            has_next: false,
            next_page: 0,
        }),
    )
        .into_response()
}

async fn handle_gif_categories(
    headers: HeaderMap,
    State(st): State<Arc<LoopbackServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    (
        StatusCode::OK,
        Json(GifCategoriesResponse {
            configured: true,
            categories: Vec::new(),
        }),
    )
        .into_response()
}

async fn handle_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<LoopbackServer>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| drive_ws(socket, st))
}

async fn drive_ws(mut socket: WebSocket, st: Arc<LoopbackServer>) {
    let mut rx = loop {
        let Some(Ok(msg)) = socket.recv().await else {
            return;
        };
        if let AxumWsMessage::Text(txt) = msg
            && let Ok(ClientWsFrame::Hello { .. }) = serde_json::from_str::<ClientWsFrame>(&txt)
        {
            let (tx, rx) = mpsc::unbounded_channel();
            {
                let mut guard = st.state.lock().unwrap();
                guard.ws_tx = Some(tx);
            }
            let ack = ServerWsFrame::HelloAck {
                chats: vec![ChatSyncSummary {
                    chat_id: st.chat_id,
                    last_event_seq: 0,
                    last_msg_seq: 0,
                    unread_count: 0,
                    resync_required: false,
                }],
                online_user_ids: vec![st.me.id, st.peer.id],
                active_calls: Vec::new(),
                negotiated_capabilities: Vec::new(),
            };
            let payload = serde_json::to_string(&ack).unwrap();
            if socket
                .send(AxumWsMessage::Text(payload.into()))
                .await
                .is_err()
            {
                return;
            }
            break rx;
        }
    };

    loop {
        tokio::select! {
            frame = rx.recv() => {
                match frame {
                    Some(frame) => {
                        let payload = serde_json::to_string(&frame).unwrap();
                        if socket.send(AxumWsMessage::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(AxumWsMessage::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn spawn_harness() -> (CoreRuntime, Arc<LoopbackServer>, Arc<MockMediaEngine>) {
    let server = Arc::new(LoopbackServer::new());
    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(handle_get_messages))
        .route("/api/v1/chats/{chat_id}/calls", post(handle_start_call))
        .route("/api/v1/calls/{call_id}/decline", post(handle_decline_call))
        .route(
            "/api/v1/calls/{call_id}/state",
            post(handle_update_call_state),
        )
        .route("/api/v1/calls/{call_id}/leave", post(handle_leave_call))
        .route("/api/v1/gifs/search", get(handle_gif_search))
        .route("/api/v1/gifs/categories", get(handle_gif_categories))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .with_state(Arc::clone(&server));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let server_url = format!("http://{addr}");

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::clone(&media) as Arc<dyn MediaEngine>,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            default_server_url: Some(server_url.clone()),
            ws_backoff: BackoffPolicy {
                base_ms: 20,
                max_ms: 80,
                jitter_ratio: 0.0,
            },
            call_fsm: CallFsmConfig::default(),
            ..CoreRuntimeConfig::default()
        },
    )
    .expect("spawn CoreRuntime");

    runtime.send_command(CoreCommand::Login {
        server_url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_until(Duration::from_secs(5), || {
        let snap = runtime.snapshot();
        snap.auth_phase == AuthPhase::Authenticated && snap.ws_state == WsConnectionState::Connected
    })
    .await;

    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(server.chat_id),
    });
    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().selected_chat_id == Some(server.chat_id)
            && server.messages_get_hits.load(Ordering::SeqCst) >= 1
    })
    .await;

    (runtime, server, media)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn outgoing_call_lifecycle_controls_and_server_ws_call_ended() {
    let (runtime, server, media) = spawn_harness().await;
    let chat_id = server.chat_id;

    // 1. Start an outgoing audio call over real HTTP POST /api/v1/chats/{id}/calls.
    runtime.send_command(CoreCommand::StartCall {
        chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().active_call.is_some() && media.snapshot().active_room.is_some()
    })
    .await;

    let started = server.started_calls();
    assert_eq!(started.len(), 1);
    let (started_chat_id, with_video, call_id) = started[0];
    assert_eq!(started_chat_id, chat_id);
    assert!(!with_video);

    let media_snap = media.snapshot();
    let joined = media_snap.active_room.as_ref().expect("media joined room");
    assert_eq!(joined.url, "wss://livekit.loopback.test");
    assert_eq!(joined.token, format!("lk-token-{call_id}"));
    assert_eq!(joined.local_user_id, server.me.id);
    assert!(!joined.with_video);

    let snap = runtime.snapshot();
    let active = snap.active_call.as_ref().expect("active call present");
    assert_eq!(active.call_id, call_id);
    assert_eq!(active.chat_id, chat_id);
    assert!(!active.muted);
    assert!(!active.deafened);
    assert!(!active.camera_on);

    // 2. Toggle mute, deafen, and camera — verify snapshot, MockMediaEngine, and HTTP state sync.
    runtime.send_command(CoreCommand::SetMuted(true));
    runtime.send_command(CoreCommand::SetDeafened(true));
    runtime.send_command(CoreCommand::SetCameraEnabled(true));

    wait_until(Duration::from_secs(5), || {
        let s = runtime.snapshot();
        let m = media.snapshot();
        s.active_call
            .as_ref()
            .is_some_and(|c| c.muted && c.deafened && c.camera_on)
            && m.muted
            && m.deafened
            && m.camera_enabled
            && server.call_state_updates().len() >= 3
    })
    .await;

    let updates = server.call_state_updates();
    assert!(
        updates
            .iter()
            .any(|u| u.call_id == call_id && u.req.muted == Some(true))
    );
    assert!(
        updates
            .iter()
            .any(|u| u.call_id == call_id && u.req.deafened == Some(true))
    );
    assert!(
        updates
            .iter()
            .any(|u| u.call_id == call_id && u.req.camera_on == Some(true))
    );

    // 3. Server ends the call over real WebSocket -> CoreRuntime leaves room and clears active_call.
    server.push_ws(ServerWsFrame::CallEnded {
        call_id,
        chat_id,
        end_reason: Some("peer_hangup".to_string()),
    });
    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().active_call.is_none()
            && media.snapshot().active_room.is_none()
            && media.snapshot().leave_count >= 1
    })
    .await;

    let final_snap = runtime.snapshot();
    assert!(final_snap.active_call.is_none());
    assert!(!final_snap.active_calls_by_chat.contains_key(&chat_id));
    assert_eq!(media.snapshot().leave_count, 1);
    assert!(media.snapshot().active_room.is_none());
}

#[tokio::test]
async fn incoming_call_server_cancel_and_user_decline() {
    let (runtime, server, media) = spawn_harness().await;
    let chat_id = server.chat_id;

    // 1. Server sends CallRinging over real WS -> incoming_call appears.
    let call1_id = Uuid::new_v4();
    let call1 = make_incoming_call_summary(call1_id, chat_id, server.peer.id, server.me.id, true);
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(call1),
    });
    wait_until(Duration::from_secs(5), || {
        runtime
            .snapshot()
            .incoming_call
            .as_ref()
            .is_some_and(|inc| inc.call_id == call1_id)
    })
    .await;

    let snap1 = runtime.snapshot();
    let inc1 = snap1.incoming_call.as_ref().expect("incoming call 1");
    assert_eq!(inc1.chat_id, chat_id);
    assert_eq!(inc1.caller_id, server.peer.id);
    assert_eq!(inc1.caller_name, "Bob");
    assert!(inc1.with_video);

    // 2. Caller hangs up before user answers -> server sends CallEnded -> incoming_call clears.
    server.push_ws(ServerWsFrame::CallEnded {
        call_id: call1_id,
        chat_id,
        end_reason: Some("caller_canceled".to_string()),
    });
    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().incoming_call.is_none()
    })
    .await;
    assert!(runtime.snapshot().active_call.is_none());
    assert!(media.snapshot().active_room.is_none());

    // 3. Second incoming call -> user declines -> HTTP POST /api/v1/calls/{id}/decline + cleared.
    let call2_id = Uuid::new_v4();
    let call2 = make_incoming_call_summary(call2_id, chat_id, server.peer.id, server.me.id, false);
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(call2),
    });
    wait_until(Duration::from_secs(5), || {
        runtime
            .snapshot()
            .incoming_call
            .as_ref()
            .is_some_and(|inc| inc.call_id == call2_id)
    })
    .await;

    runtime.send_command(CoreCommand::DeclineCall { call_id: call2_id });
    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().incoming_call.is_none() && server.declined_calls().contains(&call2_id)
    })
    .await;

    assert_eq!(server.declined_calls(), vec![call2_id]);
    assert!(runtime.snapshot().incoming_call.is_none());
    assert!(runtime.snapshot().active_call.is_none());
    assert!(media.snapshot().active_room.is_none());
}

#[tokio::test]
async fn gif_search_stale_response_does_not_overwrite_newer_query() {
    let (runtime, server, _media) = spawn_harness().await;

    // 1. Issue "cats" search (server blocks it on Notify) and wait until it hits the server.
    runtime.send_command(CoreCommand::SearchGifs {
        query: "cats".to_string(),
    });
    wait_until(Duration::from_secs(5), || {
        server.cats_started.load(Ordering::SeqCst)
    })
    .await;

    // 2. Immediately issue "dogs" search (server responds right away).
    runtime.send_command(CoreCommand::SearchGifs {
        query: "dogs".to_string(),
    });
    wait_until(Duration::from_secs(5), || {
        let s = runtime.snapshot();
        !s.gif_loading
            && s.gif_query == "dogs"
            && s.gif_items.len() == 1
            && s.gif_items[0].id == "gif-dogs-1"
    })
    .await;

    // 3. Release the delayed "cats" response and wait for server + a follow-up picker roundtrip.
    server.release_cats.notify_one();
    wait_until(Duration::from_secs(5), || {
        server.cats_finished.load(Ordering::SeqCst) >= 1
    })
    .await;

    runtime.send_command(CoreCommand::LoadGifCategories);
    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().gif_categories_loaded
    })
    .await;

    // 4. Stale "cats" response must NOT overwrite the newer "dogs" results.
    let snap = runtime.snapshot();
    assert!(!snap.gif_loading);
    assert_eq!(snap.gif_query, "dogs");
    assert_eq!(snap.gif_active_query, "dogs");
    assert!(snap.gif_error.is_none());
    assert_eq!(snap.gif_items.len(), 1);
    assert_eq!(snap.gif_items[0].id, "gif-dogs-1");
}

#[tokio::test]
async fn gif_search_upstream_502_and_invalid_json_set_error_and_recover() {
    let (runtime, server, _media) = spawn_harness().await;

    // 1. Upstream returns 502 Bad Gateway -> error is surfaced, empty list, no panic.
    server.set_gif_search_mode(GifSearchMode::BadGateway);
    runtime.send_command(CoreCommand::SearchGifs {
        query: "broken502".to_string(),
    });
    wait_until(Duration::from_secs(5), || {
        let s = runtime.snapshot();
        !s.gif_loading && s.gif_query == "broken502" && s.gif_error.is_some()
    })
    .await;

    let snap_502 = runtime.snapshot();
    assert!(snap_502.gif_items.is_empty());
    assert!(
        snap_502
            .gif_error
            .as_deref()
            .is_some_and(|msg| !msg.is_empty())
    );
    assert_eq!(snap_502.auth_phase, AuthPhase::Authenticated);

    // 2. Upstream returns 200 OK with invalid JSON -> error is surfaced, empty list, no panic.
    server.set_gif_search_mode(GifSearchMode::InvalidJson);
    runtime.send_command(CoreCommand::SearchGifs {
        query: "badjson".to_string(),
    });
    wait_until(Duration::from_secs(5), || {
        let s = runtime.snapshot();
        !s.gif_loading && s.gif_query == "badjson" && s.gif_error.is_some()
    })
    .await;

    let snap_json = runtime.snapshot();
    assert!(snap_json.gif_items.is_empty());
    assert!(
        snap_json
            .gif_error
            .as_deref()
            .is_some_and(|msg| !msg.is_empty())
    );
    assert_eq!(snap_json.auth_phase, AuthPhase::Authenticated);

    // 3. Upstream recovers -> next search clears error and populates results.
    server.set_gif_search_mode(GifSearchMode::Ok);
    runtime.send_command(CoreCommand::SearchGifs {
        query: "recovered".to_string(),
    });
    wait_until(Duration::from_secs(5), || {
        let s = runtime.snapshot();
        !s.gif_loading
            && s.gif_query == "recovered"
            && s.gif_error.is_none()
            && s.gif_items.len() == 1
    })
    .await;

    let snap_ok = runtime.snapshot();
    assert!(snap_ok.gif_configured);
    assert!(snap_ok.gif_error.is_none());
    assert_eq!(snap_ok.gif_items[0].id, "gif-recovered-1");
}
