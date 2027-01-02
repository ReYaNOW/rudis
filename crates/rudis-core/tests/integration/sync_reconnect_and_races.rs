//! Cross-OS unmocked integration tests exercising real `CoreRuntime` (`HttpClient` +
//! `WsSyncClient`) against a real loopback `axum` HTTP + WebSocket server.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AppState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime, CoreRuntimeConfig,
    CountingUiWaker, HttpClient, InMemorySecretStore, InMemoryStorage, MockMediaEngine,
    NoopNotificationSink, SessionTokens, WsConnectionState, WsSyncClient, WsSyncEvent,
};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, ChatDto, ChatKind, ChatMemberDto, ChatMemberRole,
    ChatSyncSummary, ClientWsFrame, ErrorCode, MarkReadRequest, MarkReadResponse, MessageDto,
    MessagesPageResponse, RefreshRequest, SendMessageRequest, ServerWsFrame, UserDto, UserKind,
    UserSummaryDto, WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Loopback HTTP + WebSocket test server
// ---------------------------------------------------------------------------

enum WsServerAction {
    Send(ServerWsFrame),
    ForceDrop,
}

#[derive(Clone, Debug)]
struct HelloRecord {
    ticket: String,
    cursors: BTreeMap<Uuid, i64>,
}

struct ServerState {
    access_token: String,
    refresh_token: String,
    messages: Vec<MessageDto>,
    last_event_seq: i64,
    last_read_seq: i64,
    unread_count: u64,
    ws_tx: Option<mpsc::UnboundedSender<WsServerAction>>,
    hellos: Vec<HelloRecord>,
}

struct LoopbackSyncServer {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat_id: Uuid,
    state: Mutex<ServerState>,
    ws_ticket_hits: AtomicUsize,
    messages_get_hits: AtomicUsize,
    send_message_hits: AtomicUsize,
    refresh_hits: AtomicUsize,
    unauthorized_hits: AtomicUsize,
}

impl LoopbackSyncServer {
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
                messages: Vec::new(),
                last_event_seq: 0,
                last_read_seq: 0,
                unread_count: 0,
                ws_tx: None,
                hellos: Vec::new(),
            }),
            ws_ticket_hits: AtomicUsize::new(0),
            messages_get_hits: AtomicUsize::new(0),
            send_message_hits: AtomicUsize::new(0),
            refresh_hits: AtomicUsize::new(0),
            unauthorized_hits: AtomicUsize::new(0),
        }
    }

    fn build_chat_dto(&self) -> ChatDto {
        let guard = self.state.lock().unwrap();
        let last_msg_seq = guard.messages.last().map_or(0, |m| m.seq);
        let last_message = guard.messages.last().cloned().map(Box::new);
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
            last_msg_seq,
            last_event_seq: guard.last_event_seq,
            last_read_seq: guard.last_read_seq,
            unread_count: guard.unread_count,
            muted_until: None,
            last_message: last_message.map(|m| *m),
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
            self.unauthorized_hits.fetch_add(1, Ordering::SeqCst);
            Err((
                StatusCode::UNAUTHORIZED,
                Json(ApiError::new(
                    ErrorCode::Unauthorized,
                    "access token expired",
                )),
            )
                .into_response())
        }
    }

    fn expire_access_token(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.access_token = "expired-placeholder-until-refresh".to_string();
    }

    fn record_message(&self, msg: MessageDto, event_seq: i64) {
        let mut guard = self.state.lock().unwrap();
        guard.messages.push(msg);
        if event_seq > guard.last_event_seq {
            guard.last_event_seq = event_seq;
        }
    }

    fn push_ws(&self, frame: ServerWsFrame) {
        if let Some(tx) = self.state.lock().unwrap().ws_tx.as_ref() {
            let _ = tx.send(WsServerAction::Send(frame));
        }
    }

    fn force_drop_ws(&self) {
        if let Some(tx) = self.state.lock().unwrap().ws_tx.as_ref() {
            let _ = tx.send(WsServerAction::ForceDrop);
        }
    }

    fn hellos(&self) -> Vec<HelloRecord> {
        self.state.lock().unwrap().hellos.clone()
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

fn make_message(chat_id: Uuid, sender_id: Uuid, seq: i64, body: &str) -> MessageDto {
    MessageDto {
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
    }
}

async fn handle_login(State(st): State<Arc<LoopbackSyncServer>>) -> Response {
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

async fn handle_refresh(
    State(st): State<Arc<LoopbackSyncServer>>,
    Json(req): Json<RefreshRequest>,
) -> Response {
    let mut guard = st.state.lock().unwrap();
    if req.refresh_token != guard.refresh_token {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ApiError::new(
                ErrorCode::SessionRevoked,
                "invalid refresh token",
            )),
        )
            .into_response();
    }
    let next_gen = st.refresh_hits.fetch_add(1, Ordering::SeqCst) + 2;
    let next_access = format!("access-{next_gen}");
    let next_refresh = format!("refresh-{next_gen}");
    guard.access_token = next_access.clone();
    guard.refresh_token = next_refresh.clone();
    (
        StatusCode::OK,
        Json(AuthTokensDto {
            access_token: next_access,
            refresh_token: next_refresh,
            expires_in_secs: 900,
            session_id: st.session_id,
        }),
    )
        .into_response()
}

