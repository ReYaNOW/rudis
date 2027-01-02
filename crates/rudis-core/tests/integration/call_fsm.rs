use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime, CoreRuntimeConfig,
    CountingUiWaker, DEFAULT_RINGING_TIMEOUT, InMemorySecretStore, InMemoryStorage, MediaEvent,
    MockMediaEngine, NotificationSink, SESSION_SECRET_KEY, SecretStore, VoiceMode,
    WsConnectionState,
};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto,
    CallParticipantState, CallStatus, CallSummaryDto, CallTokenResponse, ChatDto, ChatKind,
    ChatMemberDto, ChatMemberRole, ChatSyncSummary, ClientWsFrame, ErrorCode, MessageDto,
    MessagesPageResponse, MuteChatRequest, ServerWsFrame, StartCallRequest, StartCallResponse,
    UpdateCallStateRequest, UserDto, UserKind, UserSummaryDto, WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Recording NotificationSink
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RecordingNotificationSink {
    messages: Mutex<Vec<(Uuid, String, String)>>,
    ringtone_starts: Mutex<Vec<(Uuid, String)>>,
    ringtone_stops: AtomicUsize,
    message_sounds: AtomicUsize,
    badges: Mutex<Vec<u32>>,
}

impl RecordingNotificationSink {
    fn new() -> Self {
        Self::default()
    }

    fn message_count(&self) -> usize {
        self.messages.lock().unwrap().len()
    }

    fn sound_count(&self) -> usize {
        self.message_sounds.load(Ordering::SeqCst)
    }

    fn ringtone_start_count(&self) -> usize {
        self.ringtone_starts.lock().unwrap().len()
    }

    fn ringtone_stop_count(&self) -> usize {
        self.ringtone_stops.load(Ordering::SeqCst)
    }

    fn last_badge(&self) -> Option<u32> {
        self.badges.lock().unwrap().last().copied()
    }
}

impl NotificationSink for RecordingNotificationSink {
    fn notify_message(&self, chat_id: Uuid, title: &str, body: &str) {
        self.messages
            .lock()
            .unwrap()
            .push((chat_id, title.to_string(), body.to_string()));
    }

    fn start_ringtone(&self, call_id: Uuid, caller_name: &str) {
        self.ringtone_starts
            .lock()
            .unwrap()
            .push((call_id, caller_name.to_string()));
    }

    fn stop_ringtone(&self) {
        self.ringtone_stops.fetch_add(1, Ordering::SeqCst);
    }

    fn play_message_sound(&self) {
        self.message_sounds.fetch_add(1, Ordering::SeqCst);
    }

    fn set_unread_badge(&self, count: u32) {
        self.badges.lock().unwrap().push(count);
    }
}

// ---------------------------------------------------------------------------
// Local Mock HTTP + WS Server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum TokenEndpointMode {
    Ok { expires_in_secs: u64 },
    LivekitUnavailable,
    CallNotActive,
}

struct MockServerState {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chats: Mutex<Vec<ChatDto>>,
    calls: Mutex<Vec<CallDto>>,
    hello_active_calls: Mutex<Vec<CallSummaryDto>>,
    glare_call_id: Mutex<Option<Uuid>>,
    token_mode: Mutex<TokenEndpointMode>,
    token_counter: AtomicU32,
    ws_ticket_count: AtomicUsize,
    request_log: Mutex<Vec<String>>,
    call_state_updates: Mutex<Vec<(Uuid, UpdateCallStateRequest)>>,
    ws_tx: broadcast::Sender<ServerWsFrame>,
    accept_ws_tickets: AtomicBool,
}

