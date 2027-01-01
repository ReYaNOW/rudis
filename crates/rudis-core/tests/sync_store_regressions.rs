use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AppState, AppStateSnapshot, AuthPhase, BackoffPolicy, CoreCommand, CoreRuntime,
    CoreRuntimeConfig, CountingUiWaker, HttpClient, HttpError, InMemorySecretStore,
    InMemoryStorage, MockMediaEngine, NoopNotificationSink, OutboxEntry, SESSION_SECRET_KEY,
    SecretStore, SessionTokens, StoredSession, WsConnectionState, WsSyncEvent,
};
use rudis_proto::{
    ApiError, AttachmentDto, AttachmentKind, AttachmentUploadMode, AuthTokensDto, ChatDto,
    ChatKind, ChatMemberDto, ChatMemberRole, ChatSyncSummary, ErrorCode, LogoutRequest,
    MarkReadRequest, MarkReadResponse, MessageDto, MessagesPageResponse, RefreshRequest,
    SendMessageRequest, ServerWsFrame, UserDto, UserKind,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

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

fn make_chat_dto(
    id: Uuid,
    title: &str,
    last_msg_seq: i64,
    last_read_seq: i64,
    unread_count: u64,
    user_id: Uuid,
) -> ChatDto {
    ChatDto {
        id,
        kind: ChatKind::Group,
        title: Some(title.to_string()),
        members: vec![ChatMemberDto {
            user_id,
            username: Some("alice".to_string()),
            display_name: "Alice".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Owner,
            online: true,
            joined_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }],
        last_msg_seq,
        last_event_seq: last_msg_seq,
        last_read_seq,
        unread_count,
        muted_until: None,
        last_message: None,
        active_call: None,
        created_at: Utc::now(),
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

#[test]
fn hello_ack_replay_does_not_double_count_unread() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_chat_dto(chat_id, "General", 5, 5, 0, alice_id)]);

    // Reconnect: server reports 2 unread messages (seq 6 and 7) already reflected in unread_count.
    state.apply_ws_sync_event(WsSyncEvent::HelloAck {
        chats: vec![ChatSyncSummary {
            chat_id,
            last_msg_seq: 7,
            last_event_seq: 7,
            unread_count: 2,
            resync_required: false,
        }],
        online_user_ids: Vec::new(),
        active_calls: Vec::new(),
        removed_chat_ids: Vec::new(),
        resync_chat_ids: Vec::new(),
    });

    assert_eq!(state.chats[&chat_id].unread_count, 2);
    assert_eq!(state.chats[&chat_id].last_msg_seq, 7);

    // Server replays missed MessageCreated frames for seq 6 and seq 7.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 6,
        message: Box::new(make_message(chat_id, bob_id, 6, "missed 1")),
    }));
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 7,
        message: Box::new(make_message(chat_id, bob_id, 7, "missed 2")),
    }));

    assert_eq!(
        state.chats[&chat_id].unread_count, 2,
        "replayed messages up to HelloAck.last_msg_seq must not double-count unread_count"
    );
    assert_eq!(state.messages_by_chat[&chat_id].len(), 2);
    assert_eq!(
        state.chats[&chat_id].last_message_preview.as_deref(),
        Some("missed 2")
    );

    // A genuinely new live message past last_msg_seq must increment unread_count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 8,
        message: Box::new(make_message(chat_id, bob_id, 8, "live 3")),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 3);
    assert_eq!(state.chats[&chat_id].last_msg_seq, 8);

    // Own message past last_msg_seq must not increment unread_count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 9,
        message: Box::new(make_message(chat_id, alice_id, 9, "own reply")),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 3);
    assert_eq!(state.chats[&chat_id].last_msg_seq, 9);

    // Resync page replacement must preserve unread_count.
    state.apply_ws_sync_event(WsSyncEvent::MessagesResynced {
        chat_id,
        synced_event_seq: 9,
        page: MessagesPageResponse {
            messages: vec![make_message(chat_id, bob_id, 8, "live 3")],
            has_more_before: false,
            has_more_after: false,
        },
    });
    assert_eq!(state.chats[&chat_id].unread_count, 3);
}

