use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime,
    CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore, InMemoryStorage, MediaEngine,
    MediaEvent, MockMediaEngine, NoopNotificationSink, StateStorage, WsConnectionState,
};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto,
    CallParticipantState, CallStatus, CallTokenResponse, ChatDto, ChatKind, ChatMemberDto,
    ChatMemberRole, ChatSyncSummary, ClientWsFrame, ErrorCode, MessagesPageResponse, ServerWsFrame,
    StartCallRequest, StartCallResponse, UserDto, UserKind, UserSummaryDto, WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Clone, Debug)]
enum TokenMode {
    Ok { expires_in_secs: u64 },
    ForbiddenApi,
    ForbiddenPlain,
    SessionRevoked,
}

struct RegressionServerState {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat: ChatDto,
    token_mode: Mutex<TokenMode>,
    token_requests: AtomicUsize,
    token_counter: AtomicU32,
    leave_requests: AtomicUsize,
    attachment_payload: Mutex<Vec<u8>>,
    ws_tx: broadcast::Sender<ServerWsFrame>,
}

impl RegressionServerState {
    fn new(me: UserDto, peer: UserDto, session_id: Uuid, chat: ChatDto) -> Arc<Self> {
        let (ws_tx, _) = broadcast::channel(32);
        Arc::new(Self {
            me,
            peer,
            session_id,
            chat,
            token_mode: Mutex::new(TokenMode::Ok {
                expires_in_secs: 600,
            }),
            token_requests: AtomicUsize::new(0),
            token_counter: AtomicU32::new(0),
            leave_requests: AtomicUsize::new(0),
            attachment_payload: Mutex::new(b"hello-rudis-attachment-payload".to_vec()),
            ws_tx,
        })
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

fn make_dm_chat(id: Uuid, me: &UserDto, peer: &UserDto) -> ChatDto {
    ChatDto {
        id,
        kind: ChatKind::Dm,
        title: None,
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

async fn spawn_server(state: Arc<RegressionServerState>) -> String {
    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/auth/refresh", post(handle_refresh))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(handle_messages))
        .route("/api/v1/chats/{chat_id}/calls", post(handle_start_call))
        .route("/api/v1/calls/{call_id}/token", post(handle_call_token))
        .route("/api/v1/calls/{call_id}/leave", post(handle_leave_call))
        .route("/api/v1/attachments/{id}", get(handle_download_attachment))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_login(State(st): State<Arc<RegressionServerState>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(AuthResponse {
            user: st.me.clone(),
            tokens: AuthTokensDto {
                access_token: "access-1".to_string(),
                refresh_token: "refresh-1".to_string(),
                expires_in_secs: 900,
                session_id: st.session_id,
            },
        }),
    )
}

async fn handle_refresh() -> impl IntoResponse {
    (
        StatusCode::UNAUTHORIZED,
        Json(ApiError::new(ErrorCode::SessionRevoked, "session revoked")),
    )
}

async fn handle_ws_ticket() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(WsTicketResponse {
            ticket: "ticket-1".to_string(),
            expires_in_secs: 30,
        }),
    )
}

async fn handle_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<RegressionServerState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| drive_ws(socket, st))
}

