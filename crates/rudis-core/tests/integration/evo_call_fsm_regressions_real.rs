use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime, CoreRuntimeConfig,
    CountingUiWaker, InMemorySecretStore, InMemoryStorage, MediaEngine, MediaEvent,
    MockMediaEngine, NoopNotificationSink, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
    ScreenResolution, ScreenShareConfig, ScreenSourceKind, WsConnectionState,
};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto,
    CallParticipantState, CallStatus, CallTokenResponse, ChatDto, ChatKind, ChatMemberChangeKind,
    ChatMemberDto, ChatMemberRole, ChatSyncSummary, ClientWsFrame, ErrorCode, MessagesPageResponse,
    ServerWsFrame, StartCallRequest, StartCallResponse, UserDto, UserKind, UserSummaryDto,
    WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use uuid::Uuid;

struct EvoServerState {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat: ChatDto,
    token_requests: AtomicUsize,
    token_counter: AtomicU32,
    leave_requests: AtomicUsize,
    ws_tx: broadcast::Sender<ServerWsFrame>,
}

impl EvoServerState {
    fn new(me: UserDto, peer: UserDto, session_id: Uuid, chat: ChatDto) -> Arc<Self> {
        let (ws_tx, _) = broadcast::channel(32);
        Arc::new(Self {
            me,
            peer,
            session_id,
            chat,
            token_requests: AtomicUsize::new(0),
            token_counter: AtomicU32::new(0),
            leave_requests: AtomicUsize::new(0),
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

fn make_group_chat(id: Uuid, me: &UserDto, peer: &UserDto) -> ChatDto {
    ChatDto {
        id,
        kind: ChatKind::Group,
        title: Some("Evo Call Room".to_string()),
        members: vec![
            ChatMemberDto {
                user_id: me.id,
                username: me.username.clone(),
                display_name: me.display_name.clone(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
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
                role: ChatMemberRole::Owner,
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

fn make_screen_config(source_id: &str) -> ScreenShareConfig {
    ScreenShareConfig {
        source_id: source_id.to_string(),
        source_kind: ScreenSourceKind::Monitor,
        resolution: ScreenResolution::P1080,
        fps: ScreenFrameRate::Fps60,
        content_type: ScreenContentType::Smoothness,
        audio_mode: ScreenAudioMode::None,
    }
}

async fn spawn_server(state: Arc<EvoServerState>) -> String {
    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/auth/refresh", post(handle_refresh))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(handle_messages))
        .route(
            "/api/v1/chats/{chat_id}/members/{user_id}",
            delete(handle_remove_member),
        )
        .route("/api/v1/chats/{chat_id}/calls", post(handle_start_call))
        .route("/api/v1/calls/{call_id}/token", post(handle_call_token))
        .route("/api/v1/calls/{call_id}/leave", post(handle_leave_call))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_login(State(st): State<Arc<EvoServerState>>) -> impl IntoResponse {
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
    State(st): State<Arc<EvoServerState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| drive_ws(socket, st))
}

async fn drive_ws(mut socket: WebSocket, st: Arc<EvoServerState>) {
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

async fn handle_users(State(st): State<Arc<EvoServerState>>) -> impl IntoResponse {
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

async fn handle_chats(State(st): State<Arc<EvoServerState>>) -> impl IntoResponse {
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

async fn handle_remove_member(Path((_chat_id, _user_id)): Path<(Uuid, Uuid)>) -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

async fn handle_start_call(
    Path(chat_id): Path<Uuid>,
    State(st): State<Arc<EvoServerState>>,
    Json(req): Json<StartCallRequest>,
) -> impl IntoResponse {
    let call_id = Uuid::new_v4();
    let call = CallDto {
        id: call_id,
        chat_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        livekit_room: format!("room-{call_id}"),
        started_by: st.me.id,
        started_at: Utc::now(),
        activated_at: Some(Utc::now()),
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
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: Some(Utc::now()),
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
    State(st): State<Arc<EvoServerState>>,
) -> impl IntoResponse {
    st.token_requests.fetch_add(1, Ordering::SeqCst);
    let n = st.token_counter.fetch_add(1, Ordering::SeqCst) + 1;
    (
        StatusCode::OK,
        Json(CallTokenResponse {
            call_id,
            livekit_url: "wss://livekit.test".to_string(),
            token: format!("lk-refreshed-{n}"),
            expires_in_secs: 600,
        }),
    )
}

async fn handle_leave_call(
    Path(_call_id): Path<Uuid>,
    State(st): State<Arc<EvoServerState>>,
) -> impl IntoResponse {
    st.leave_requests.fetch_add(1, Ordering::SeqCst);
    StatusCode::NO_CONTENT
}

struct TestHarness {
    server: Arc<EvoServerState>,
    runtime: CoreRuntime,
    media: Arc<MockMediaEngine>,
    chat_id: Uuid,
    me_id: Uuid,
    peer_id: Uuid,
}

async fn start_harness(call_fsm_config: CallFsmConfig) -> TestHarness {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let me_id = me.id;
    let peer_id = peer.id;
    let session_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let chat = make_group_chat(chat_id, &me, &peer);

    let server = EvoServerState::new(me, peer, session_id, chat);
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
        storage,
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
        chat_id,
        me_id,
        peer_id,
    }
}

async fn start_connected_call(h: &TestHarness) {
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
async fn f3_extended_worker_crash_reasons_stop_after_limit_and_end_call() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    let crash_reasons = [
        "worker_exited:signal=11(SIGSEGV)",
        "worker_exited:code=1",
        "worker_crashed",
    ];
    for (idx, reason) in crash_reasons.iter().enumerate() {
        let attempt = idx + 1;
        h.media.emit_event(MediaEvent::Disconnected {
            reason: (*reason).to_string(),
        });
        wait_until(Duration::from_secs(2), || {
            h.server.token_requests.load(Ordering::SeqCst) >= attempt
        })
        .await;
        assert!(
            h.runtime.snapshot().active_call.is_some(),
            "call should remain active during recovery attempt {attempt} ({reason})"
        );
    }

    h.media.emit_event(MediaEvent::Disconnected {
        reason: "worker_exited:signal=6(SIGABRT)".to_string(),
    });
    wait_until(Duration::from_secs(2), || {
        h.runtime.snapshot().active_call.is_none()
            && h.server.leave_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    assert_eq!(
        h.server.token_requests.load(Ordering::SeqCst),
        3,
        "must not attempt token refresh beyond MAX_WORKER_EXIT_RECOVERIES"
    );
    let banner = h.runtime.snapshot().status_banner;
    assert!(
        banner
            .as_deref()
            .is_some_and(|b| b.contains("Media worker crashed repeatedly")),
        "expected repeated crash status banner, got {banner:?}"
    );
}

#[tokio::test]
async fn f3_extended_worker_crash_with_failing_media_refresh_stops_at_limit() {
    let h = start_harness(CallFsmConfig {
        token_refresh_override: Some(Duration::from_millis(80)),
        ..CallFsmConfig::default()
    })
    .await;
    start_connected_call(&h).await;

    // Drop the mock room so every subsequent media.refresh_token() returns Err(NotInRoom).
    h.media.leave_room().await.unwrap();
    h.media.emit_event(MediaEvent::Disconnected {
        reason: "worker_exited:signal=11(SIGSEGV)".to_string(),
    });

    wait_until(Duration::from_secs(3), || {
        h.runtime.snapshot().active_call.is_none()
            && h.server.leave_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    let attempts_at_end = h.server.token_requests.load(Ordering::SeqCst);
    assert_eq!(
        attempts_at_end, 3,
        "must end call after 3 failed recovery attempts for extended worker_exited reason"
    );
    assert!(
        h.runtime
            .snapshot()
            .status_banner
            .as_deref()
            .is_some_and(|b| b.contains("Media worker crashed repeatedly")),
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
async fn f3_non_crash_disconnect_reasons_do_not_trip_worker_crash_limit() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    for attempt in 1..=5 {
        h.media.emit_event(MediaEvent::Disconnected {
            reason: "ice_disconnected".to_string(),
        });
        wait_until(Duration::from_secs(2), || {
            h.server.token_requests.load(Ordering::SeqCst) >= attempt
        })
        .await;
    }

    let snap = h.runtime.snapshot();
    assert!(
        snap.active_call.is_some(),
        "network/ICE disconnects must not end the call via worker crash limit"
    );
    assert_eq!(h.server.leave_requests.load(Ordering::SeqCst), 0);
    assert!(
        !snap
            .status_banner
            .as_deref()
            .is_some_and(|b| b.contains("Media worker crashed repeatedly"))
    );
}

#[tokio::test]
async fn f1_orphan_screen_share_started_without_local_start_is_ignored() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    // Emit ScreenShareStarted without any local StartScreenShare command.
    h.media.emit_event(MediaEvent::ScreenShareStarted {
        width: 1920,
        height: 1080,
        fps: 60,
        audio_active: true,
    });
    // Barrier event to ensure the previous MediaEvent was processed by the worker.
    h.media.emit_event(MediaEvent::LocalMicLevel(0.25));
    wait_until(Duration::from_secs(2), || {
        (h.runtime.snapshot().local_mic_level - 0.25).abs() < 1e-4
    })
    .await;

    assert!(
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_none(),
        "orphan ScreenShareStarted must not fabricate a phantom local_screen_share with empty source_id"
    );

    // Start then stop before ScreenShareStarted arrives; stale ScreenShareStarted must be ignored.
    h.runtime
        .send_command(CoreCommand::StartScreenShare(make_screen_config(
            "monitor:0",
        )));
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_some_and(|local| local.starting)
    })
    .await;

    h.runtime.send_command(CoreCommand::StopScreenShare);
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_none()
    })
    .await;

    h.media.emit_event(MediaEvent::ScreenShareStarted {
        width: 1280,
        height: 720,
        fps: 30,
        audio_active: false,
    });
    h.media.emit_event(MediaEvent::LocalMicLevel(0.5));
    wait_until(Duration::from_secs(2), || {
        (h.runtime.snapshot().local_mic_level - 0.5).abs() < 1e-4
    })
    .await;

    assert!(
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_none(),
        "stale ScreenShareStarted after StopScreenShare must not resurrect local_screen_share"
    );
}

#[tokio::test]
async fn f1_double_start_screen_share_while_starting_is_ignored_but_switch_when_active_works() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    h.runtime
        .send_command(CoreCommand::StartScreenShare(make_screen_config(
            "monitor:0",
        )));
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_some_and(|local| local.starting && local.config.source_id == "monitor:0")
    })
    .await;

    // Second StartScreenShare while the first is still starting must be ignored.
    h.runtime
        .send_command(CoreCommand::StartScreenShare(make_screen_config(
            "monitor:1",
        )));
    h.media.emit_event(MediaEvent::ScreenShareStarted {
        width: 1920,
        height: 1080,
        fps: 60,
        audio_active: true,
    });

    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_some_and(|local| !local.starting)
    })
    .await;

    let snap = h.runtime.snapshot();
    let local = snap
        .active_call
        .as_ref()
        .and_then(|c| c.local_screen_share.as_ref())
        .expect("local_screen_share must be active");
    assert_eq!(
        local.config.source_id, "monitor:0",
        "second StartScreenShare while starting must not overwrite in-flight config"
    );
    assert_eq!(local.width, 1920);
    assert_eq!(local.height, 1080);
    assert_eq!(local.fps, 60);
    assert!(local.audio_active);
    assert!(snap.status_banner.is_none());

    // Once active (starting == false), switching source via StartScreenShare remains allowed.
    h.runtime
        .send_command(CoreCommand::StartScreenShare(make_screen_config(
            "monitor:1",
        )));
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_some_and(|l| l.starting && l.config.source_id == "monitor:1")
    })
    .await;
}

#[tokio::test]
async fn f4_disconnected_clears_local_and_remote_screen_share_and_screen_stats() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    h.runtime
        .send_command(CoreCommand::StartScreenShare(make_screen_config(
            "monitor:0",
        )));
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_some()
    })
    .await;

    h.media.emit_event(MediaEvent::ScreenShareStarted {
        width: 1920,
        height: 1080,
        fps: 60,
        audio_active: true,
    });
    h.media.emit_event(MediaEvent::RemoteScreenShareChanged {
        user_id: h.peer_id,
        active: true,
        width: 1280,
        height: 720,
        fps: 30,
    });
    h.media.emit_event(MediaEvent::RemoteScreenAudioChanged {
        user_id: h.peer_id,
        active: true,
    });
    h.media.emit_event(MediaEvent::ConnectionQualityChanged {
        rtt_ms: 25,
        jitter_ms: 4,
        loss_pct: 0.0,
        transport: "udp".to_string(),
        screen_codec: Some("VP9".to_string()),
        screen_hw_encoder: Some(true),
        screen_bitrate_kbps: Some(4500),
        available_incoming_bitrate_kbps: None,
    });

    wait_until(Duration::from_secs(2), || {
        let snap = h.runtime.snapshot();
        let active = snap.active_call.as_ref();
        active.is_some_and(|c| {
            c.local_screen_share.as_ref().is_some_and(|l| !l.starting)
                && c.participants
                    .iter()
                    .any(|p| p.user_id == h.peer_id && p.screen_sharing && p.screen_audio_active)
        }) && snap.connection_quality.screen_bitrate_kbps == Some(4500)
    })
    .await;

    h.media.emit_event(MediaEvent::Disconnected {
        reason: "ice_disconnected".to_string(),
    });
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .is_some_and(|c| !c.connected && c.reconnecting && c.local_screen_share.is_none())
    })
    .await;