#[derive(Clone)]
struct RefreshRaceState {
    refresh_entered: Arc<Notify>,
    release_refresh: Arc<Notify>,
    fail_refresh: bool,
}

async fn refresh_handler(
    State(state): State<RefreshRaceState>,
) -> (StatusCode, Json<serde_json::Value>) {
    state.refresh_entered.notify_one();
    state.release_refresh.notified().await;

    if state.fail_refresh {
        let err = ApiError::new(ErrorCode::Unauthorized, "refresh revoked");
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::to_value(err).expect("serialize ApiError")),
        );
    }

    let tokens = AuthTokensDto {
        access_token: "access-resurrected".to_string(),
        refresh_token: "refresh-resurrected".to_string(),
        expires_in_secs: 900,
        session_id: Uuid::new_v4(),
    };
    (
        StatusCode::OK,
        Json(serde_json::to_value(tokens).expect("serialize AuthTokensDto")),
    )
}

async fn logout_handler() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn spawn_race_server(state: RefreshRaceState) -> String {
    let app = Router::new()
        .route("/api/v1/auth/refresh", post(refresh_handler))
        .route("/api/v1/auth/logout", post(logout_handler))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn logout_during_inflight_refresh_does_not_resurrect_tokens() {
    let refresh_entered = Arc::new(Notify::new());
    let release_refresh = Arc::new(Notify::new());
    let server_url = spawn_race_server(RefreshRaceState {
        refresh_entered: Arc::clone(&refresh_entered),
        release_refresh: Arc::clone(&release_refresh),
        fail_refresh: false,
    })
    .await;

    let client = HttpClient::new(&server_url).expect("create client");
    client
        .set_tokens(Some(SessionTokens {
            access_token: "access-old".to_string(),
            refresh_token: "refresh-old".to_string(),
            expires_in_secs: 900,
            session_id: Uuid::new_v4(),
        }))
        .await;

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_clone = Arc::clone(&hook_calls);
    client
        .set_token_refresh_hook(Some(Arc::new(move |_| {
            hook_calls_clone.fetch_add(1, Ordering::SeqCst);
        })))
        .await;

    let refresh_client = client.clone();
    let refresh_task =
        tokio::spawn(async move { refresh_client.refresh_with_token("refresh-old").await });

    tokio::time::timeout(Duration::from_secs(5), refresh_entered.notified())
        .await
        .expect("refresh request should reach server");

    client.logout().await.expect("logout succeeds");
    release_refresh.notify_one();

    let refresh_res = tokio::time::timeout(Duration::from_secs(5), refresh_task)
        .await
        .expect("refresh task should complete")
        .expect("refresh task should not panic");

    assert!(
        matches!(refresh_res, Err(HttpError::NoSession)),
        "expected Err(HttpError::NoSession), got {refresh_res:?}"
    );
    assert!(
        client.tokens().await.is_none(),
        "in-flight refresh must not resurrect tokens after logout"
    );
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        0,
        "on_token_refresh hook must not fire when epoch changed"
    );
}

#[tokio::test]
async fn relogin_during_inflight_failed_refresh_does_not_wipe_new_tokens() {
    let refresh_entered = Arc::new(Notify::new());
    let release_refresh = Arc::new(Notify::new());
    let server_url = spawn_race_server(RefreshRaceState {
        refresh_entered: Arc::clone(&refresh_entered),
        release_refresh: Arc::clone(&release_refresh),
        fail_refresh: true,
    })
    .await;

    let client = HttpClient::new(&server_url).expect("create client");
    client
        .set_tokens(Some(SessionTokens {
            access_token: "access-old".to_string(),
            refresh_token: "refresh-old".to_string(),
            expires_in_secs: 900,
            session_id: Uuid::new_v4(),
        }))
        .await;

    let refresh_client = client.clone();
    let refresh_task =
        tokio::spawn(async move { refresh_client.refresh_with_token("refresh-old").await });

    tokio::time::timeout(Duration::from_secs(5), refresh_entered.notified())
        .await
        .expect("refresh request should reach server");

    let new_tokens = SessionTokens {
        access_token: "access-new-session".to_string(),
        refresh_token: "refresh-new-session".to_string(),
        expires_in_secs: 900,
        session_id: Uuid::new_v4(),
    };
    client.set_tokens(Some(new_tokens.clone())).await;
    release_refresh.notify_one();

    let refresh_res = tokio::time::timeout(Duration::from_secs(5), refresh_task)
        .await
        .expect("refresh task should complete")
        .expect("refresh task should not panic");

    assert!(refresh_res.is_err());
    assert_eq!(
        client.tokens().await,
        Some(new_tokens),
        "failed stale refresh must not clear tokens installed by a newer epoch"
    );
}