impl MockServerState {
    fn new(me: UserDto, peer: UserDto, session_id: Uuid, chats: Vec<ChatDto>) -> Arc<Self> {
        let (ws_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            me,
            peer,
            session_id,
            chats: Mutex::new(chats),
            calls: Mutex::new(Vec::new()),
            hello_active_calls: Mutex::new(Vec::new()),
            glare_call_id: Mutex::new(None),
            token_mode: Mutex::new(TokenEndpointMode::Ok {
                expires_in_secs: 600,
            }),
            token_counter: AtomicU32::new(0),
            ws_ticket_count: AtomicUsize::new(0),
            request_log: Mutex::new(Vec::new()),
            call_state_updates: Mutex::new(Vec::new()),
            ws_tx,
            accept_ws_tickets: AtomicBool::new(true),
        })
    }

    fn push_ws(&self, frame: ServerWsFrame) {
        let _ = self.ws_tx.send(frame);
    }

    fn record_req(&self, entry: impl Into<String>) {
        self.request_log.lock().unwrap().push(entry.into());
    }

    fn requests(&self) -> Vec<String> {
        self.request_log.lock().unwrap().clone()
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

fn make_chat(
    id: Uuid,
    kind: ChatKind,
    title: Option<&str>,
    me: &UserDto,
    peer: &UserDto,
) -> ChatDto {
    ChatDto {
        id,
        kind,
        title: title.map(ToString::to_string),
        members: vec![
            ChatMemberDto {
                user_id: me.id,
                username: me.username.clone(),
                display_name: me.display_name.clone(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: Utc::now(),
                last_seen_at: None,
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: peer.id,
                username: peer.username.clone(),
                display_name: peer.display_name.clone(),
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

fn make_call_dto(
    id: Uuid,
    chat_id: Uuid,
    kind: CallKind,
    status: CallStatus,
    started_by: Uuid,
    peer_id: Uuid,
) -> CallDto {
    CallDto {
        id,
        chat_id,
        kind,
        status,
        livekit_room: format!("room-{id}"),
        started_by,
        started_at: Utc::now(),
        activated_at: (status == CallStatus::Active).then(Utc::now),
        ended_at: None,
        end_reason: None,
        participants: vec![
            CallParticipantDto {
                user_id: started_by,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: Some(Utc::now()),
            },
            CallParticipantDto {
                user_id: peer_id,
                state: if status == CallStatus::Active {
                    CallParticipantState::Joined
                } else {
                    CallParticipantState::Ringing
                },
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: (status == CallStatus::Active).then(Utc::now),
            },
        ],
    }
}

fn call_summary_from(dto: &CallDto) -> CallSummaryDto {
    CallSummaryDto {
        id: dto.id,
        chat_id: dto.chat_id,
        kind: dto.kind,
        status: dto.status,
        started_by: dto.started_by,
        started_at: dto.started_at,
        participants: dto.participants.clone(),
    }
}

async fn spawn_mock_server(state: Arc<MockServerState>) -> String {
    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/auth/logout", post(handle_logout))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(handle_messages))
        .route("/api/v1/chats/{chat_id}/mute", patch(handle_mute))
        .route("/api/v1/chats/{chat_id}/calls", post(handle_start_call))
        .route("/api/v1/calls/{call_id}/accept", post(handle_accept_call))
        .route("/api/v1/calls/{call_id}/decline", post(handle_decline_call))
        .route("/api/v1/calls/{call_id}/join", post(handle_join_call))
        .route("/api/v1/calls/{call_id}/leave", post(handle_leave_call))
        .route("/api/v1/calls/{call_id}/token", post(handle_call_token))
        .route("/api/v1/calls/{call_id}/state", post(handle_call_state))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_login(State(st): State<Arc<MockServerState>>) -> impl IntoResponse {
    let resp = AuthResponse {
        user: st.me.clone(),
        tokens: AuthTokensDto {
            access_token: "access-1".to_string(),
            refresh_token: "refresh-1".to_string(),
            expires_in_secs: 900,
            session_id: st.session_id,
        },
    };
    (StatusCode::OK, Json(resp))
}

async fn handle_logout(State(st): State<Arc<MockServerState>>) -> impl IntoResponse {
    st.record_req("POST /auth/logout");
    StatusCode::NO_CONTENT
}

async fn handle_ws_ticket(State(st): State<Arc<MockServerState>>) -> impl IntoResponse {
    st.ws_ticket_count.fetch_add(1, Ordering::SeqCst);
    if !st.accept_ws_tickets.load(Ordering::SeqCst) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ApiError::new(ErrorCode::SessionRevoked, "revoked")),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(WsTicketResponse {
            ticket: "ticket-1".to_string(),
            expires_in_secs: 30,
        }),
    )
        .into_response()
}

async fn handle_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<MockServerState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| drive_ws(socket, st))
}

async fn drive_ws(mut socket: WebSocket, st: Arc<MockServerState>) {
    // Wait for Hello
    while let Some(Ok(msg)) = socket.recv().await {
        if let AxumWsMessage::Text(txt) = msg
            && let Ok(ClientWsFrame::Hello { .. }) = serde_json::from_str::<ClientWsFrame>(&txt)
        {
            let chats: Vec<ChatSyncSummary> = st
                .chats
                .lock()
                .unwrap()
                .iter()
                .map(|c| ChatSyncSummary {
                    chat_id: c.id,
                    last_event_seq: c.last_event_seq,
                    last_msg_seq: c.last_msg_seq,
                    unread_count: c.unread_count,
                    resync_required: false,
                })
                .collect();
            let active_calls = st.hello_active_calls.lock().unwrap().clone();
            let ack = ServerWsFrame::HelloAck {
                chats,
                online_user_ids: vec![st.me.id, st.peer.id],
                active_calls,
                negotiated_capabilities: Vec::new(),
            };
            let _ = socket
                .send(AxumWsMessage::Text(
                    serde_json::to_string(&ack).unwrap().into(),
                ))
                .await;
            break;
        }
    }

    let mut rx = st.ws_tx.subscribe();
    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(frame) => {
                        let json = serde_json::to_string(&frame).unwrap();
                        if socket.send(AxumWsMessage::Text(json.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(AxumWsMessage::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn handle_users(State(st): State<Arc<MockServerState>>) -> impl IntoResponse {
    let users = vec![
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
    ];
    (StatusCode::OK, Json(users))
}

async fn handle_chats(State(st): State<Arc<MockServerState>>) -> impl IntoResponse {
    let chats = st.chats.lock().unwrap().clone();
    (StatusCode::OK, Json(chats))
}

async fn handle_messages() -> impl IntoResponse {
    let page = MessagesPageResponse {
        messages: Vec::new(),
        has_more_before: false,
        has_more_after: false,
    };
    (StatusCode::OK, Json(page))
}

async fn handle_mute(
    State(st): State<Arc<MockServerState>>,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<MuteChatRequest>,
) -> impl IntoResponse {
    st.record_req(format!("PATCH /chats/{chat_id}/mute"));
    let mut chats = st.chats.lock().unwrap();
    if let Some(chat) = chats.iter_mut().find(|c| c.id == chat_id) {
        chat.muted_until = req.muted_until;
    }
    StatusCode::NO_CONTENT
}

async fn handle_start_call(
    State(st): State<Arc<MockServerState>>,
    Path(chat_id): Path<Uuid>,
    Json(_req): Json<StartCallRequest>,
) -> impl IntoResponse {
    st.record_req(format!("POST /chats/{chat_id}/calls"));
    if let Some(existing_id) = *st.glare_call_id.lock().unwrap() {
        return (
            StatusCode::CONFLICT,
            Json(ApiError::call_already_exists(
                "DM call already exists",
                existing_id,
            )),
        )
            .into_response();
    }
    let kind = st
        .chats
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.id == chat_id)
        .map_or(CallKind::Dm, |c| match c.kind {
            ChatKind::Dm => CallKind::Dm,
            ChatKind::Group => CallKind::Group,
        });
    let status = if kind == CallKind::Group {
        CallStatus::Active
    } else {
        CallStatus::Ringing
    };
    let dto = make_call_dto(Uuid::new_v4(), chat_id, kind, status, st.me.id, st.peer.id);
    st.calls.lock().unwrap().push(dto.clone());
    (
        StatusCode::OK,
        Json(StartCallResponse {
            call: dto,
            livekit_url: "wss://lk.test".to_string(),
            token: "lk-jwt-start".to_string(),
            expires_in_secs: 600,
        }),
    )
        .into_response()
}

async fn handle_accept_call(
    State(st): State<Arc<MockServerState>>,
    Path(call_id): Path<Uuid>,
    Json(_req): Json<StartCallRequest>,
) -> impl IntoResponse {
    st.record_req(format!("POST /calls/{call_id}/accept"));
    let mut calls = st.calls.lock().unwrap();
    let Some(call) = calls.iter_mut().find(|c| c.id == call_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(ErrorCode::NotFound, "call not found")),
        )
            .into_response();
    };
    call.status = CallStatus::Active;
    let dto = call.clone();
    (
        StatusCode::OK,
        Json(StartCallResponse {
            call: dto,
            livekit_url: "wss://lk.test".to_string(),
            token: format!("lk-jwt-accept-{call_id}"),
            expires_in_secs: 600,
        }),
    )
        .into_response()
}

async fn handle_decline_call(
    State(st): State<Arc<MockServerState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    st.record_req(format!("POST /calls/{call_id}/decline"));
    let calls = st.calls.lock().unwrap();
    if !calls.iter().any(|c| c.id == call_id) {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(ErrorCode::NotFound, "call not found")),
        )
            .into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_join_call(
    State(st): State<Arc<MockServerState>>,
    Path(call_id): Path<Uuid>,
    Json(_req): Json<StartCallRequest>,
) -> impl IntoResponse {
    st.record_req(format!("POST /calls/{call_id}/join"));
    let calls = st.calls.lock().unwrap();
    let Some(call) = calls.iter().find(|c| c.id == call_id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(ErrorCode::NotFound, "call not found")),
        )
            .into_response();
    };
    (
        StatusCode::OK,
        Json(StartCallResponse {
            call,
            livekit_url: "wss://lk.test".to_string(),
            token: format!("lk-jwt-join-{call_id}"),
            expires_in_secs: 600,
        }),
    )
        .into_response()
}

async fn handle_leave_call(
    State(st): State<Arc<MockServerState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    st.record_req(format!("POST /calls/{call_id}/leave"));
    StatusCode::NO_CONTENT
}

async fn handle_call_token(
    State(st): State<Arc<MockServerState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    st.record_req(format!("POST /calls/{call_id}/token"));
    let mode = st.token_mode.lock().unwrap().clone();
    match mode {
        TokenEndpointMode::Ok { expires_in_secs } => {
            let n = st.token_counter.fetch_add(1, Ordering::SeqCst) + 1;
            (
                StatusCode::OK,
                Json(CallTokenResponse {
                    call_id,
                    livekit_url: "wss://lk.test".to_string(),
                    token: format!("lk-jwt-refreshed-{n}"),
                    expires_in_secs,
                }),
            )
                .into_response()
        }
        TokenEndpointMode::LivekitUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError::new(
                ErrorCode::LivekitUnavailable,
                "livekit unavailable",
            )),
        )
            .into_response(),
        TokenEndpointMode::CallNotActive => (
            StatusCode::CONFLICT,
            Json(ApiError::new(ErrorCode::CallNotActive, "call ended")),
        )
            .into_response(),
    }
}

async fn handle_call_state(
    State(st): State<Arc<MockServerState>>,
    Path(call_id): Path<Uuid>,
    Json(req): Json<UpdateCallStateRequest>,
) -> impl IntoResponse {
    st.record_req(format!("POST /calls/{call_id}/state"));
    st.call_state_updates.lock().unwrap().push((call_id, req));
    StatusCode::NO_CONTENT
}

fn fast_backoff() -> BackoffPolicy {
    BackoffPolicy {
        base_ms: 20,
        max_ms: 50,
        jitter_ratio: 0.0,
    }
}

fn make_group_call(chat_id: Uuid, started_by: Uuid, peer_id: Uuid) -> CallDto {
    make_call_dto(
        Uuid::new_v4(),
        chat_id,
        CallKind::Group,
        CallStatus::Active,
        started_by,
        peer_id,
    )
}

fn make_dm_ring(chat_id: Uuid, caller_id: Uuid, callee_id: Uuid) -> CallDto {
    make_call_dto(
        Uuid::new_v4(),
        chat_id,
        CallKind::Dm,
        CallStatus::Ringing,
        caller_id,
        callee_id,
    )
}

fn make_msg_frame(chat_id: Uuid, sender_id: Uuid, seq: i64, body: &str) -> ServerWsFrame {
    ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: seq,
        message: Box::new(MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: body.to_string(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: None,
        }),
    }
}