async fn handle_users(headers: HeaderMap, State(st): State<Arc<LoopbackSyncServer>>) -> Response {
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

async fn handle_chats(headers: HeaderMap, State(st): State<Arc<LoopbackSyncServer>>) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    (StatusCode::OK, Json(vec![st.build_chat_dto()])).into_response()
}

async fn handle_get_messages(
    headers: HeaderMap,
    Path(chat_id): Path<Uuid>,
    State(st): State<Arc<LoopbackSyncServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    st.messages_get_hits.fetch_add(1, Ordering::SeqCst);
    let messages = if chat_id == st.chat_id {
        st.state.lock().unwrap().messages.clone()
    } else {
        Vec::new()
    };
    (
        StatusCode::OK,
        Json(MessagesPageResponse {
            messages,
            has_more_before: false,
            has_more_after: false,
        }),
    )
        .into_response()
}

async fn handle_send_message(
    headers: HeaderMap,
    Path(chat_id): Path<Uuid>,
    State(st): State<Arc<LoopbackSyncServer>>,
    Json(req): Json<SendMessageRequest>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    st.send_message_hits.fetch_add(1, Ordering::SeqCst);
    let mut guard = st.state.lock().unwrap();
    let next_seq = guard.messages.last().map_or(1, |m| m.seq + 1);
    let next_event_seq = guard.last_event_seq + 1;
    let msg = MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq: next_seq,
        sender_id: st.me.id,
        client_msg_id: req.client_msg_id,
        reply_to_id: req.reply_to_id,
        body: req.body,
        attachments: Vec::new(),
        reactions: Vec::new(),
        created_at: Utc::now(),
        edited_at: None,
        deleted_at: None,
    };
    guard.messages.push(msg.clone());
    guard.last_event_seq = next_event_seq;
    (StatusCode::OK, Json(msg)).into_response()
}

async fn handle_mark_read(
    headers: HeaderMap,
    Path(chat_id): Path<Uuid>,
    State(st): State<Arc<LoopbackSyncServer>>,
    Json(req): Json<MarkReadRequest>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    let mut guard = st.state.lock().unwrap();
    guard.last_read_seq = guard.last_read_seq.max(req.last_read_seq);
    guard.unread_count = 0;
    (
        StatusCode::OK,
        Json(MarkReadResponse {
            chat_id,
            last_read_seq: guard.last_read_seq,
            unread_count: 0,
        }),
    )
        .into_response()
}

async fn handle_ws_ticket(
    headers: HeaderMap,
    State(st): State<Arc<LoopbackSyncServer>>,
) -> Response {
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

async fn handle_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<LoopbackSyncServer>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| drive_ws(socket, st))
}