#[test]
fn upsert_message_does_not_overwrite_different_sender_with_same_client_msg_id() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let shared_client_msg_id = Uuid::new_v4();
    let outbox_client_msg_id = Uuid::new_v4();

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_chat_dto(chat_id, "General", 0, 0, 0, alice_id)]);

    let mut alice_msg = make_message(chat_id, alice_id, 1, "alice message");
    alice_msg.client_msg_id = shared_client_msg_id;
    let mut bob_msg = make_message(chat_id, bob_id, 2, "bob message");
    bob_msg.client_msg_id = shared_client_msg_id;

    state.apply_server_ws_frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(alice_msg),
    });
    state.apply_server_ws_frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 2,
        message: Box::new(bob_msg),
    });

    let msgs = &state.messages_by_chat[&chat_id];
    assert_eq!(
        msgs.len(),
        2,
        "different sender with same client_msg_id must not overwrite existing message"
    );
    assert_eq!(msgs[0].sender_id, alice_id);
    assert_eq!(msgs[0].body, "alice message");
    assert_eq!(msgs[1].sender_id, bob_id);
    assert_eq!(msgs[1].body, "bob message");

    // Another user reusing an outbox client_msg_id must not remove our pending outbox entry.
    state.enqueue_outbox(OutboxEntry::new(
        outbox_client_msg_id,
        chat_id,
        "my pending".to_string(),
        None,
        Vec::new(),
    ));
    let mut bob_collision = make_message(chat_id, bob_id, 3, "bob collision");
    bob_collision.client_msg_id = outbox_client_msg_id;
    state.apply_server_ws_frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 3,
        message: Box::new(bob_collision),
    });
    assert_eq!(
        state.outbox.len(),
        1,
        "other user's message must not clear our outbox entry"
    );
}

#[test]
fn history_loaded_chats_tracks_replace_remove_and_clear_only() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let secret_store = InMemorySecretStore::new();

    let mut state = AppState::default();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    state.replace_chats(vec![make_chat_dto(chat_id, "General", 5, 5, 0, alice_id)]);

    // WS MessageCreated populates messages_by_chat but must NOT mark history as loaded.
    state.apply_server_ws_frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 6,
        message: Box::new(make_message(chat_id, bob_id, 6, "live msg")),
    });
    assert!(state.messages_by_chat.contains_key(&chat_id));
    assert!(!state.history_loaded_chats.contains(&chat_id));

    state.replace_chat_messages(
        chat_id,
        MessagesPageResponse {
            messages: vec![make_message(chat_id, bob_id, 6, "live msg")],
            has_more_before: true,
            has_more_after: false,
        },
    );
    assert!(state.history_loaded_chats.contains(&chat_id));

    state.remove_chat(chat_id);
    assert!(!state.history_loaded_chats.contains(&chat_id));

    state.replace_chat_messages(
        chat_id,
        MessagesPageResponse {
            messages: Vec::new(),
            has_more_before: false,
            has_more_after: false,
        },
    );
    assert!(state.history_loaded_chats.contains(&chat_id));

    state.clear_local_session(&secret_store);
    assert!(state.history_loaded_chats.is_empty());
}

#[derive(Clone)]
struct LogoutRefreshState {
    logout_calls: Arc<AtomicUsize>,
    refresh_calls: Arc<AtomicUsize>,
}

async fn logout_with_expired_access(
    State(state): State<LogoutRefreshState>,
    headers: HeaderMap,
    Json(req): Json<LogoutRequest>,
) -> StatusCode {
    state.logout_calls.fetch_add(1, Ordering::SeqCst);
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if auth == Some("Bearer access-fresh") && req.refresh_token.as_deref() == Some("refresh-fresh")
    {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::UNAUTHORIZED
    }
}