async fn wait_for<F>(runtime: &CoreRuntime, timeout: Duration, mut pred: F)
where
    F: FnMut(&rudis_core::AppStateSnapshot) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut rx = runtime.subscribe_snapshots();
    loop {
        if pred(&rx.borrow()) {
            return;
        }
        let now = tokio::time::Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for expected snapshot state"
        );
        let _ = tokio::time::timeout(deadline - now, rx.changed()).await;
    }
}

async fn login_and_connect(runtime: &CoreRuntime, server_url: &str) {
    assert!(runtime.send_command(CoreCommand::Login {
        server_url: server_url.to_string(),
        username: "alice".to_string(),
        password: "secret".to_string(),
    }));
    wait_for(runtime, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
    })
    .await;
}

// ---------------------------------------------------------------------------
// 7 Required Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dm_incoming_accept_decline_glare_and_45s_timeout() {
    assert_eq!(DEFAULT_RINGING_TIMEOUT, Duration::from_secs(45));

    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let dm_chat_id = Uuid::new_v4();
    let dm_chat = make_chat(dm_chat_id, ChatKind::Dm, None, &me, &peer);

    let server = MockServerState::new(me.clone(), peer.clone(), Uuid::new_v4(), vec![dm_chat]);
    let base_url = spawn_mock_server(Arc::clone(&server)).await;

    let media = Arc::new(MockMediaEngine::new());
    let notif = Arc::new(RecordingNotificationSink::new());
    let waker = Arc::new(CountingUiWaker::new());
    let config = CoreRuntimeConfig {
        call_fsm: CallFsmConfig {
            ringing_timeout: Duration::from_millis(120),
            token_refresh_override: None,
        },
        ws_backoff: fast_backoff(),
        ..Default::default()
    };
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        notif.clone(),
        waker,
        config,
    )
    .unwrap();
    login_and_connect(&runtime, &base_url).await;

    // 1. Incoming DM call -> decline stops ringtone and clears overlay
    let call_decline = make_dm_ring(dm_chat_id, peer.id, me.id);
    server.calls.lock().unwrap().push(call_decline.clone());
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(call_summary_from(&call_decline)),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|c| c.call_id == call_decline.id)
    })
    .await;
    assert_eq!(notif.ringtone_start_count(), 1);

    runtime.send_command(CoreCommand::DeclineCall {
        call_id: call_decline.id,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call.is_none()
    })
    .await;
    assert_eq!(notif.ringtone_stop_count(), 1);

    // 2. Incoming DM call -> ringing timeout stops ringtone and clears overlay
    let call_timeout = make_dm_ring(dm_chat_id, peer.id, me.id);
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(call_summary_from(&call_timeout)),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|c| c.call_id == call_timeout.id)
    })
    .await;
    assert_eq!(notif.ringtone_start_count(), 2);

    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call.is_none()
    })
    .await;
    assert_eq!(notif.ringtone_stop_count(), 2);

    // 3. Negative case: invalid/non-existent call_id on AcceptCall sets status_banner cleanly
    let unknown_call_id = Uuid::new_v4();
    runtime.send_command(CoreCommand::AcceptCall {
        call_id: unknown_call_id,
        with_video: false,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.status_banner
            .as_deref()
            .is_some_and(|b| b.contains("Failed to accept call"))
    })
    .await;
    assert!(runtime.snapshot().active_call.is_none());

    // 4. Incoming DM call -> accept joins media room and sets active_call
    let call_accept = make_dm_ring(dm_chat_id, peer.id, me.id);
    server.calls.lock().unwrap().push(call_accept.clone());
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(call_summary_from(&call_accept)),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|c| c.call_id == call_accept.id)
    })
    .await;

    runtime.send_command(CoreCommand::AcceptCall {
        call_id: call_accept.id,
        with_video: true,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|a| a.call_id == call_accept.id && a.connected)
    })
    .await;
    assert!(runtime.snapshot().incoming_call.is_none());
    assert!(media.snapshot().active_room.is_some());

    runtime.send_command(CoreCommand::LeaveCall);
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_none()
    })
    .await;

    // 5. DM glare (409 CALL_ALREADY_EXISTS with active_call_id) -> auto-accepts opposing call
    let glare_call = make_dm_ring(dm_chat_id, peer.id, me.id);
    server.calls.lock().unwrap().push(glare_call.clone());
    *server.glare_call_id.lock().unwrap() = Some(glare_call.id);

    runtime.send_command(CoreCommand::StartCall {
        chat_id: dm_chat_id,
        with_video: false,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|a| a.call_id == glare_call.id && a.status == CallStatus::Active)
    })
    .await;
    let reqs = server.requests();
    assert!(
        reqs.iter()
            .any(|r| r == &format!("POST /calls/{}/accept", glare_call.id))
    );
}

