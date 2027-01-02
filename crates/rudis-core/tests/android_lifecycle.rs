use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::telemetry::screen_degraded_bitrate_code;
use rudis_core::{
    AppStateSnapshot, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime,
    CoreRuntimeConfig, CountingUiWaker, HttpClient, InMemorySecretStore, InMemoryStorage,
    MockMediaEngine, NoopNotificationSink, OutboxStatus, SECRET_STORE_CORRUPTED_WARNING,
    SecretStore, SecretStoreError, SessionTokens, StateStorage, WsConnectionState, WsSyncClient,
    detect_os_version, screen_audio_fallback_code, screen_share_failed_code,
    set_os_version_override,
};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, CallDto, CallKind, CallParticipantDto,
    CallParticipantState, CallStatus, CallSummaryDto, ChatDto, ChatKind, ChatMemberDto,
    ChatMemberRole, ChatSyncSummary, ClientWsFrame, ErrorCode, MessageDto, MessagesPageResponse,
    SendMessageRequest, ServerInfoDto, ServerWsFrame, StartCallRequest, StartCallResponse,
    TelemetryBatchRequest, TelemetryBatchResponse, UserDto, UserKind, UserSummaryDto,
    WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// In-process axum HTTP + WS test harness
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum SendBehavior {
    Ok,
    Fail {
        status: StatusCode,
        code: ErrorCode,
    },
    HoldThenOk {
        arrived: Arc<Notify>,
        release: Arc<Notify>,
    },
}

#[derive(Clone)]
struct HarnessState {
    user_id: Uuid,
    peer_id: Uuid,
    chat_id: Uuid,
    ws_ticket_calls: Arc<AtomicUsize>,
    ws_connections: Arc<AtomicUsize>,
    ws_active: Arc<AtomicUsize>,
    ws_disconnect_notify: Arc<Notify>,
    telemetry_calls: Arc<AtomicUsize>,
    messages: Arc<Mutex<Vec<MessageDto>>>,
    next_seq: Arc<Mutex<i64>>,
    send_behaviors: Arc<Mutex<Vec<SendBehavior>>>,
    received_send_bodies: Arc<Mutex<Vec<String>>>,
    ws_push_tx: broadcast::Sender<ServerWsFrame>,
    hang_ws_ticket: Arc<AtomicBool>,
    ws_ticket_started: Arc<Notify>,
}

impl HarnessState {
    fn new() -> Self {
        let user_id = Uuid::new_v4();
        let peer_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let initial_msg = MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq: 1,
            sender_id: peer_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: "initial".to_string(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: None,
        };
        let (ws_push_tx, _) = broadcast::channel(64);
        Self {
            user_id,
            peer_id,
            chat_id,
            ws_ticket_calls: Arc::new(AtomicUsize::new(0)),
            ws_connections: Arc::new(AtomicUsize::new(0)),
            ws_active: Arc::new(AtomicUsize::new(0)),
            ws_disconnect_notify: Arc::new(Notify::new()),
            telemetry_calls: Arc::new(AtomicUsize::new(0)),
            messages: Arc::new(Mutex::new(vec![initial_msg])),
            next_seq: Arc::new(Mutex::new(2)),
            send_behaviors: Arc::new(Mutex::new(Vec::new())),
            received_send_bodies: Arc::new(Mutex::new(Vec::new())),
            ws_push_tx,
            hang_ws_ticket: Arc::new(AtomicBool::new(false)),
            ws_ticket_started: Arc::new(Notify::new()),
        }
    }