    let snap = h.runtime.snapshot();
    let active = snap
        .active_call
        .as_ref()
        .expect("call remains active while reconnecting");
    assert!(active.local_screen_share.is_none());
    let peer = active
        .participants
        .iter()
        .find(|p| p.user_id == h.peer_id)
        .expect("peer participant present");
    assert!(!peer.screen_sharing);
    assert_eq!(peer.screen_width, 0);
    assert_eq!(peer.screen_height, 0);
    assert_eq!(peer.screen_fps, 0);
    assert!(!peer.screen_audio_active);
    assert_eq!(snap.connection_quality.screen_codec, None);
    assert_eq!(snap.connection_quality.screen_hw_encoder, None);
    assert_eq!(snap.connection_quality.screen_bitrate_kbps, None);

    // A stale ScreenShareStarted during reconnect + Connected must not resurrect a phantom share.
    h.media.emit_event(MediaEvent::ScreenShareStarted {
        width: 1920,
        height: 1080,
        fps: 60,
        audio_active: true,
    });
    h.media.emit_event(MediaEvent::Connected);
    wait_until(Duration::from_secs(2), || {
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .is_some_and(|c| c.connected && !c.reconnecting)
    })
    .await;
    assert!(
        h.runtime
            .snapshot()
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_none(),
        "reconnecting must not auto-resume or fabricate local_screen_share"
    );
}