#[tokio::test]
async fn multidevice_accept_stops_ringtone_on_other_session() {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let my_session_id = Uuid::new_v4();
    let other_session_id = Uuid::new_v4();
    let dm_chat_id = Uuid::new_v4();
    let dm_chat = make_chat(dm_chat_id, ChatKind::Dm, None, &me, &peer);

    let server = MockServerState::new(me.clone(), peer.clone(), my_session_id, vec![dm_chat]);
    let base_url = spawn_mock_server(Arc::clone(&server)).await;

    let media = Arc::new(MockMediaEngine::new());
    let notif = Arc::new(RecordingNotificationSink::new());
    let runtime = CoreRuntime::new(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media,
        notif.clone(),
        Arc::new(CountingUiWaker::new()),
    )
    .unwrap();
    login_and_connect(&runtime, &base_url).await;

    let call = make_dm_ring(dm_chat_id, peer.id, me.id);
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(call_summary_from(&call)),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|c| c.call_id == call.id)
    })
    .await;
    assert_eq!(notif.ringtone_start_count(), 1);
    assert_eq!(notif.ringtone_stop_count(), 0);

    // Another device of the same user accepts the call
    let mut updated = call_summary_from(&call);
    updated.status = CallStatus::Active;
    server.push_ws(ServerWsFrame::CallUpdated {
        call: Box::new(updated),
        accepted_session_id: Some(other_session_id),
    });

    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call.is_none()
    })
    .await;
    assert_eq!(notif.ringtone_stop_count(), 1);

    // Also verify CallEnded stops ringtone on a subsequent incoming call
    let call2 = make_dm_ring(dm_chat_id, peer.id, me.id);
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(call_summary_from(&call2)),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|c| c.call_id == call2.id)
    })
    .await;
    assert_eq!(notif.ringtone_start_count(), 2);

    server.push_ws(ServerWsFrame::CallEnded {
        call_id: call2.id,
        chat_id: dm_chat_id,
        end_reason: Some("caller_cancelled".to_string()),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.incoming_call.is_none()
    })
    .await;
    assert_eq!(notif.ringtone_stop_count(), 2);
}