async fn drive_ws(mut socket: WebSocket, st: Arc<LoopbackSyncServer>) {
    let mut rx = loop {
        let Some(Ok(msg)) = socket.recv().await else {
            return;
        };
        if let AxumWsMessage::Text(txt) = msg
            && let Ok(ClientWsFrame::Hello {
                ticket, cursors, ..
            }) = serde_json::from_str::<ClientWsFrame>(&txt)
        {
            let (tx, rx) = mpsc::unbounded_channel();
            let ack = {
                let mut guard = st.state.lock().unwrap();
                let client_cursor = cursors.get(&st.chat_id).copied().unwrap_or(0);
                let resync_required = guard.last_event_seq > client_cursor;
                let last_msg_seq = guard.messages.last().map_or(0, |m| m.seq);
                guard.hellos.push(HelloRecord { ticket, cursors });
                guard.ws_tx = Some(tx);
                ServerWsFrame::HelloAck {
                    chats: vec![ChatSyncSummary {
                        chat_id: st.chat_id,
                        last_event_seq: guard.last_event_seq,
                        last_msg_seq,
                        unread_count: guard.unread_count,
                        resync_required,
                    }],
                    online_user_ids: vec![st.me.id, st.peer.id],
                    active_calls: Vec::new(),
                    negotiated_capabilities: Vec::new(),
                }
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
            action = rx.recv() => {
                match action {
                    Some(WsServerAction::Send(frame)) => {
                        let payload = serde_json::to_string(&frame).unwrap();
                        if socket.send(AxumWsMessage::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(WsServerAction::ForceDrop) | None => {
                        break;
                    }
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

async fn spawn_harness() -> (
    CoreRuntime,
    Arc<LoopbackSyncServer>,
    Arc<InMemorySecretStore>,
) {
    let server = Arc::new(LoopbackSyncServer::new());
    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/auth/refresh", post(handle_refresh))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route(
            "/api/v1/chats/{chat_id}/messages",
            get(handle_get_messages).post(handle_send_message),
        )
        .route("/api/v1/chats/{chat_id}/read", post(handle_mark_read))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .with_state(Arc::clone(&server));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let server_url = format!("http://{addr}");

    let secret_store = Arc::new(InMemorySecretStore::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::clone(&secret_store) as Arc<dyn rudis_core::traits::SecretStore>,
        Arc::new(MockMediaEngine::new()),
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

    (runtime, server, secret_store)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_disconnect_auto_reconnects_and_resyncs_without_duplicates() {
    let (runtime, server, _secret_store) = spawn_harness().await;
    let chat_id = server.chat_id;

    // 1. Deliver live message M1 over the initial WebSocket connection.
    let m1 = make_message(chat_id, server.peer.id, 1, "live M1");
    server.record_message(m1.clone(), 1);
    server.push_ws(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(m1.clone()),
    });

    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().messages.iter().any(|m| m.id == m1.id)
    })
    .await;

    // 2. Append M2 on the server while forcing the active WS connection to drop.
    let m2 = make_message(chat_id, server.peer.id, 2, "offline M2");
    server.record_message(m2.clone(), 2);
    server.force_drop_ws();

    // 3. CoreRuntime must fetch a new WS ticket, reconnect, resync history, and hold [M1, M2].
    wait_until(Duration::from_secs(5), || {
        let snap = runtime.snapshot();
        snap.ws_state == WsConnectionState::Connected
            && server.hellos().len() >= 2
            && snap.messages.len() == 2
            && snap.messages[0].id == m1.id
            && snap.messages[1].id == m2.id
    })
    .await;

    let hellos = server.hellos();
    assert!(
        server.ws_ticket_hits.load(Ordering::SeqCst) >= 2,
        "reconnect must request a fresh WS ticket"
    );
    assert_ne!(
        hellos[0].ticket, hellos[1].ticket,
        "reconnected Hello must use a new WS ticket"
    );
    assert_eq!(
        hellos[1].cursors.get(&chat_id).copied(),
        Some(1),
        "reconnected Hello must advertise cursor from M1"
    );

    let snap = runtime.snapshot();
    let ids: Vec<Uuid> = snap.messages.iter().map(|m| m.id).collect();
    let bodies: Vec<&str> = snap.messages.iter().map(|m| m.body.as_str()).collect();
    assert_eq!(
        ids,
        vec![m1.id, m2.id],
        "must contain [M1, M2] with no dupes"
    );
    assert_eq!(bodies, vec!["live M1", "offline M2"]);

    // 4. Verify live frames continue flowing over the reconnected WS session.
    let m3 = make_message(chat_id, server.peer.id, 3, "post-reconnect M3");
    server.record_message(m3.clone(), 3);
    server.push_ws(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 3,
        message: Box::new(m3.clone()),
    });
    wait_until(Duration::from_secs(5), || {
        let snap = runtime.snapshot();
        snap.messages.len() == 3 && snap.messages[2].id == m3.id
    })
    .await;
}

#[tokio::test]
async fn ws_duplicate_and_out_of_order_events_keep_messages_and_unread_consistent() {
    let (runtime, server, _secret_store) = spawn_harness().await;
    let chat_id = server.chat_id;

    // 1. Send M1 and wait for it to land.
    let m1 = make_message(chat_id, server.peer.id, 1, "first message");
    server.record_message(m1.clone(), 1);
    server.push_ws(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(m1.clone()),
    });
    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().messages.len() == 1
    })
    .await;

    // 2. Push duplicate M1, MessageEdited for unknown ID, MessageDeleted for unknown ID, then M2.
    server.push_ws(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 2,
        message: Box::new(m1.clone()),
    });
    server.push_ws(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 3,
        message_id: Uuid::new_v4(),
        body: "ghost edit".to_string(),
        edited_at: Utc::now(),
    });
    server.push_ws(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 4,
        message_id: Uuid::new_v4(),
        deleted_at: Utc::now(),
    });

    let m2 = make_message(chat_id, server.peer.id, 2, "second message");
    server.record_message(m2.clone(), 5);
    server.push_ws(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 5,
        message: Box::new(m2.clone()),
    });

    wait_until(Duration::from_secs(5), || {
        runtime.snapshot().messages.iter().any(|m| m.id == m2.id)
    })
    .await;

    let snap = runtime.snapshot();
    assert_eq!(
        snap.messages.len(),
        2,
        "duplicate M1 and unknown edit/delete must not add or drop messages"
    );
    assert_eq!(snap.messages[0].id, m1.id);
    assert_eq!(snap.messages[0].body, "first message");
    assert_eq!(snap.messages[1].id, m2.id);
    assert_eq!(snap.messages[1].body, "second message");
    let chat = snap
        .chats
        .iter()
        .find(|c| c.id == chat_id)
        .expect("chat summary present");
    assert_eq!(
        chat.unread_count, 2,
        "duplicate MessageCreated must not double-increment unread_count"
    );

    // 3. Edit M2, then delete M2 over live WS.
    server.push_ws(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 6,
        message_id: m2.id,
        body: "second message edited".to_string(),
        edited_at: Utc::now(),
    });
    wait_until(Duration::from_secs(5), || {
        runtime
            .snapshot()
            .messages
            .iter()
            .find(|m| m.id == m2.id)
            .is_some_and(|m| m.body == "second message edited" && m.edited_at.is_some())
    })
    .await;

    server.push_ws(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 7,
        message_id: m2.id,
        deleted_at: Utc::now(),
    });
    wait_until(Duration::from_secs(5), || {
        runtime
            .snapshot()
            .messages
            .iter()
            .find(|m| m.id == m2.id)
            .is_some_and(|m| m.deleted_at.is_some())
    })
    .await;

    let final_snap = runtime.snapshot();
    assert_eq!(final_snap.messages.len(), 2);
    assert_eq!(final_snap.messages[0].id, m1.id);
    assert_eq!(final_snap.messages[0].body, "first message");
    assert_eq!(final_snap.messages[1].id, m2.id);
    assert!(
        final_snap.messages[1].body.is_empty(),
        "deleted message body must be cleared"
    );
    assert!(final_snap.messages[1].deleted_at.is_some());
    let final_chat = final_snap
        .chats
        .iter()
        .find(|c| c.id == chat_id)
        .expect("chat summary present");
    assert_eq!(final_chat.unread_count, 1);
    assert_eq!(final_snap.auth_phase, AuthPhase::Authenticated);
    assert_eq!(final_snap.ws_state, WsConnectionState::Connected);
}