async fn drive_ws(mut socket: WebSocket, st: Arc<RegressionServerState>) {
    while let Some(Ok(msg)) = socket.recv().await {
        if let AxumWsMessage::Text(txt) = msg
            && let Ok(ClientWsFrame::Hello { .. }) = serde_json::from_str::<ClientWsFrame>(&txt)
        {
            let ack = ServerWsFrame::HelloAck {
                chats: vec![ChatSyncSummary {
                    chat_id: st.chat.id,
                    last_event_seq: 0,
                    last_msg_seq: 0,
                    unread_count: 0,
                    resync_required: false,
                }],
                online_user_ids: vec![st.me.id, st.peer.id],
                active_calls: Vec::new(),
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

async fn handle_users(State(st): State<Arc<RegressionServerState>>) -> impl IntoResponse {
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
}

async fn handle_chats(State(st): State<Arc<RegressionServerState>>) -> impl IntoResponse {
    (StatusCode::OK, Json(vec![st.chat.clone()]))
}

async fn handle_messages() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(MessagesPageResponse {
            messages: Vec::new(),
            has_more_before: false,
            has_more_after: false,
        }),
    )
}

async fn handle_start_call(
    Path(chat_id): Path<Uuid>,
    State(st): State<Arc<RegressionServerState>>,
    Json(req): Json<StartCallRequest>,
) -> impl IntoResponse {
    let call_id = Uuid::new_v4();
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
        StatusCode::CREATED,
        Json(StartCallResponse {
            call,
            livekit_url: "wss://livekit.test".to_string(),
            token: "lk-initial-token".to_string(),
            expires_in_secs: 600,
        }),
    )
}

async fn handle_call_token(
    Path(call_id): Path<Uuid>,
    State(st): State<Arc<RegressionServerState>>,
) -> impl IntoResponse {
    st.token_requests.fetch_add(1, Ordering::SeqCst);
    let mode = st.token_mode.lock().unwrap().clone();
    match mode {
        TokenMode::Ok { expires_in_secs } => {
            let n = st.token_counter.fetch_add(1, Ordering::SeqCst) + 1;
            (
                StatusCode::OK,
                Json(CallTokenResponse {
                    call_id,
                    livekit_url: "wss://livekit.test".to_string(),
                    token: format!("lk-refreshed-{n}"),
                    expires_in_secs,
                }),
            )
                .into_response()
        }
        TokenMode::ForbiddenApi => (
            StatusCode::FORBIDDEN,
            Json(ApiError::new(ErrorCode::Forbidden, "removed from call")),
        )
            .into_response(),
        TokenMode::ForbiddenPlain => (StatusCode::FORBIDDEN, "forbidden").into_response(),
        TokenMode::SessionRevoked => (
            StatusCode::UNAUTHORIZED,
            Json(ApiError::new(ErrorCode::SessionRevoked, "session revoked")),
        )
            .into_response(),
    }
}

async fn handle_leave_call(
    Path(_call_id): Path<Uuid>,
    State(st): State<Arc<RegressionServerState>>,
) -> impl IntoResponse {
    st.leave_requests.fetch_add(1, Ordering::SeqCst);
    StatusCode::NO_CONTENT
}

async fn handle_download_attachment(
    Path(_id): Path<Uuid>,
    State(st): State<Arc<RegressionServerState>>,
) -> impl IntoResponse {
    let bytes = st.attachment_payload.lock().unwrap().clone();
    (StatusCode::OK, bytes)
}

struct TestHarness {
    server: Arc<RegressionServerState>,
    runtime: CoreRuntime,
    media: Arc<MockMediaEngine>,
    storage: Arc<InMemoryStorage>,
    chat_id: Uuid,
}

async fn start_harness(call_fsm_config: CallFsmConfig) -> TestHarness {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let session_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let chat = make_dm_chat(chat_id, &me, &peer);

    let server = RegressionServerState::new(me, peer, session_id, chat);
    let url = spawn_server(Arc::clone(&server)).await;

    let media = Arc::new(MockMediaEngine::new());
    let storage = Arc::new(InMemoryStorage::new());
    let secrets = Arc::new(InMemorySecretStore::new());
    let notifications = Arc::new(NoopNotificationSink);
    let waker = Arc::new(CountingUiWaker::new());

    let config = CoreRuntimeConfig {
        ws_backoff: BackoffPolicy {
            base_ms: 20,
            max_ms: 50,
            jitter_ratio: 0.0,
        },
        call_fsm: call_fsm_config,
        ..Default::default()
    };

    let runtime = CoreRuntime::with_config(
        storage.clone(),
        secrets,
        media.clone(),
        notifications,
        waker,
        config,
    )
    .unwrap();

    assert!(runtime.send_command(CoreCommand::Login {
        server_url: url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    }));

    wait_until(Duration::from_secs(3), || {
        let snap = runtime.snapshot();
        snap.auth_phase == AuthPhase::Authenticated && snap.ws_state == WsConnectionState::Connected
    })
    .await;

    TestHarness {
        server,
        runtime,
        media,
        storage,
        chat_id,
    }
}

async fn wait_until<F>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for condition"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn r1_reconnecting_media_event_refreshes_active_call_token() {
    let h = start_harness(CallFsmConfig::default()).await;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_some() && h.media.snapshot().active_room.is_some()
    })
    .await;

    h.media.emit_event(MediaEvent::Connected);
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .is_some_and(|c| c.connected && !c.reconnecting)
    })
    .await;

    assert!(h.media.snapshot().refreshed_tokens.is_empty());

    h.media.emit_event(MediaEvent::Reconnecting);
    wait_until(Duration::from_secs(2), || {
        !h.media.snapshot().refreshed_tokens.is_empty()
    })
    .await;

    let media_snap = h.media.snapshot();
    assert_eq!(media_snap.refreshed_tokens, vec!["lk-refreshed-1"]);
    assert_eq!(h.server.token_requests.load(Ordering::SeqCst), 1);

    let snap = h.runtime.snapshot();
    let active = snap
        .active_call
        .as_ref()
        .expect("active call still present");
    assert!(!active.connected);
    assert!(active.reconnecting);
}