#[tokio::test]
async fn group_call_banner_join_leave_and_token_refresh() {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let group_chat_id = Uuid::new_v4();
    let group_chat = make_chat(group_chat_id, ChatKind::Group, Some("Squad"), &me, &peer);
    let group_call = make_group_call(group_chat_id, peer.id, me.id);

    let server = MockServerState::new(me.clone(), peer.clone(), Uuid::new_v4(), vec![group_chat]);
    server.calls.lock().unwrap().push(group_call.clone());
    server
        .hello_active_calls
        .lock()
        .unwrap()
        .push(call_summary_from(&group_call));
    let base_url = spawn_mock_server(Arc::clone(&server)).await;

    let media = Arc::new(MockMediaEngine::new());
    let config = CoreRuntimeConfig {
        call_fsm: CallFsmConfig {
            ringing_timeout: DEFAULT_RINGING_TIMEOUT,
            token_refresh_override: Some(Duration::from_millis(80)),
        },
        ..Default::default()
    };
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(RecordingNotificationSink::new()),
        Arc::new(CountingUiWaker::new()),
        config,
    )
    .unwrap();
    login_and_connect(&runtime, &base_url).await;

    // Group call banner appears from HelloAck.active_calls without auto-joining
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_calls_by_chat.contains_key(&group_chat_id)
    })
    .await;
    assert!(runtime.snapshot().active_call.is_none());

    // Join the group call
    runtime.send_command(CoreCommand::JoinCall {
        call_id: group_call.id,
        with_video: false,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|a| a.call_id == group_call.id && a.connected)
    })
    .await;

    // Wait for periodic JWT refresh
    let refresh_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if !media.snapshot().refreshed_tokens.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < refresh_deadline,
            "expected periodic POST /calls/{{id}}/token -> refresh_token"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // MediaEvent::Disconnected (non-local) triggers immediate token refresh
    let count_before_disconnect = media.snapshot().refreshed_tokens.len();
    media.emit_event(MediaEvent::Disconnected {
        reason: "network_drop".to_string(),
    });
    let disconnect_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if media.snapshot().refreshed_tokens.len() > count_before_disconnect {
            break;
        }
        assert!(
            tokio::time::Instant::now() < disconnect_deadline,
            "expected token refresh on MediaEvent::Disconnected"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Negative case 1: POST /calls/{id}/token returns 503 LIVEKIT_UNAVAILABLE
    *server.token_mode.lock().unwrap() = TokenEndpointMode::LivekitUnavailable;
    media.emit_event(MediaEvent::Disconnected {
        reason: "retry_check".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.livekit_degraded
            && s.status_banner
                .as_deref()
                .is_some_and(|b| b.contains("Call token refresh failed"))
    })
    .await;

    // Negative case 2: POST /calls/{id}/token returns 409 CALL_NOT_ACTIVE -> leaves room cleanly
    *server.token_mode.lock().unwrap() = TokenEndpointMode::CallNotActive;
    media.emit_event(MediaEvent::Disconnected {
        reason: "gone_check".to_string(),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_none()
    })
    .await;
    assert!(media.snapshot().active_room.is_none());

    // Re-join and explicitly leave; verify no further token refreshes when idle
    *server.token_mode.lock().unwrap() = TokenEndpointMode::Ok {
        expires_in_secs: 600,
    };
    runtime.send_command(CoreCommand::JoinCall {
        call_id: group_call.id,
        with_video: false,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_some()
    })
    .await;
    runtime.send_command(CoreCommand::LeaveCall);
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_none()
    })
    .await;
    let count_after_leave = server.token_counter.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        server.token_counter.load(Ordering::SeqCst),
        count_after_leave,
        "token refresh timer must be disarmed after leaving call"
    );
}