#[tokio::test]
async fn http_401_triggers_single_flight_token_refresh_and_retries_request() {
    let (runtime, server, secret_store) = spawn_harness().await;
    let chat_id = server.chat_id;

    // Expire access-1 on the server so the next authenticated HTTP requests receive 401.
    server.expire_access_token();

    // Trigger both an authenticated SendMessage and a WS reconnect (POST /ws-ticket)
    // while access-1 is expired to exercise transparent single-flight token refresh.
    server.force_drop_ws();
    runtime.send_command(CoreCommand::SendMessage {
        chat_id,
        body: "delivered after 401 refresh".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });

    wait_until(Duration::from_secs(5), || {
        let snap = runtime.snapshot();
        let msg_delivered = snap
            .messages
            .iter()
            .any(|m| m.body == "delivered after 401 refresh")
            && snap.outbox.is_empty();
        let secret_rotated = AppState::load_stored_session(secret_store.as_ref())
            .is_some_and(|s| s.refresh_token == "refresh-2");
        msg_delivered
            && secret_rotated
            && snap.ws_state == WsConnectionState::Connected
            && server.hellos().len() >= 2
    })
    .await;

    assert!(
        server.unauthorized_hits.load(Ordering::SeqCst) >= 1,
        "at least one request must have hit 401 before refresh"
    );
    assert_eq!(
        server.refresh_hits.load(Ordering::SeqCst),
        1,
        "single-flight refresh must call POST /auth/refresh exactly once"
    );
    assert_eq!(
        server.send_message_hits.load(Ordering::SeqCst),
        1,
        "POST /messages must succeed on retry after refresh"
    );
    let snap = runtime.snapshot();
    assert_eq!(snap.auth_phase, AuthPhase::Authenticated);
    assert_eq!(snap.messages.len(), 1);
    assert_eq!(snap.messages[0].body, "delivered after 401 refresh");
}