async fn refresh_for_logout(
    State(state): State<LogoutRefreshState>,
    Json(req): Json<RefreshRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    state.refresh_calls.fetch_add(1, Ordering::SeqCst);
    if req.refresh_token != "refresh-old" {
        let err = ApiError::new(ErrorCode::Unauthorized, "bad refresh");
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::to_value(err).expect("serialize ApiError")),
        );
    }
    let tokens = AuthTokensDto {
        access_token: "access-fresh".to_string(),
        refresh_token: "refresh-fresh".to_string(),
        expires_in_secs: 900,
        session_id: Uuid::new_v4(),
    };
    (
        StatusCode::OK,
        Json(serde_json::to_value(tokens).expect("serialize AuthTokensDto")),
    )
}

#[tokio::test]
async fn logout_refreshes_expired_access_token_and_retries_once() {
    let state = LogoutRefreshState {
        logout_calls: Arc::new(AtomicUsize::new(0)),
        refresh_calls: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/api/v1/auth/logout", post(logout_with_expired_access))
        .route("/api/v1/auth/refresh", post(refresh_for_logout))
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = HttpClient::new(&format!("http://{addr}")).expect("create client");
    client
        .set_tokens(Some(SessionTokens {
            access_token: "access-expired".to_string(),
            refresh_token: "refresh-old".to_string(),
            expires_in_secs: 900,
            session_id: Uuid::new_v4(),
        }))
        .await;

    client
        .logout()
        .await
        .expect("logout should succeed after refreshing expired access token");

    assert_eq!(state.logout_calls.load(Ordering::SeqCst), 2);
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    assert!(
        client.tokens().await.is_none(),
        "local tokens must remain cleared after logout refresh retry"
    );
}

#[derive(Clone, Copy)]
enum RefreshOutcome {
    Ok,
    Unauthorized,
    TransientError,
}

#[derive(Clone, Copy)]
enum MessagesOutcome {
    Ok,
    ServerError,
    UnauthorizedOnceThenOk,
}

#[derive(Clone)]
struct RuntimeMockState {
    user: UserDto,
    chats: Vec<ChatDto>,
    history_messages: Vec<MessageDto>,
    refresh_outcome: RefreshOutcome,
    messages_outcome: MessagesOutcome,
    refresh_calls: Arc<AtomicUsize>,
    first_refresh_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    get_messages_calls: Arc<AtomicUsize>,
    mark_read_seq: Arc<AtomicI64>,
    next_sent_seq: Arc<AtomicI64>,
}

async fn wait_for_snapshot<F>(
    rx: &mut watch::Receiver<Arc<AppStateSnapshot>>,
    mut predicate: F,
) -> AppStateSnapshot
where
    F: FnMut(&AppStateSnapshot) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snap = (**rx.borrow()).clone();
            if predicate(&snap) {
                return snap;
            }
            rx.changed().await.expect("snapshot channel closed");
        }
    })
    .await
    .expect("timed out waiting for expected snapshot")
}