#[tokio::test]
async fn switching_calls_leaves_previous_first() {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let chat_x = Uuid::new_v4();
    let chat_y = Uuid::new_v4();
    let call_x = make_group_call(chat_x, peer.id, me.id);
    let call_y = make_group_call(chat_y, peer.id, me.id);

    let server = MockServerState::new(
        me.clone(),
        peer.clone(),
        Uuid::new_v4(),
        vec![
            make_chat(chat_x, ChatKind::Group, Some("Room X"), &me, &peer),
            make_chat(chat_y, ChatKind::Group, Some("Room Y"), &me, &peer),
        ],
    );
    server.calls.lock().unwrap().push(call_x.clone());
    server.calls.lock().unwrap().push(call_y.clone());
    let base_url = spawn_mock_server(Arc::clone(&server)).await;

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::new(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(RecordingNotificationSink::new()),
        Arc::new(CountingUiWaker::new()),
    )
    .unwrap();
    login_and_connect(&runtime, &base_url).await;

    runtime.send_command(CoreCommand::JoinCall {
        call_id: call_x.id,
        with_video: false,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|a| a.call_id == call_x.id)
    })
    .await;

    // Switch directly to call Y without manual LeaveCall
    runtime.send_command(CoreCommand::JoinCall {
        call_id: call_y.id,
        with_video: true,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|a| a.call_id == call_y.id)
    })
    .await;

    let reqs = server.requests();
    let leave_x_pos = reqs
        .iter()
        .position(|r| r == &format!("POST /calls/{}/leave", call_x.id))
        .expect("expected leave for previous call X");
    let join_y_pos = reqs
        .iter()
        .position(|r| r == &format!("POST /calls/{}/join", call_y.id))
        .expect("expected join for new call Y");
    assert!(
        leave_x_pos < join_y_pos,
        "leave(X) must execute before join(Y); reqs={reqs:?}"
    );
    assert_eq!(media.snapshot().leave_count, 1);
}