#[tokio::test]
async fn f5_kicked_from_chat_via_ws_ends_active_call_and_leaves_media_room() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    let _ = h.server.ws_tx.send(ServerWsFrame::ChatMemberChanged {
        chat_id: h.chat_id,
        event_seq: 1,
        user_id: h.me_id,
        change: ChatMemberChangeKind::Removed,
        role: None,
    });

    wait_until(Duration::from_secs(2), || {
        let snap = h.runtime.snapshot();
        snap.active_call.is_none()
            && !snap.chats.iter().any(|c| c.id == h.chat_id)
            && h.media.snapshot().active_room.is_none()
    })
    .await;

    assert!(
        h.media.snapshot().leave_count >= 1,
        "media room must be left when current user is removed from the call's chat"
    );
}

#[tokio::test]
async fn f5_kicking_other_member_does_not_end_local_active_call() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    let _ = h.server.ws_tx.send(ServerWsFrame::ChatMemberChanged {
        chat_id: h.chat_id,
        event_seq: 1,
        user_id: h.peer_id,
        change: ChatMemberChangeKind::Removed,
        role: None,
    });

    // Barrier via media event so WS + runtime loop have settled.
    tokio::time::sleep(Duration::from_millis(120)).await;

    let snap = h.runtime.snapshot();
    assert!(
        snap.active_call.is_some(),
        "removing another member must not tear down local user's active call"
    );
    assert!(h.media.snapshot().active_room.is_some());
    assert!(snap.chats.iter().any(|c| c.id == h.chat_id));
}

#[tokio::test]
async fn f5_leave_chat_command_ends_active_call_and_leaves_media_room() {
    let h = start_harness(CallFsmConfig::default()).await;
    start_connected_call(&h).await;

    h.runtime
        .send_command(CoreCommand::LeaveChat { chat_id: h.chat_id });

    wait_until(Duration::from_secs(2), || {
        let snap = h.runtime.snapshot();
        snap.active_call.is_none()
            && !snap.chats.iter().any(|c| c.id == h.chat_id)
            && h.media.snapshot().active_room.is_none()
    })
    .await;

    assert!(
        h.media.snapshot().leave_count >= 1,
        "media room must be left when current user leaves the call's chat"
    );
}