async fn spawn_runtime_mock(state: RuntimeMockState) -> String {
    let app = Router::new()
        .route(
            "/api/v1/auth/refresh",
            post(|State(st): State<RuntimeMockState>| async move {
                match st.refresh_outcome {
                    RefreshOutcome::Ok => {
                        let call_no = st.refresh_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        if call_no == 1
                            && let Some((entered, release)) = &st.first_refresh_gate
                        {
                            entered.notify_one();
                            release.notified().await;
                        }
                        let refresh_token = if call_no == 1 {
                            "refresh-rotated".to_string()
                        } else {
                            format!("refresh-rotated-{call_no}")
                        };
                        let tokens = AuthTokensDto {
                            access_token: format!("access-restored-{call_no}"),
                            refresh_token,
                            expires_in_secs: 900,
                            session_id: Uuid::new_v4(),
                        };
                        (
                            StatusCode::OK,
                            Json(serde_json::to_value(tokens).expect("serialize tokens")),
                        )
                    }
                    RefreshOutcome::Unauthorized => {
                        let err = ApiError::new(ErrorCode::SessionRevoked, "session revoked");
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(serde_json::to_value(err).expect("serialize ApiError")),
                        )
                    }
                    RefreshOutcome::TransientError => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({ "error": "temporary outage" })),
                    ),
                }
            }),
        )
        .route(
            "/api/v1/me",
            get(|State(st): State<RuntimeMockState>| async move { Json(st.user) }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<rudis_proto::UserSummaryDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(|State(st): State<RuntimeMockState>| async move { Json(st.chats) }),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages",
            get(
                |State(st): State<RuntimeMockState>, Path(_chat_id): Path<Uuid>| async move {
                    let call_no = st.get_messages_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    match st.messages_outcome {
                        MessagesOutcome::Ok => {
                            let page = MessagesPageResponse {
                                messages: st.history_messages,
                                has_more_before: true,
                                has_more_after: false,
                            };
                            (
                                StatusCode::OK,
                                Json(serde_json::to_value(page).expect("serialize messages")),
                            )
                        }
                        MessagesOutcome::ServerError => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "error": "messages unavailable" })),
                        ),
                        MessagesOutcome::UnauthorizedOnceThenOk if call_no == 1 => {
                            let err = ApiError::new(ErrorCode::Unauthorized, "access expired");
                            (
                                StatusCode::UNAUTHORIZED,
                                Json(serde_json::to_value(err).expect("serialize ApiError")),
                            )
                        }
                        MessagesOutcome::UnauthorizedOnceThenOk => {
                            let page = MessagesPageResponse {
                                messages: st.history_messages,
                                has_more_before: true,
                                has_more_after: false,
                            };
                            (
                                StatusCode::OK,
                                Json(serde_json::to_value(page).expect("serialize messages")),
                            )
                        }
                    }
                },
            )
            .post(
                |State(st): State<RuntimeMockState>,
                 Path(chat_id): Path<Uuid>,
                 Json(req): Json<SendMessageRequest>| async move {
                    let seq = st.next_sent_seq.fetch_add(1, Ordering::SeqCst);
                    Json(MessageDto {
                        id: Uuid::new_v4(),
                        chat_id,
                        seq,
                        sender_id: st.user.id,
                        client_msg_id: req.client_msg_id,
                        reply_to_id: req.reply_to_id,
                        body: req.body,
                        attachments: Vec::new(),
                        reactions: Vec::new(),
                        created_at: Utc::now(),
                        edited_at: None,
                        deleted_at: None,
                    })
                },
            ),
        )
        .route(
            "/api/v1/chats/{chat_id}/read",
            post(
                |State(st): State<RuntimeMockState>,
                 Path(chat_id): Path<Uuid>,
                 Json(req): Json<MarkReadRequest>| async move {
                    st.mark_read_seq.store(req.last_read_seq, Ordering::SeqCst);
                    Json(MarkReadResponse {
                        chat_id,
                        last_read_seq: req.last_read_seq,
                        unread_count: 0,
                    })
                },
            ),
        )
        .route(
            "/api/v1/chats/{chat_id}/attachments",
            post(
                |State(st): State<RuntimeMockState>, Path(chat_id): Path<Uuid>| async move {
                    Json(AttachmentDto {
                        id: Uuid::new_v4(),
                        chat_id,
                        uploader_id: st.user.id,
                        kind: AttachmentKind::File,
                        original_filename: "file.txt".to_string(),
                        mime_type: "text/plain".to_string(),
                        size_bytes: 4,
                        width: None,
                        height: None,
                        thumbhash: None,
                        sha256: None,
                        source_gif_key: None,
                        created_at: Utc::now(),
                    })
                },
            ),
        )
        .route(
            "/api/v1/ws-ticket",
            post(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn seed_stored_session(secret_store: &InMemorySecretStore, server_url: &str, user_id: Uuid) {
    let stored = StoredSession {
        server_url: server_url.to_string(),
        user_id,
        session_id: Uuid::new_v4(),
        refresh_token: "refresh-initial".to_string(),
    };
    let bytes = serde_json::to_vec(&stored).expect("serialize stored session");
    secret_store
        .save_secret(SESSION_SECRET_KEY, &bytes)
        .expect("save stored session");
}

#[tokio::test]
async fn cold_start_restores_session_selects_chat_marks_read_and_preserves_other_uploads() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let user = make_user(alice_id, "alice", "Alice");

    let mock_state = RuntimeMockState {
        user: user.clone(),
        chats: vec![
            make_chat_dto(chat_a, "Chat A", 5, 3, 2, alice_id),
            make_chat_dto(chat_b, "Chat B", 1, 1, 0, alice_id),
        ],
        history_messages: vec![
            make_message(chat_a, bob_id, 4, "older unread"),
            make_message(chat_a, bob_id, 5, "latest unread"),
        ],
        refresh_outcome: RefreshOutcome::Ok,
        messages_outcome: MessagesOutcome::Ok,
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        first_refresh_gate: None,
        get_messages_calls: Arc::new(AtomicUsize::new(0)),
        mark_read_seq: Arc::new(AtomicI64::new(0)),
        next_sent_seq: Arc::new(AtomicI64::new(10)),
    };
    let server_url = spawn_runtime_mock(mock_state.clone()).await;

    let secret_store = Arc::new(InMemorySecretStore::new());
    seed_stored_session(&secret_store, &server_url, alice_id);

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secret_store.clone(),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn runtime");
    let mut rx = runtime.subscribe_snapshots();

    // C1/A1: Cold start restores stored session, loads chats, and persists rotated refresh token.
    let snap = wait_for_snapshot(&mut rx, |s| {
        s.auth_phase == AuthPhase::Authenticated && s.chats.len() == 2
    })
    .await;
    assert_eq!(snap.server_url, server_url);
    assert_eq!(snap.me.as_ref().map(|u| u.id), Some(alice_id));
    let rotated = AppState::load_stored_session(secret_store.as_ref())
        .expect("rotated session should remain stored");
    assert_eq!(rotated.refresh_token, "refresh-rotated");

    // C2/A9 + A10: Selecting chat_a loads history and automatically sends MarkRead.
    assert!(runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(chat_a),
    }));
    let snap = wait_for_snapshot(&mut rx, |s| {
        s.selected_chat_id == Some(chat_a)
            && s.messages.len() == 2
            && s.has_older_messages
            && s.chats
                .iter()
                .find(|c| c.id == chat_a)
                .is_some_and(|c| c.unread_count == 0)
    })
    .await;
    assert_eq!(mock_state.get_messages_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock_state.mark_read_seq.load(Ordering::SeqCst), 5);
    assert_eq!(
        snap.chats
            .iter()
            .find(|c| c.id == chat_a)
            .map(|c| c.last_read_seq),
        Some(5)
    );

    // A13: Uploading attachments in chat A and chat B, then sending in chat B removes only chat B's attachment.
    assert!(runtime.send_command(CoreCommand::UploadAttachment {
        chat_id: chat_a,
        filename: "a.txt".to_string(),
        mime_type: "text/plain".to_string(),
        bytes: b"aaaa".to_vec(),
        mode: AttachmentUploadMode::File,
    }));
    assert!(runtime.send_command(CoreCommand::UploadAttachment {
        chat_id: chat_b,
        filename: "b.txt".to_string(),
        mime_type: "text/plain".to_string(),
        bytes: b"bbbb".to_vec(),
        mode: AttachmentUploadMode::File,
    }));
    let snap = wait_for_snapshot(&mut rx, |s| s.pending_uploads.len() == 2).await;
    let att_a = snap
        .pending_uploads
        .iter()
        .find(|a| a.chat_id == chat_a)
        .expect("chat A upload")
        .id;
    let att_b = snap
        .pending_uploads
        .iter()
        .find(|a| a.chat_id == chat_b)
        .expect("chat B upload")
        .id;

    assert!(runtime.send_command(CoreCommand::SendMessage {
        chat_id: chat_b,
        body: "with att b".to_string(),
        reply_to_id: None,
        attachment_ids: vec![att_b],
    }));
    let snap = wait_for_snapshot(&mut rx, |s| s.pending_uploads.len() == 1).await;
    assert_eq!(snap.pending_uploads[0].id, att_a);
    assert_eq!(snap.pending_uploads[0].chat_id, chat_a);
}