#[tokio::test]
async fn mute_deafen_vad_ptt_and_peer_volume_clamp() {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let chat_id = Uuid::new_v4();
    let call = make_group_call(chat_id, peer.id, me.id);

    let server = MockServerState::new(
        me.clone(),
        peer.clone(),
        Uuid::new_v4(),
        vec![make_chat(
            chat_id,
            ChatKind::Group,
            Some("Voice"),
            &me,
            &peer,
        )],
    );
    server.calls.lock().unwrap().push(call.clone());
    let base_url = spawn_mock_server(Arc::clone(&server)).await;

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::new(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(RecordingNotificationSink::new()),
        Arc::new(CountingUiWaker::new()),
    )
    .unwrap();
    login_and_connect(&runtime, &base_url).await;

    runtime.send_command(CoreCommand::JoinCall {
        call_id: call.id,
        with_video: false,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_some()
    })
    .await;

    // Mute & deafen
    runtime.send_command(CoreCommand::SetMuted(true));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.as_ref().is_some_and(|a| a.muted)
    })
    .await;
    assert!(media.snapshot().muted);

    runtime.send_command(CoreCommand::SetDeafened(true));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|a| a.deafened && a.muted)
    })
    .await;
    assert!(media.snapshot().deafened);
    assert!(media.snapshot().muted);

    runtime.send_command(CoreCommand::SetMuted(false));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|a| !a.muted && !a.deafened)
    })
    .await;

    // VAD threshold & VoiceMode sync
    runtime.send_command(CoreCommand::SetVoiceMode(VoiceMode::Vad {
        threshold_db: -35.0,
    }));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.settings.voice_mode
            == VoiceMode::Vad {
                threshold_db: -35.0,
            }
            && (s.settings.vad_threshold - (-35.0)).abs() < f32::EPSILON
    })
    .await;
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::Vad {
            threshold_db: -35.0
        }
    );

    runtime.send_command(CoreCommand::SetVadThreshold(-50.0));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.settings.voice_mode
            == VoiceMode::Vad {
                threshold_db: -50.0,
            }
            && (s.settings.vad_threshold - (-50.0)).abs() < f32::EPSILON
    })
    .await;

    // PTT active/inactive (SetPttActive is a no-op while in VAD mode, so switch to PTT first)
    runtime.send_command(CoreCommand::SetVoiceMode(VoiceMode::PushToTalk {
        active: false,
    }));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.settings.voice_mode == VoiceMode::PushToTalk { active: false }
    })
    .await;

    runtime.send_command(CoreCommand::SetPttActive(true));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.settings.voice_mode == VoiceMode::PushToTalk { active: true }
    })
    .await;
    assert_eq!(
        media.snapshot().voice_mode,
        VoiceMode::PushToTalk { active: true }
    );

    runtime.send_command(CoreCommand::SetPttActive(false));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.settings.voice_mode == VoiceMode::PushToTalk { active: false }
    })
    .await;

    // Per-peer volume clamping including negative, > 2.0, NaN, infinities
    let cases = [
        (-1.0_f32, 0.0_f32),
        (5.0_f32, 2.0_f32),
        (f32::NAN, 1.0_f32),
        (f32::NEG_INFINITY, 0.0_f32),
        (f32::INFINITY, 2.0_f32),
        (1.35_f32, 1.35_f32),
    ];
    for (input, expected) in cases {
        runtime.send_command(CoreCommand::SetPeerVolume {
            user_id: peer.id,
            gain: input,
        });
        wait_for(&runtime, Duration::from_secs(3), |s| {
            s.settings
                .peer_volumes
                .get(&peer.id)
                .is_some_and(|&v| (v - expected).abs() < 1e-6)
        })
        .await;
        assert!(
            (media.snapshot().peer_volumes[&peer.id] - expected).abs() < 1e-6,
            "input={input} expected={expected}"
        );
    }
    let call_state_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if !server.call_state_updates.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < call_state_deadline,
            "expected CallStateSyncWorker to deliver at least one UpdateCallState request"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn notifications_respect_muted_until_and_session_revoked_resets_state() {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let session_id = Uuid::new_v4();
    let chat_active = Uuid::new_v4();
    let chat_bg = Uuid::new_v4();
    let group_call = make_group_call(chat_active, peer.id, me.id);

    let server = MockServerState::new(
        me.clone(),
        peer.clone(),
        session_id,
        vec![
            make_chat(chat_active, ChatKind::Group, Some("Active"), &me, &peer),
            make_chat(chat_bg, ChatKind::Group, Some("Background"), &me, &peer),
        ],
    );
    server.calls.lock().unwrap().push(group_call.clone());
    let base_url = spawn_mock_server(Arc::clone(&server)).await;

    let secret_store = Arc::new(InMemorySecretStore::new());
    let media = Arc::new(MockMediaEngine::new());
    let notif = Arc::new(RecordingNotificationSink::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secret_store.clone(),
        media.clone(),
        notif.clone(),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            ..Default::default()
        },
    )
    .unwrap();
    login_and_connect(&runtime, &base_url).await;

    // Select chat_active while window is focused
    runtime.send_command(CoreCommand::SetWindowFocused(true));
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(chat_active),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.selected_chat_id == Some(chat_active)
    })
    .await;

    // 1. Peer message in active focused chat -> no notification, no sound
    server.push_ws(make_msg_frame(chat_active, peer.id, 1, "focused chat msg"));
    wait_for(&runtime, Duration::from_secs(3), |s| s.messages.len() == 1).await;
    assert_eq!(notif.message_count(), 0);
    assert_eq!(notif.sound_count(), 0);

    // 2. Own message in background chat -> no notification, no sound
    server.push_ws(make_msg_frame(chat_bg, me.id, 1, "my own msg"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(notif.message_count(), 0);
    assert_eq!(notif.sound_count(), 0);

    // 3. Peer message in unmuted background chat -> notifies, plays sound, increments badge
    server.push_ws(make_msg_frame(chat_bg, peer.id, 2, "ping from bob"));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.chats
            .iter()
            .any(|c| c.id == chat_bg && c.unread_count == 1)
    })
    .await;
    assert_eq!(notif.message_count(), 1);
    assert_eq!(notif.sound_count(), 1);
    assert_eq!(notif.last_badge(), Some(2)); // 1 in chat_active + 1 in chat_bg

    // ReadReceipt clears unread counts and updates badge
    server.push_ws(ServerWsFrame::ReadReceipt {
        chat_id: chat_active,
        last_read_seq: 1,
        unread_count: 0,
    });
    server.push_ws(ServerWsFrame::ReadReceipt {
        chat_id: chat_bg,
        last_read_seq: 2,
        unread_count: 0,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.chats.iter().all(|c| c.unread_count == 0)
    })
    .await;
    assert_eq!(notif.last_badge(), Some(0));

    // 4. Mute chat_bg -> peer message produces no notification, no sound, badge stays 0
    runtime.send_command(CoreCommand::SetMute {
        chat_id: chat_bg,
        muted_until: Some(Utc::now() + chrono::Duration::hours(1)),
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.chats
            .iter()
            .any(|c| c.id == chat_bg && c.muted_until.is_some())
    })
    .await;
    server.push_ws(make_msg_frame(chat_bg, peer.id, 3, "muted msg"));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.chats
            .iter()
            .any(|c| c.id == chat_bg && c.unread_count == 1)
    })
    .await;
    assert_eq!(notif.message_count(), 1);
    assert_eq!(notif.sound_count(), 1);
    assert_eq!(notif.last_badge(), Some(0));

    // 5. Join a call, then receive SessionRevoked -> stops WS reconnect, leaves call, clears state
    runtime.send_command(CoreCommand::JoinCall {
        call_id: group_call.id,
        with_video: false,
    });
    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.active_call.is_some()
    })
    .await;
    assert!(
        secret_store
            .load_secret(SESSION_SECRET_KEY)
            .unwrap()
            .is_some()
    );

    let tickets_before_revoke = server.ws_ticket_count.load(Ordering::SeqCst);
    server.accept_ws_tickets.store(false, Ordering::SeqCst);
    server.push_ws(ServerWsFrame::SessionRevoked { session_id });

    wait_for(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::LoggedOut
            && s.ws_state == WsConnectionState::Disconnected
            && s.active_call.is_none()
            && s.chats.is_empty()
            && s.auth_error.is_some()
    })
    .await;

    assert!(media.snapshot().active_room.is_none());
    assert!(media.snapshot().leave_count >= 1);
    assert!(
        secret_store
            .load_secret(SESSION_SECRET_KEY)
            .unwrap()
            .is_none()
    );
    assert_eq!(notif.last_badge(), Some(0));

    // Confirm WS reconnect loop stopped (no additional /ws-ticket attempts)
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        server.ws_ticket_count.load(Ordering::SeqCst),
        tickets_before_revoke,
        "WS reconnect loop must stop immediately on SessionRevoked"
    );
}