#[tokio::test]
async fn r2_refresh_token_forbidden_403_leaves_room_and_clears_call() {
    let h = start_harness(CallFsmConfig {
        token_refresh_override: Some(Duration::from_millis(50)),
        ..CallFsmConfig::default()
    })
    .await;

    *h.server.token_mode.lock().unwrap() = TokenMode::ForbiddenApi;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.server.token_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    wait_until(Duration::from_secs(2), || {
        h.runtime.snapshot().active_call.is_none()
            && h.media.snapshot().leave_count >= 1
            && h.media.snapshot().active_room.is_none()
    })
    .await;

    let count_after_clear = h.server.token_requests.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        h.server.token_requests.load(Ordering::SeqCst),
        count_after_clear,
        "must not keep retrying token refresh after 403 Forbidden"
    );
}

#[tokio::test]
async fn r2_refresh_token_plain_403_leaves_room_and_clears_call() {
    let h = start_harness(CallFsmConfig {
        token_refresh_override: Some(Duration::from_millis(50)),
        ..CallFsmConfig::default()
    })
    .await;

    *h.server.token_mode.lock().unwrap() = TokenMode::ForbiddenPlain;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.server.token_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    wait_until(Duration::from_secs(2), || {
        h.runtime.snapshot().active_call.is_none()
            && h.media.snapshot().leave_count >= 1
            && h.media.snapshot().active_room.is_none()
    })
    .await;

    let count_after_clear = h.server.token_requests.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        h.server.token_requests.load(Ordering::SeqCst),
        count_after_clear,
        "must not keep retrying token refresh after plain HTTP 403"
    );
}

#[tokio::test]
async fn r2_refresh_token_session_revoked_leaves_room_and_clears_call() {
    let h = start_harness(CallFsmConfig {
        token_refresh_override: Some(Duration::from_millis(50)),
        ..CallFsmConfig::default()
    })
    .await;

    *h.server.token_mode.lock().unwrap() = TokenMode::SessionRevoked;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.server.token_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    wait_until(Duration::from_secs(2), || {
        h.runtime.snapshot().active_call.is_none()
            && h.media.snapshot().leave_count >= 1
            && h.media.snapshot().active_room.is_none()
    })
    .await;

    let count_after_clear = h.server.token_requests.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        h.server.token_requests.load(Ordering::SeqCst),
        count_after_clear,
        "must not keep retrying token refresh after SessionRevoked"
    );
}