#[tokio::test]
async fn cold_start_clears_secret_on_401_and_keeps_secret_on_transient_error() {
    let alice_id = Uuid::new_v4();
    let user = make_user(alice_id, "alice", "Alice");

    // 1. 401 / SessionRevoked must delete the stale stored secret and preserve server_url.
    let revoked_url = spawn_runtime_mock(RuntimeMockState {
        user: user.clone(),
        chats: Vec::new(),
        history_messages: Vec::new(),
        refresh_outcome: RefreshOutcome::Unauthorized,
        messages_outcome: MessagesOutcome::Ok,
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        first_refresh_gate: None,
        get_messages_calls: Arc::new(AtomicUsize::new(0)),
        mark_read_seq: Arc::new(AtomicI64::new(0)),
        next_sent_seq: Arc::new(AtomicI64::new(1)),
    })
    .await;
    let revoked_store = Arc::new(InMemorySecretStore::new());
    seed_stored_session(&revoked_store, &revoked_url, alice_id);

    let revoked_runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        revoked_store.clone(),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn runtime");
    let mut rx = revoked_runtime.subscribe_snapshots();
    let snap = wait_for_snapshot(&mut rx, |s| {
        s.auth_phase == AuthPhase::LoggedOut && s.auth_error.is_some()
    })
    .await;
    assert_eq!(snap.server_url, revoked_url);
    assert!(
        AppState::load_stored_session(revoked_store.as_ref()).is_none(),
        "stale secret must be deleted on 401 / SessionRevoked"
    );

    // 2. Transient 503 error must keep the stored secret and preserve server_url.
    let transient_url = spawn_runtime_mock(RuntimeMockState {
        user,
        chats: Vec::new(),
        history_messages: Vec::new(),
        refresh_outcome: RefreshOutcome::TransientError,
        messages_outcome: MessagesOutcome::Ok,
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        first_refresh_gate: None,
        get_messages_calls: Arc::new(AtomicUsize::new(0)),
        mark_read_seq: Arc::new(AtomicI64::new(0)),
        next_sent_seq: Arc::new(AtomicI64::new(1)),
    })
    .await;
    let transient_store = Arc::new(InMemorySecretStore::new());
    seed_stored_session(&transient_store, &transient_url, alice_id);

    let transient_runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        transient_store.clone(),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn runtime");
    let mut rx = transient_runtime.subscribe_snapshots();
    let snap = wait_for_snapshot(&mut rx, |s| {
        s.auth_phase == AuthPhase::LoggedOut && s.auth_error.is_some()
    })
    .await;
    assert_eq!(snap.server_url, transient_url);
    assert!(
        AppState::load_stored_session(transient_store.as_ref()).is_some(),
        "stored secret must NOT be deleted on transient network/5xx error"
    );
}