async fn wait_for_wake(waker: &CountingUiWaker, min_count: usize, timeout: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let count = waker.wake_count();
        if count >= min_count {
            return count;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for UiWaker count >= {min_count} (current: {count})"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn ui_waker_called_only_on_state_or_frame_change() {
    let media = Arc::new(MockMediaEngine::new());
    let waker = Arc::new(CountingUiWaker::new());
    let runtime = CoreRuntime::new(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(RecordingNotificationSink::new()),
        waker.clone(),
    )
    .unwrap();

    // Idle without events: zero wake calls
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(waker.wake_count(), 0, "UiWaker must not fire while idle");

    // Non-snapshot-mutating command (SetWindowFocused) does not wake UI
    runtime.send_command(CoreCommand::SetWindowFocused(false));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(waker.wake_count(), 0);

    // State-changing command wakes UI once
    runtime.send_command(CoreCommand::SetVadThreshold(-38.0));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        (s.settings.vad_threshold - (-38.0)).abs() < f32::EPSILON
    })
    .await;
    // `publish_snapshot` sends to `watch` before calling `waker.wake()`, so wait
    // for the wake counter to advance rather than reading it immediately.
    let after_cmd = wait_for_wake(&waker, 1, Duration::from_secs(3)).await;

    // Idle again: wake count stays flat
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(waker.wake_count(), after_cmd);

    // Media event wakes UI
    media.emit_event(MediaEvent::LocalMicLevel(0.45));
    wait_for(&runtime, Duration::from_secs(3), |s| {
        (s.local_mic_level - 0.45).abs() < 1e-4
    })
    .await;
    let after_media = wait_for_wake(&waker, after_cmd + 1, Duration::from_secs(3)).await;

    // Video frame notification wakes UI
    runtime.notify_video_frame();
    let after_frame = waker.wake_count();
    assert_eq!(after_frame, after_media + 1);

    // Idle again: no further wakes
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(waker.wake_count(), after_frame);
}