    fn push_server_message(&self, body: &str) -> MessageDto {
        let mut seq_guard = self.next_seq.lock().unwrap();
        let seq = *seq_guard;
        *seq_guard += 1;
        drop(seq_guard);

        let msg = MessageDto {
            id: Uuid::new_v4(),
            chat_id: self.chat_id,
            seq,
            sender_id: self.peer_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: body.to_string(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: None,
        };
        self.messages.lock().unwrap().push(msg.clone());
        msg
    }

    fn latest_seq(&self) -> i64 {
        self.messages.lock().unwrap().last().map_or(0, |m| m.seq)
    }

    fn make_user(&self) -> UserDto {
        UserDto {
            id: self.user_id,
            username: Some("alice".to_string()),
            display_name: "Alice".to_string(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    fn make_chat(&self) -> ChatDto {
        let last_seq = self.latest_seq();
        ChatDto {
            id: self.chat_id,
            kind: ChatKind::Dm,
            title: Some("Bob".to_string()),
            members: vec![
                ChatMemberDto {
                    user_id: self.user_id,
                    username: Some("alice".to_string()),
                    display_name: "Alice".to_string(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                ChatMemberDto {
                    user_id: self.peer_id,
                    username: Some("bob".to_string()),
                    display_name: "Bob".to_string(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
            ],
            last_msg_seq: last_seq,
            last_event_seq: last_seq,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message: self.messages.lock().unwrap().last().cloned(),
            active_call: None,
            created_at: Utc::now(),
        }
    }
}

async fn spawn_harness(state: HarnessState) -> String {
    let app = Router::new()
        .route(
            "/api/v1/server/info",
            get(|| async {
                Json(ServerInfoDto {
                    server_name: "Test".to_string(),
                    require_invite_code: false,
                    allow_guest_join: true,
                    max_attachment_bytes: 10 * 1024 * 1024,
                    proto_version: 1,
                })
            }),
        )
        .route(
            "/api/v1/auth/login",
            post(|State(st): State<HarnessState>| async move {
                Json(AuthResponse {
                    user: st.make_user(),
                    tokens: AuthTokensDto {
                        access_token: "access-1".to_string(),
                        refresh_token: "refresh-1".to_string(),
                        expires_in_secs: 900,
                        session_id: Uuid::new_v4(),
                    },
                })
            }),
        )
        .route(
            "/api/v1/auth/logout",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/v1/users",
            get(|State(st): State<HarnessState>| async move {
                Json(vec![UserSummaryDto {
                    id: st.peer_id,
                    username: Some("bob".to_string()),
                    display_name: "Bob".to_string(),
                    kind: UserKind::Registered,
                    online: true,
                    last_seen_at: None,
                    avatar_hash: None,
                }])
            }),
        )
        .route(
            "/api/v1/chats",
            get(|State(st): State<HarnessState>| async move { Json(vec![st.make_chat()]) }),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages",
            get(
                |State(st): State<HarnessState>, Path(_chat_id): Path<Uuid>| async move {
                    let msgs = st.messages.lock().unwrap().clone();
                    Json(MessagesPageResponse {
                        messages: msgs,
                        has_more_before: false,
                        has_more_after: false,
                    })
                },
            )
            .post(
                |State(st): State<HarnessState>,
                 Path(chat_id): Path<Uuid>,
                 Json(req): Json<SendMessageRequest>| async move {
                    let behavior = {
                        let mut q = st.send_behaviors.lock().unwrap();
                        if q.is_empty() {
                            SendBehavior::Ok
                        } else {
                            q.remove(0)
                        }
                    };
                    match behavior {
                        SendBehavior::Ok => {
                            st.received_send_bodies.lock().unwrap().push(req.body.clone());
                            let mut seq_guard = st.next_seq.lock().unwrap();
                            let seq = *seq_guard;
                            *seq_guard += 1;
                            drop(seq_guard);
                            let msg = MessageDto {
                                id: Uuid::new_v4(),
                                chat_id,
                                seq,
                                sender_id: st.user_id,
                                client_msg_id: req.client_msg_id,
                                reply_to_id: req.reply_to_id,
                                body: req.body,
                                attachments: Vec::new(),
                                reactions: Vec::new(),
                                created_at: Utc::now(),
                                edited_at: None,
                                deleted_at: None,
                            };
                            st.messages.lock().unwrap().push(msg.clone());
                            (StatusCode::OK, Json(msg)).into_response()
                        }
                        SendBehavior::Fail { status, code } => {
                            (status, Json(ApiError::new(code, "injected failure"))).into_response()
                        }
                        SendBehavior::HoldThenOk { arrived, release } => {
                            st.received_send_bodies.lock().unwrap().push(req.body.clone());
                            arrived.notify_one();
                            release.notified().await;
                            let mut seq_guard = st.next_seq.lock().unwrap();
                            let seq = *seq_guard;
                            *seq_guard += 1;
                            drop(seq_guard);
                            let msg = MessageDto {
                                id: Uuid::new_v4(),
                                chat_id,
                                seq,
                                sender_id: st.user_id,
                                client_msg_id: req.client_msg_id,
                                reply_to_id: req.reply_to_id,
                                body: req.body,
                                attachments: Vec::new(),
                                reactions: Vec::new(),
                                created_at: Utc::now(),
                                edited_at: None,
                                deleted_at: None,
                            };
                            st.messages.lock().unwrap().push(msg.clone());
                            (StatusCode::OK, Json(msg)).into_response()
                        }
                    }
                },
            ),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(
                |State(st): State<HarnessState>,
                 Path(chat_id): Path<Uuid>,
                 Json(_req): Json<StartCallRequest>| async move {
                    let call = CallDto {
                        id: Uuid::new_v4(),
                        chat_id,
                        kind: CallKind::Dm,
                        status: CallStatus::Active,
                        livekit_room: "room-1".to_string(),
                        started_by: st.user_id,
                        started_at: Utc::now(),
                        activated_at: Some(Utc::now()),
                        ended_at: None,
                        end_reason: None,
                        participants: vec![CallParticipantDto {
                            user_id: st.user_id,
                            state: CallParticipantState::Joined,
                            muted: false,
                            deafened: false,
                            camera_on: false,
                            joined_at: Some(Utc::now()),
                        }],
                    };
                    Json(StartCallResponse {
                        call,
                        livekit_url: "ws://127.0.0.1:7880".to_string(),
                        token: "lk-token".to_string(),
                        expires_in_secs: 600,
                    })
                },
            ),
        )
        .route(
            "/api/v1/calls/{call_id}/leave",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/v1/telemetry",
            post(
                |State(st): State<HarnessState>, Json(batch): Json<TelemetryBatchRequest>| async move {
                    st.telemetry_calls.fetch_add(1, Ordering::SeqCst);
                    Json(TelemetryBatchResponse {
                        accepted: batch.events.len(),
                    })
                },
            ),
        )
        .route(
            "/api/v1/ws-ticket",
            post(|State(st): State<HarnessState>| async move {
                st.ws_ticket_calls.fetch_add(1, Ordering::SeqCst);
                st.ws_ticket_started.notify_waiters();
                if st.hang_ws_ticket.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                Json(WsTicketResponse {
                    ticket: "ticket-1".to_string(),
                    expires_in_secs: 60,
                })
            }),
        )
        .route(
            "/api/v1/ws",
            get(|ws: WebSocketUpgrade, State(st): State<HarnessState>| async move {
                ws.on_upgrade(move |socket| handle_ws(socket, st))
            }),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn handle_ws(mut socket: WebSocket, st: HarnessState) {
    st.ws_connections.fetch_add(1, Ordering::SeqCst);
    st.ws_active.fetch_add(1, Ordering::SeqCst);
    let mut push_rx = st.ws_push_tx.subscribe();

    if let Some(Ok(AxumWsMessage::Text(text))) = socket.recv().await
        && let Ok(ClientWsFrame::Hello { cursors, .. }) = serde_json::from_str(&text)
    {
        let latest = st.latest_seq();
        let client_seq = cursors.get(&st.chat_id).copied().unwrap_or(0);
        let ack = ServerWsFrame::HelloAck {
            chats: vec![ChatSyncSummary {
                chat_id: st.chat_id,
                last_msg_seq: latest,
                last_event_seq: latest,
                unread_count: 0,
                resync_required: client_seq < latest,
            }],
            online_user_ids: vec![st.user_id, st.peer_id],
            active_calls: Vec::new(),
            negotiated_capabilities: Vec::new(),
        };
        let payload = serde_json::to_string(&ack).unwrap();
        if socket
            .send(AxumWsMessage::Text(payload.into()))
            .await
            .is_err()
        {
            st.ws_active.fetch_sub(1, Ordering::SeqCst);
            st.ws_disconnect_notify.notify_waiters();
            return;
        }
    }

    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(AxumWsMessage::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            pushed = push_rx.recv() => {
                match pushed {
                    Ok(frame) => {
                        let text = serde_json::to_string(&frame).unwrap();
                        if socket.send(AxumWsMessage::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    st.ws_active.fetch_sub(1, Ordering::SeqCst);
    st.ws_disconnect_notify.notify_waiters();
}

async fn wait_for_snapshot<F>(runtime: &CoreRuntime, mut predicate: F) -> Arc<AppStateSnapshot>
where
    F: FnMut(&AppStateSnapshot) -> bool,
{
    let mut rx = runtime.subscribe_snapshots();
    {
        let current = rx.borrow().clone();
        if predicate(&current) {
            return current;
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for snapshot condition; last snapshot: auth={:?}, ws={:?}, suspended={}, active_call={}, incoming_call={}, outbox={:?}, messages={}",
            rx.borrow().auth_phase,
            rx.borrow().ws_state,
            rx.borrow().is_suspended,
            rx.borrow().active_call.is_some(),
            rx.borrow().incoming_call.is_some(),
            rx.borrow().outbox.len(),
            rx.borrow().messages.len(),
        );
        tokio::time::timeout(remaining, rx.changed())
            .await
            .expect("timed out awaiting snapshot change")
            .expect("snapshot watch channel closed");
        let snap = rx.borrow().clone();
        if predicate(&snap) {
            return snap;
        }
    }
}

fn fast_test_config() -> CoreRuntimeConfig {
    CoreRuntimeConfig {
        ws_backoff: BackoffPolicy {
            base_ms: 50,
            max_ms: 200,
            jitter_ratio: 0.0,
        },
        call_fsm: CallFsmConfig {
            ringing_timeout: Duration::from_millis(120),
            ..CallFsmConfig::default()
        },
        ..CoreRuntimeConfig::default()
    }
}

struct CorruptedSecretStore;

impl SecretStore for CorruptedSecretStore {
    fn save_secret(&self, _key: &str, _bytes: &[u8]) -> Result<(), SecretStoreError> {
        Ok(())
    }

    fn load_secret(&self, _key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        Err(SecretStoreError::Corrupted(
            "AEADBadTagException".to_string(),
        ))
    }

    fn delete_secret(&self, _key: &str) -> Result<(), SecretStoreError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 1. Suspend aborts WS (including in-flight ticket) & clears all 7 deadlines
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_suspend_aborts_ws_and_clears_all_seven_deadlines() {
    // Part A: WsSyncHandle::abort() immediately cancels an in-flight create_ws_ticket.
    let hang_state = HarnessState::new();
    hang_state.hang_ws_ticket.store(true, Ordering::SeqCst);
    let hang_url = spawn_harness(hang_state.clone()).await;
    let http = HttpClient::new(&hang_url).unwrap();
    http.set_tokens(Some(SessionTokens {
        access_token: "access-1".to_string(),
        refresh_token: "refresh-1".to_string(),
        expires_in_secs: 900,
        session_id: Uuid::new_v4(),
    }))
    .await;
    let ws_client = WsSyncClient::new(http).with_backoff(BackoffPolicy {
        base_ms: 50,
        max_ms: 100,
        jitter_ratio: 0.0,
    });
    let (handle, mut event_rx) = ws_client.spawn(BTreeMap::new());
    tokio::time::timeout(
        Duration::from_secs(2),
        hang_state.ws_ticket_started.notified(),
    )
    .await
    .expect("ws-ticket request should start");
    handle.abort();
    // Event channel closes promptly because the spawned task was aborted.
    let closed = tokio::time::timeout(Duration::from_secs(1), async {
        while event_rx.recv().await.is_some() {}
    })
    .await;
    assert!(
        closed.is_ok(),
        "WsSyncHandle::abort must cancel in-flight task immediately"
    );

    // Part B: CoreRuntime suspend drops WS, persists telemetry once, and clears all 7 timers.
    let st = HarnessState::new();
    let url = spawn_harness(st.clone()).await;
    let storage = Arc::new(InMemoryStorage::new());
    let waker = Arc::new(CountingUiWaker::new());
    let runtime = CoreRuntime::with_config(
        storage.clone(),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        waker.clone(),
        fast_test_config(),
    )
    .unwrap();
    runtime.set_telemetry_retry_base_delay(Duration::from_millis(50));

    runtime.send_command(CoreCommand::Login {
        server_url: url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
    })
    .await;
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(st.chat_id),
    });

    // Arm typing expiry timer and telemetry flush timer.
    let _ = st.ws_push_tx.send(ServerWsFrame::Typing {
        chat_id: st.chat_id,
        user_id: st.peer_id,
    });
    wait_for_snapshot(&runtime, |s| !s.typing_users.is_empty()).await;

    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_id,
        body: "arms telemetry".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.messages.iter().any(|m| m.body == "arms telemetry")
    })
    .await;

    // Suspend while outside of a call.
    runtime.send_command(CoreCommand::SetAppForeground(false));
    let suspended_snap = wait_for_snapshot(&runtime, |s| {
        s.is_suspended && s.ws_state == WsConnectionState::Disconnected
    })
    .await;
    assert!(suspended_snap.typing_users.is_empty());

    // Wait for server to observe WS close.
    tokio::time::timeout(Duration::from_secs(2), async {
        while st.ws_active.load(Ordering::SeqCst) > 0 {
            st.ws_disconnect_notify.notified().await;
        }
    })
    .await
    .expect("WS connection must be closed on suspend");

    // Telemetry queue must have been persisted to disk once on suspend.
    let stored_files = storage.list_files("telemetry").unwrap_or_default();
    assert!(
        !stored_files.is_empty(),
        "accumulated telemetry must be persisted on suspend"
    );

    // No timer wakeups or telemetry flushes while suspended.
    let wakes_before = waker.wake_count();
    let telemetry_before = st.telemetry_calls.load(Ordering::SeqCst);
    let ws_before = st.ws_connections.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        waker.wake_count(),
        wakes_before,
        "CoreWorker must not wake UI while suspended"
    );
    assert_eq!(
        st.telemetry_calls.load(Ordering::SeqCst),
        telemetry_before,
        "telemetry flush timer must not fire while suspended"
    );
    assert_eq!(
        st.ws_connections.load(Ordering::SeqCst),
        ws_before,
        "WS must not reconnect while suspended"
    );
}

// ---------------------------------------------------------------------------
// 2. Suspend deferred during active/incoming call, then auto-suspends
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_suspend_deferred_during_call_then_auto_suspends_on_leave_or_incoming_timeout() {
    let st = HarnessState::new();
    let url = spawn_harness(st.clone()).await;
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        fast_test_config(),
    )
    .unwrap();

    runtime.send_command(CoreCommand::Login {
        server_url: url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
    })
    .await;

    // Part A: Active call defers suspend; LeaveCall in background triggers auto-suspend.
    runtime.send_command(CoreCommand::StartCall {
        chat_id: st.chat_id,
        with_video: false,
    });
    wait_for_snapshot(&runtime, |s| s.active_call.is_some()).await;

    runtime.send_command(CoreCommand::SetAppForeground(false));
    tokio::time::sleep(Duration::from_millis(120)).await;
    let snap = runtime.snapshot();
    assert!(!snap.is_suspended, "active call must defer suspend");
    assert_eq!(snap.ws_state, WsConnectionState::Connected);
    assert_eq!(st.ws_active.load(Ordering::SeqCst), 1);

    runtime.send_command(CoreCommand::LeaveCall);
    let snap = wait_for_snapshot(&runtime, |s| {
        s.active_call.is_none() && s.is_suspended && s.ws_state == WsConnectionState::Disconnected
    })
    .await;
    assert!(snap.is_suspended);
    assert_eq!(snap.ws_state, WsConnectionState::Disconnected);

    // Part B: Incoming call defers suspend; incoming_ring_deadline timeout auto-suspends.
    runtime.send_command(CoreCommand::SetAppForeground(true));
    wait_for_snapshot(&runtime, |s| {
        !s.is_suspended && s.ws_state == WsConnectionState::Connected
    })
    .await;

    let incoming_call = CallSummaryDto {
        id: Uuid::new_v4(),
        chat_id: st.chat_id,
        kind: CallKind::Dm,
        status: CallStatus::Ringing,
        started_by: st.peer_id,
        started_at: Utc::now(),
        participants: vec![CallParticipantDto {
            user_id: st.peer_id,
            state: CallParticipantState::Joined,
            muted: false,
            deafened: false,
            camera_on: false,
            joined_at: Some(Utc::now()),
        }],
    };
    let _ = st.ws_push_tx.send(ServerWsFrame::CallRinging {
        call: Box::new(incoming_call),
    });
    wait_for_snapshot(&runtime, |s| s.incoming_call.is_some()).await;

    runtime.send_command(CoreCommand::SetAppForeground(false));
    let during_ring = runtime.snapshot();
    assert!(
        !during_ring.is_suspended,
        "incoming call must defer suspend"
    );
    assert_eq!(during_ring.ws_state, WsConnectionState::Connected);

    // After ringing_timeout (120ms), on_incoming_timeout clears incoming_call and auto-suspends.
    let after_timeout = wait_for_snapshot(&runtime, |s| {
        s.incoming_call.is_none() && s.is_suspended && s.ws_state == WsConnectionState::Disconnected
    })
    .await;
    assert!(after_timeout.is_suspended);
    assert_eq!(after_timeout.ws_state, WsConnectionState::Disconnected);
}

// ---------------------------------------------------------------------------
// 3. NetworkChanged is a no-op when suspended or logged out
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_network_changed_noop_when_suspended_or_logged_out() {
    let st = HarnessState::new();
    let url = spawn_harness(st.clone()).await;
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        fast_test_config(),
    )
    .unwrap();

    // Logged out: NetworkChanged must not spawn WS.
    runtime.send_command(CoreCommand::NetworkChanged {
        force_reconnect: true,
        transport: rudis_proto::NetworkTransportClass::Unknown,
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(st.ws_ticket_calls.load(Ordering::SeqCst), 0);
    assert_eq!(st.ws_connections.load(Ordering::SeqCst), 0);

    // Login, connect, then suspend.
    runtime.send_command(CoreCommand::Login {
        server_url: url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
    })
    .await;
    runtime.send_command(CoreCommand::SetAppForeground(false));
    wait_for_snapshot(&runtime, |s| {
        s.is_suspended && s.ws_state == WsConnectionState::Disconnected
    })
    .await;

    let tickets_before = st.ws_ticket_calls.load(Ordering::SeqCst);
    let conns_before = st.ws_connections.load(Ordering::SeqCst);
    runtime.send_command(CoreCommand::NetworkChanged {
        force_reconnect: true,
        transport: rudis_proto::NetworkTransportClass::Unknown,
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(st.ws_ticket_calls.load(Ordering::SeqCst), tickets_before);
    assert_eq!(st.ws_connections.load(Ordering::SeqCst), conns_before);
    assert_eq!(runtime.snapshot().ws_state, WsConnectionState::Disconnected);
}

// ---------------------------------------------------------------------------
// 4. Foreground resume & NetworkChanged force_reconnect catch-up
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_foreground_resume_and_network_changed_catchup() {
    let st = HarnessState::new();
    let url = spawn_harness(st.clone()).await;
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        fast_test_config(),
    )
    .unwrap();

    runtime.send_command(CoreCommand::Login {
        server_url: url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
    })
    .await;
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(st.chat_id),
    });
    wait_for_snapshot(&runtime, |s| s.messages.iter().any(|m| m.body == "initial")).await;

    // Go to background -> suspend.
    runtime.send_command(CoreCommand::SetAppForeground(false));
    wait_for_snapshot(&runtime, |s| {
        s.is_suspended && s.ws_state == WsConnectionState::Disconnected
    })
    .await;

    // Server receives a new message while app is suspended.
    st.push_server_message("missed-while-suspended");

    // Foreground resume reconnects WS and catches up missed message via cursor resync.
    runtime.send_command(CoreCommand::SetAppForeground(true));
    let resumed = wait_for_snapshot(&runtime, |s| {
        !s.is_suspended
            && s.ws_state == WsConnectionState::Connected
            && s.messages
                .iter()
                .any(|m| m.body == "missed-while-suspended")
    })
    .await;
    assert!(!resumed.is_suspended);

    // Server receives another message (simulating half-open TCP not delivering frame).
    let conns_before = st.ws_connections.load(Ordering::SeqCst);
    st.push_server_message("missed-before-net-change");

    runtime.send_command(CoreCommand::NetworkChanged {
        force_reconnect: true,
        transport: rudis_proto::NetworkTransportClass::Unknown,
    });
    wait_for_snapshot(&runtime, |s| {
        s.ws_state == WsConnectionState::Connected
            && s.messages
                .iter()
                .any(|m| m.body == "missed-before-net-change")
    })
    .await;
    assert!(
        st.ws_connections.load(Ordering::SeqCst) > conns_before,
        "NetworkChanged(force_reconnect=true) must abort and spawn a fresh WS session"
    );
}

// ---------------------------------------------------------------------------
// 5. Async FIFO outbox drain (retryable only) with in_flight guard & session_epoch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_outbox_async_fifo_drain_retryable_only_with_session_epoch() {
    let st = HarnessState::new();
    let url = spawn_harness(st.clone()).await;
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        fast_test_config(),
    )
    .unwrap();

    runtime.send_command(CoreCommand::Login {
        server_url: url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
    })
    .await;
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(st.chat_id),
    });
    wait_for_snapshot(&runtime, |s| s.selected_chat_id == Some(st.chat_id)).await;

    // Stage 4 DiskOutbox enforces strict per-chat FIFO:
    // 1) A permanent 4xx transitions to Failed(retryable=false) and does NOT block later entries.
    // 2) A retryable 5xx head-of-line entry enters backoff (UI: Failed(retryable=true)) and keeps
    //    subsequent entries in the same chat queued behind it (UI: Sending) until it succeeds.
    {
        let mut behaviors = st.send_behaviors.lock().unwrap();
        behaviors.push(SendBehavior::Fail {
            status: StatusCode::BAD_REQUEST,
            code: ErrorCode::ValidationError,
        });
    }

    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_id,
        body: "perm-4xx".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.outbox.len() == 1
            && s.outbox[0].body == "perm-4xx"
            && matches!(
                s.outbox[0].status,
                OutboxStatus::Failed {
                    retryable: false,
                    ..
                }
            )
    })
    .await;

    {
        let mut behaviors = st.send_behaviors.lock().unwrap();
        behaviors.push(SendBehavior::Fail {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: ErrorCode::InternalError,
        });
    }

    for body in ["first-5xx", "second-5xx"] {
        runtime.send_command(CoreCommand::SendMessage {
            chat_id: st.chat_id,
            body: body.to_string(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
        });
    }

    let failed_snap = wait_for_snapshot(&runtime, |s| {
        s.outbox.len() == 3
            && matches!(
                s.outbox[0].status,
                OutboxStatus::Failed {
                    retryable: false,
                    ..
                }
            )
            && matches!(
                s.outbox[1].status,
                OutboxStatus::Failed {
                    retryable: true,
                    ..
                }
            )
            && matches!(s.outbox[2].status, OutboxStatus::Sending)
    })
    .await;
    assert_eq!(failed_snap.outbox[0].body, "perm-4xx");
    assert_eq!(failed_snap.outbox[1].body, "first-5xx");
    assert_eq!(failed_snap.outbox[2].body, "second-5xx");
    assert!(
        st.received_send_bodies.lock().unwrap().is_empty(),
        "strict per-chat FIFO must not dispatch second-5xx ahead of retryable head first-5xx"
    );

    // Suspend then resume -> triggers async FIFO drain of retryable/queued entries only.
    runtime.send_command(CoreCommand::SetAppForeground(false));
    wait_for_snapshot(&runtime, |s| s.is_suspended).await;
    runtime.send_command(CoreCommand::SetAppForeground(true));

    let drained = wait_for_snapshot(&runtime, |s| {
        s.messages.iter().any(|m| m.body == "first-5xx")
            && s.messages.iter().any(|m| m.body == "second-5xx")
            && s.outbox.len() == 1
    })
    .await;

    assert_eq!(drained.outbox[0].body, "perm-4xx");
    assert!(matches!(
        drained.outbox[0].status,
        OutboxStatus::Failed {
            retryable: false,
            ..
        }
    ));
    assert_eq!(
        *st.received_send_bodies.lock().unwrap(),
        vec!["first-5xx".to_string(), "second-5xx".to_string()],
        "retryable outbox entries must drain in strict FIFO order without retrying 4xx"
    );

    // Session epoch guard: in-flight drain does not block CoreWorker, and Logout discards result.
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    {
        let mut behaviors = st.send_behaviors.lock().unwrap();
        behaviors.push(SendBehavior::Fail {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: ErrorCode::InternalError,
        });
        behaviors.push(SendBehavior::HoldThenOk {
            arrived: arrived.clone(),
            release: release.clone(),
        });
    }

    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_id,
        body: "epoch-msg".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    wait_for_snapshot(&runtime, |s| {
        s.outbox.iter().any(|o| {
            o.body == "epoch-msg"
                && matches!(
                    o.status,
                    OutboxStatus::Failed {
                        retryable: true,
                        ..
                    }
                )
        })
    })
    .await;

    // Trigger async drain via SetAppForeground(true).
    runtime.send_command(CoreCommand::SetAppForeground(true));
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .expect("async outbox drain HTTP request must be in-flight");

    // CoreWorker must handle Logout immediately while HTTP send is still blocked.
    runtime.send_command(CoreCommand::Logout);
    let logged_out = wait_for_snapshot(&runtime, |s| s.auth_phase == AuthPhase::LoggedOut).await;
    assert!(logged_out.outbox.is_empty());
    assert!(logged_out.messages.is_empty());

    // Release the in-flight HTTP response and verify stale session_epoch result is discarded.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let after_release = runtime.snapshot();
    assert_eq!(after_release.auth_phase, AuthPhase::LoggedOut);
    assert!(after_release.messages.is_empty());
    assert!(after_release.outbox.is_empty());
}

// ---------------------------------------------------------------------------
// 6. platform_screen_code! and set_os_version_override
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_platform_screen_code_and_os_version_override() {
    #[cfg(target_os = "linux")]
    let expected_prefix = "lin_";
    #[cfg(target_os = "windows")]
    let expected_prefix = "win_";
    #[cfg(target_os = "macos")]
    let expected_prefix = "mac_";
    #[cfg(target_os = "android")]
    let expected_prefix = "and_";
    #[cfg(not(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "android"
    )))]
    let expected_prefix = "oth_";

    assert!(screen_share_failed_code().starts_with(expected_prefix));
    assert!(screen_audio_fallback_code().starts_with(expected_prefix));
    assert!(screen_degraded_bitrate_code().starts_with(expected_prefix));

    set_os_version_override("Android 15 (API 35)".to_string());
    assert_eq!(detect_os_version(), "Android 15 (API 35)");

    // Negative case: empty / whitespace / control-only strings must not clear or break override.
    set_os_version_override(String::new());
    set_os_version_override("   \t\r\n  ".to_string());
    assert_eq!(detect_os_version(), "Android 15 (API 35)");

    // CoreRuntimeConfig::for_android wires config.os_version through CoreRuntime::with_config.
    let cfg = CoreRuntimeConfig::for_android(
        "Pixel 9".to_string(),
        None,
        "Android 16 (API 36)".to_string(),
    );
    let _runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        cfg,
    )
    .unwrap();
    assert_eq!(detect_os_version(), "Android 16 (API 36)");
}