#[tokio::test]
async fn probe_server_info_ignored_when_authenticated_and_refresh_keeps_authed_url() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_a = Uuid::new_v4();
    let user = make_user(alice_id, "alice", "Alice");

    let refresh_entered = Arc::new(Notify::new());
    let release_refresh = Arc::new(Notify::new());
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let get_messages_calls = Arc::new(AtomicUsize::new(0));

    let server_a_url = spawn_runtime_mock(RuntimeMockState {
        user,
        chats: vec![make_chat_dto(chat_a, "Chat A", 5, 5, 0, alice_id)],
        history_messages: vec![make_message(chat_a, bob_id, 5, "hello")],
        refresh_outcome: RefreshOutcome::Ok,
        messages_outcome: MessagesOutcome::UnauthorizedOnceThenOk,
        refresh_calls: refresh_calls.clone(),
        first_refresh_gate: Some((refresh_entered.clone(), release_refresh.clone())),
        get_messages_calls: get_messages_calls.clone(),
        mark_read_seq: Arc::new(AtomicI64::new(0)),
        next_sent_seq: Arc::new(AtomicI64::new(10)),
    })
    .await;

    let probe_b_calls = Arc::new(AtomicUsize::new(0));
    let probe_b_counter = probe_b_calls.clone();
    let server_b_app = Router::new().route(
        "/api/v1/server/info",
        get(move || {
            let counter = probe_b_counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                StatusCode::SERVICE_UNAVAILABLE
            }
        }),
    );
    let server_b_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_b_addr = server_b_listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(server_b_listener, server_b_app).await;
    });
    let server_b_url = format!("http://{server_b_addr}");

    let secret_store = Arc::new(InMemorySecretStore::new());
    seed_stored_session(&secret_store, &server_a_url, alice_id);

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secret_store.clone(),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn runtime");
    let mut rx = runtime.subscribe_snapshots();

    // Queue ProbeServerInfo for server B while cold-start restore of server A is still in flight.
    refresh_entered.notified().await;
    assert!(runtime.send_command(CoreCommand::ProbeServerInfo {
        server_url: server_b_url.clone(),
    }));
    release_refresh.notify_one();

    let snap = wait_for_snapshot(&mut rx, |s| {
        s.auth_phase == AuthPhase::Authenticated && s.chats.len() == 1
    })
    .await;
    assert_eq!(snap.server_url, server_a_url);

    // Also verify a subsequent ProbeServerInfo while Authenticated is ignored.
    assert!(runtime.send_command(CoreCommand::ProbeServerInfo {
        server_url: server_b_url,
    }));

    // Trigger a 401 -> token refresh rotation via SelectChat and verify stored session keeps server A.
    assert!(runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(chat_a),
    }));
    let snap = wait_for_snapshot(&mut rx, |s| {
        s.selected_chat_id == Some(chat_a)
            && s.messages.len() == 1
            && AppState::load_stored_session(secret_store.as_ref())
                .is_some_and(|st| st.refresh_token == "refresh-rotated-2")
    })
    .await;

    assert_eq!(snap.server_url, server_a_url);
    assert_eq!(probe_b_calls.load(Ordering::SeqCst), 0);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 2);
    assert_eq!(get_messages_calls.load(Ordering::SeqCst), 2);
    let stored = AppState::load_stored_session(secret_store.as_ref())
        .expect("rotated session should remain stored");
    assert_eq!(stored.server_url, server_a_url);
    assert_eq!(stored.refresh_token, "refresh-rotated-2");
}