#[tokio::test]
async fn r3_download_attachment_writes_bytes_to_save_path() {
    let h = start_harness(CallFsmConfig::default()).await;
    let attachment_id = Uuid::new_v4();
    let rel_path = "downloads/report.bin".to_string();

    h.runtime.send_command(CoreCommand::DownloadAttachment {
        attachment_id,
        save_path: Some(rel_path.clone()),
    });

    wait_until(Duration::from_secs(3), || {
        matches!(
            h.runtime.snapshot().attachment_states.get(&attachment_id),
            Some(AttachmentLoadState::Ready { .. })
        )
    })
    .await;

    assert_eq!(
        h.runtime.snapshot().attachment_states.get(&attachment_id),
        Some(&AttachmentLoadState::Ready {
            local_path: Some(rel_path.clone()),
        })
    );
    assert_eq!(
        h.storage.read_file(&rel_path).unwrap(),
        Some(b"hello-rudis-attachment-payload".to_vec()),
        "attachment bytes must be written to save_path"
    );
}

#[tokio::test]
async fn r3_download_attachment_write_error_transitions_to_failed() {
    let h = start_harness(CallFsmConfig::default()).await;
    let attachment_id = Uuid::new_v4();

    h.runtime.send_command(CoreCommand::DownloadAttachment {
        attachment_id,
        save_path: Some("../escape.bin".to_string()),
    });

    wait_until(Duration::from_secs(3), || {
        matches!(
            h.runtime.snapshot().attachment_states.get(&attachment_id),
            Some(AttachmentLoadState::Ready { .. } | AttachmentLoadState::Failed(_))
        )
    })
    .await;

    assert!(
        matches!(
            h.runtime.snapshot().attachment_states.get(&attachment_id),
            Some(AttachmentLoadState::Failed(_))
        ),
        "storage write error must transition attachment state to Failed"
    );
}

#[tokio::test]
async fn c3_enter_call_room_persists_mute_and_deafen_for_next_call() {
    let h = start_harness(CallFsmConfig::default()).await;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_some()
    })
    .await;

    h.runtime.send_command(CoreCommand::SetDeafened(true));
    wait_until(Duration::from_secs(2), || {
        let snap = h.media.snapshot();
        snap.deafened && snap.muted
    })
    .await;

    h.runtime.send_command(CoreCommand::LeaveCall);
    wait_until(Duration::from_secs(2), || {
        h.runtime.snapshot().active_call.is_none()
    })
    .await;

    let idle_snap = h.runtime.snapshot();
    assert!(
        idle_snap.local_deafened && idle_snap.local_muted,
        "mute/deafen preferences must persist after leaving a call"
    );

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_some()
    })
    .await;

    let media_snap = h.media.snapshot();
    assert!(
        media_snap.deafened,
        "next call must inherit persistent deafened state"
    );
    assert!(
        media_snap.muted,
        "next call must inherit persistent muted state"
    );

    h.runtime.send_command(CoreCommand::LeaveCall);
    wait_until(Duration::from_secs(2), || {
        h.runtime.snapshot().active_call.is_none()
    })
    .await;

    // Explicit undeafen + unmute outside a call applies to the subsequent call.
    h.runtime.send_command(CoreCommand::SetDeafened(false));
    h.runtime.send_command(CoreCommand::SetMuted(false));
    wait_until(Duration::from_secs(2), || {
        let snap = h.runtime.snapshot();
        !snap.local_deafened && !snap.local_muted
    })
    .await;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_some()
    })
    .await;

    let media_snap = h.media.snapshot();
    assert!(
        !media_snap.deafened,
        "explicit undeafen before call must start undeafened"
    );
    assert!(
        !media_snap.muted,
        "explicit unmute before call must start unmuted"
    );
}