// ---------------------------------------------------------------------------
// 7. SetAppForeground(true) on Auth screen does not spawn WS or drop warning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_set_foreground_true_on_auth_screen_does_not_spawn_ws() {
    let st = HarnessState::new();
    let url = spawn_harness(st.clone()).await;
    let mut cfg = fast_test_config();
    cfg.default_server_url = Some(url);

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(CorruptedSecretStore),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        cfg,
    )
    .unwrap();

    let initial = wait_for_snapshot(&runtime, |s| {
        s.auth_phase == AuthPhase::LoggedOut
            && s.secret_store_warning.as_deref() == Some(SECRET_STORE_CORRUPTED_WARNING)
    })
    .await;
    assert_eq!(initial.ws_state, WsConnectionState::Disconnected);

    // Suspend on Auth screen must preserve Auth state and Corrupted warning.
    runtime.send_command(CoreCommand::SetAppForeground(false));
    let suspended = wait_for_snapshot(&runtime, |s| s.is_suspended).await;
    assert_eq!(suspended.auth_phase, AuthPhase::LoggedOut);
    assert_eq!(
        suspended.secret_store_warning.as_deref(),
        Some(SECRET_STORE_CORRUPTED_WARNING)
    );

    // Resume on Auth screen must NOT spawn WS and must keep Auth state intact.
    runtime.send_command(CoreCommand::SetAppForeground(true));
    let resumed = wait_for_snapshot(&runtime, |s| !s.is_suspended).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(resumed.auth_phase, AuthPhase::LoggedOut);
    assert_eq!(resumed.ws_state, WsConnectionState::Disconnected);
    assert_eq!(
        resumed.secret_store_warning.as_deref(),
        Some(SECRET_STORE_CORRUPTED_WARNING)
    );
    assert_eq!(st.ws_ticket_calls.load(Ordering::SeqCst), 0);
    assert_eq!(st.ws_connections.load(Ordering::SeqCst), 0);
}