#[tokio::test]
async fn select_chat_does_not_mark_read_when_history_fetch_fails() {
    let alice_id = Uuid::new_v4();
    let chat_a = Uuid::new_v4();
    let user = make_user(alice_id, "alice", "Alice");

    let get_messages_calls = Arc::new(AtomicUsize::new(0));
    let mark_read_seq = Arc::new(AtomicI64::new(0));
    let server_url = spawn_runtime_mock(RuntimeMockState {
        user,
        chats: vec![make_chat_dto(chat_a, "Chat A", 5, 3, 2, alice_id)],
        history_messages: Vec::new(),
        refresh_outcome: RefreshOutcome::Ok,
        messages_outcome: MessagesOutcome::ServerError,
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        first_refresh_gate: None,
        get_messages_calls: get_messages_calls.clone(),
        mark_read_seq: mark_read_seq.clone(),
        next_sent_seq: Arc::new(AtomicI64::new(10)),
    })
    .await;

    let secret_store = Arc::new(InMemorySecretStore::new());
    seed_stored_session(&secret_store, &server_url, alice_id);

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        secret_store,
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: BackoffPolicy {
                base_ms: 60_000,
                max_ms: 60_000,
                jitter_ratio: 0.0,
            },
            ..CoreRuntimeConfig::default()
        },
    )
    .expect("spawn runtime");
    let mut rx = runtime.subscribe_snapshots();

    let _ = wait_for_snapshot(&mut rx, |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.chats.len() == 1
            && s.ws_state == WsConnectionState::Reconnecting
    })
    .await;

    assert!(runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(chat_a),
    }));
    let snap = wait_for_snapshot(&mut rx, |s| {
        s.selected_chat_id == Some(chat_a)
            && s.status_banner
                .as_deref()
                .is_some_and(|banner| banner.contains("Failed to load messages"))
    })
    .await;

    // Wait for a subsequent marker command to confirm SelectChat(Some(chat_a)) fully completed.
    assert!(runtime.send_command(CoreCommand::SelectChat { chat_id: None }));
    let _ = wait_for_snapshot(&mut rx, |s| s.selected_chat_id.is_none()).await;

    assert_eq!(get_messages_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mark_read_seq.load(Ordering::SeqCst), 0);
    let chat = snap
        .chats
        .iter()
        .find(|c| c.id == chat_a)
        .expect("chat should remain present");
    assert_eq!(chat.unread_count, 2);
    assert_eq!(chat.last_read_seq, 3);
}