#[tokio::test]
async fn ws_pending_outbound_frame_survives_session_drop_and_delivers_after_reconnect() {
    struct DropOnceWsState {
        ticket_hits: AtomicUsize,
        conn_count: AtomicUsize,
        conn1_closed: AtomicBool,
        received_on_conn2: Mutex<Vec<ClientWsFrame>>,
    }

    async fn ticket_handler(State(st): State<Arc<DropOnceWsState>>) -> Response {
        let n = st.ticket_hits.fetch_add(1, Ordering::SeqCst) + 1;
        (
            StatusCode::OK,
            Json(WsTicketResponse {
                ticket: format!("drop-once-ticket-{n}"),
                expires_in_secs: 30,
            }),
        )
            .into_response()
    }

    async fn ws_handler(
        ws: WebSocketUpgrade,
        State(st): State<Arc<DropOnceWsState>>,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |mut socket| async move {
            let conn_idx = st.conn_count.fetch_add(1, Ordering::SeqCst) + 1;

            // Wait for client Hello on this connection.
            loop {
                let Some(Ok(msg)) = socket.recv().await else {
                    return;
                };
                if let AxumWsMessage::Text(txt) = msg
                    && matches!(
                        serde_json::from_str::<ClientWsFrame>(&txt),
                        Ok(ClientWsFrame::Hello { .. })
                    )
                {
                    let ack = ServerWsFrame::HelloAck {
                        chats: Vec::new(),
                        online_user_ids: Vec::new(),
                        active_calls: Vec::new(),
                        negotiated_capabilities: Vec::new(),
                    };
                    let ack_json = serde_json::to_string(&ack).unwrap();
                    if socket
                        .send(AxumWsMessage::Text(ack_json.into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    break;
                }
            }

            if conn_idx == 1 {
                // Immediately close connection #1 right after HelloAck.
                let _ = socket.send(AxumWsMessage::Close(None)).await;
                drop(socket);
                st.conn1_closed.store(true, Ordering::SeqCst);
                return;
            }

            while let Some(Ok(msg)) = socket.recv().await {
                match msg {
                    AxumWsMessage::Text(txt) => {
                        if let Ok(frame) = serde_json::from_str::<ClientWsFrame>(&txt) {
                            st.received_on_conn2.lock().unwrap().push(frame);
                        }
                    }
                    AxumWsMessage::Close(_) => break,
                    _ => {}
                }
            }
        })
    }

    let state = Arc::new(DropOnceWsState {
        ticket_hits: AtomicUsize::new(0),
        conn_count: AtomicUsize::new(0),
        conn1_closed: AtomicBool::new(false),
        received_on_conn2: Mutex::new(Vec::new()),
    });

    let app = Router::new()
        .route("/api/v1/ws-ticket", post(ticket_handler))
        .route("/api/v1/ws", get(ws_handler))
        .with_state(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let http = HttpClient::new(&format!("http://{addr}")).unwrap();
    http.set_tokens(Some(SessionTokens {
        access_token: "test-access".to_string(),
        refresh_token: "test-refresh".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 900,
    }))
    .await;

    let ws_client = WsSyncClient::new(http).with_backoff(BackoffPolicy {
        base_ms: 20,
        max_ms: 60,
        jitter_ratio: 0.0,
    });
    let (handle, mut events) = ws_client.spawn(BTreeMap::new());

    // Wait for initial HelloAck / Connected on connection #1 and server-side close.
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = events.recv().await {
            if matches!(ev, WsSyncEvent::StateChanged(WsConnectionState::Connected)) {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for initial Connected");
    wait_until(Duration::from_secs(5), || {
        state.conn1_closed.load(Ordering::SeqCst)
    })
    .await;

    let call_id = Uuid::new_v4();
    assert!(handle.send_call_peer_telemetry(call_id, 42, Some(-350), Some(1000)));

    wait_until(Duration::from_secs(5), || {
        state.received_on_conn2.lock().unwrap().iter().any(|frame| {
            matches!(
                frame,
                ClientWsFrame::CallPeerTelemetry {
                    call_id: cid,
                    rtt_ms: 42,
                    vad_threshold_db_tenths: Some(-350),
                    mic_gain_permille: Some(1000),
                } if *cid == call_id
            )
        })
    })
    .await;

    assert!(
        state.conn_count.load(Ordering::SeqCst) >= 2,
        "client must have reconnected on a second WS session"
    );

    handle.stop();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = events.recv().await {
            if matches!(
                ev,
                WsSyncEvent::StateChanged(WsConnectionState::Disconnected)
            ) {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for Disconnected after stop");
}