#[tokio::test]
async fn c4_worker_exited_recovery_stops_after_limit_and_ends_call() {
    let h = start_harness(CallFsmConfig::default()).await;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_some() && h.media.snapshot().active_room.is_some()
    })
    .await;

    h.media.emit_event(MediaEvent::Connected);
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .is_some_and(|c| c.connected)
    })
    .await;

    for attempt in 1..=3 {
        h.media.emit_event(MediaEvent::Disconnected {
            reason: "worker_exited".to_string(),
        });
        wait_until(Duration::from_secs(2), || {
            h.server.token_requests.load(Ordering::SeqCst) >= attempt
        })
        .await;
        assert!(
            h.runtime.snapshot().active_call.is_some(),
            "call should remain active during recovery attempt {attempt}"
        );
    }

    h.media.emit_event(MediaEvent::Disconnected {
        reason: "worker_exited".to_string(),
    });
    wait_until(Duration::from_secs(2), || {
        h.runtime.snapshot().active_call.is_none()
            && h.server.leave_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    assert_eq!(
        h.server.token_requests.load(Ordering::SeqCst),
        3,
        "must not attempt token refresh beyond recovery limit"
    );
    assert!(
        h.runtime.snapshot().status_banner.is_some(),
        "must report repeated media worker crash in status_banner"
    );
}

#[tokio::test]
async fn c4_failed_media_refresh_after_worker_exit_stops_at_limit_and_ends_call() {
    let h = start_harness(CallFsmConfig {
        token_refresh_override: Some(Duration::from_millis(80)),
        ..CallFsmConfig::default()
    })
    .await;

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });
    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_some() && h.media.snapshot().active_room.is_some()
    })
    .await;

    h.media.emit_event(MediaEvent::Connected);
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .is_some_and(|c| c.connected)
    })
    .await;

    // Drop the mock active room so every subsequent media.refresh_token() returns Err(NotInRoom),
    // simulating repeated worker restart failures after a single worker_exited event.
    h.media.leave_room().await.unwrap();
    h.media.emit_event(MediaEvent::Disconnected {
        reason: "worker_exited".to_string(),
    });

    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_none()
            && h.server.leave_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    let attempts_at_end = h.server.token_requests.load(Ordering::SeqCst);
    assert_eq!(
        attempts_at_end, 3,
        "must end call after MAX_WORKER_EXIT_RECOVERIES failed media refresh attempts"
    );
    assert!(
        h.runtime.snapshot().status_banner.is_some(),
        "must report repeated media worker crash in status_banner"
    );

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        h.server.token_requests.load(Ordering::SeqCst),
        attempts_at_end,
        "must not keep retrying token refresh after ending call"
    );
}

#[tokio::test]
async fn c5_join_room_failure_sends_compensating_leave_call() {
    let h = start_harness(CallFsmConfig::default()).await;
    h.media
        .set_fail_join(Some("worker spawn failed".to_string()));

    h.runtime.send_command(CoreCommand::StartCall {
        chat_id: h.chat_id,
        with_video: false,
    });

    wait_until(Duration::from_secs(3), || {
        h.server.leave_requests.load(Ordering::SeqCst) == 1
            && h.runtime.snapshot().status_banner.is_some()
    })
    .await;

    assert!(h.runtime.snapshot().active_call.is_none());
    assert!(h.media.snapshot().active_room.is_none());
}

#[tokio::test]
async fn a11_force_reset_stops_mic_test_and_camera_preview_without_active_call() {
    let h = start_harness(CallFsmConfig::default()).await;

    h.runtime.send_command(CoreCommand::SetMicTest(true));
    h.runtime.send_command(CoreCommand::SetCameraPreview(true));
    wait_until(Duration::from_secs(2), || {
        let snap = h.runtime.snapshot();
        let media = h.media.snapshot();
        snap.mic_test_active
            && snap.camera_preview_active
            && media.mic_test_active
            && media.camera_preview_active
    })
    .await;
    assert!(h.runtime.snapshot().active_call.is_none());

    h.runtime.send_command(CoreCommand::Logout);
    wait_until(Duration::from_secs(2), || {
        let snap = h.runtime.snapshot();
        let media = h.media.snapshot();
        snap.auth_phase == AuthPhase::LoggedOut
            && !snap.mic_test_active
            && !snap.camera_preview_active
            && !media.mic_test_active
            && !media.camera_preview_active
    })
    .await;
}
