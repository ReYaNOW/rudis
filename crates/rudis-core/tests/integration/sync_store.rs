use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AppState, AttachmentCache, AuthPhase, BackoffPolicy, DEFAULT_ATTACHMENT_CACHE_BYTES,
    HttpClient, HttpError, InMemorySecretStore, InMemoryStorage, MAX_DECODED_IMAGE_BYTES,
    MAX_DECODED_IMAGE_COUNT, OutboxEntry, SECRET_STORE_WARNING, SESSION_SECRET_KEY, SecretStore,
    SessionTokens, StateStorage, WsConnectionState, WsSyncClient, WsSyncEvent,
};
use rudis_media::{DecodedFrame, DecodedRgba};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, ChatDto, ChatKind, ChatMemberDto, ChatMemberRole,
    ChatSyncSummary, ClientWsFrame, ErrorCode, MessageDto, MessagesPageResponse, RefreshRequest,
    ServerWsFrame, StartCallRequest, UserDto, UserKind, UserSummaryDto, WsTicketResponse,
};
use tokio::net::TcpListener;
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

fn make_auth_response(user: UserDto, access: &str, refresh: &str) -> AuthResponse {
    AuthResponse {
        user,
        tokens: AuthTokensDto {
            access_token: access.to_string(),
            refresh_token: refresh.to_string(),
            expires_in_secs: 900,
            session_id: Uuid::new_v4(),
        },
    }
}

fn make_chat_dto(id: Uuid, title: &str, last_event_seq: i64, user_id: Uuid) -> ChatDto {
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
        last_msg_seq: last_event_seq,
        last_event_seq,
        last_read_seq: 0,
        unread_count: 0,
        muted_until: None,
        last_message: None,
        active_call: None,
        created_at: Utc::now(),
    }
}

fn make_message(
    chat_id: Uuid,
    sender_id: Uuid,
    seq: i64,
    client_msg_id: Uuid,
    body: &str,
) -> MessageDto {
    MessageDto {
        id: Uuid::new_v4(),
        chat_id,
        seq,
        sender_id,
        client_msg_id,
        reply_to_id: None,
        body: body.to_string(),
        attachments: Vec::new(),
        reactions: Vec::new(),
        created_at: Utc::now(),
        edited_at: None,
        deleted_at: None,
    }
}

async fn spawn_router(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
}

// ---------------------------------------------------------------------------
// 1. Single-flight refresh mutex
// ---------------------------------------------------------------------------

#[tokio::test]
async fn refresh_mutex_coalesces_concurrent_401() {
    #[derive(Clone)]
    struct MockState {
        refresh_calls: Arc<AtomicUsize>,
        user_id: Uuid,
        session_id: Uuid,
    }

    let state = MockState {
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        user_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
    };

    let app = Router::new()
        .route(
            "/api/v1/me",
            get(
                |State(st): State<MockState>, headers: HeaderMap| async move {
                    if bearer_token(&headers) != Some("fresh-access") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(ApiError::new(ErrorCode::Unauthorized, "expired")),
                        )
                            .into_response();
                    }
                    Json(make_user(st.user_id, "alice", "Alice")).into_response()
                },
            ),
        )
        .route(
            "/api/v1/users",
            get(
                |State(st): State<MockState>, headers: HeaderMap| async move {
                    if bearer_token(&headers) != Some("fresh-access") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(ApiError::new(ErrorCode::Unauthorized, "expired")),
                        )
                            .into_response();
                    }
                    Json(vec![UserSummaryDto {
                        id: st.user_id,
                        username: Some("alice".to_string()),
                        display_name: "Alice".to_string(),
                        kind: UserKind::Registered,
                        online: true,
                        last_seen_at: None,
                        avatar_hash: None,
                    }])
                    .into_response()
                },
            ),
        )
        .route(
            "/api/v1/auth/refresh",
            post(
                |State(st): State<MockState>, Json(req): Json<RefreshRequest>| async move {
                    assert_eq!(req.refresh_token, "old-refresh");
                    st.refresh_calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Json(AuthTokensDto {
                        access_token: "fresh-access".to_string(),
                        refresh_token: "fresh-refresh".to_string(),
                        expires_in_secs: 900,
                        session_id: st.session_id,
                    })
                },
            ),
        )
        .with_state(state.clone());

    let base_url = spawn_router(app).await;
    let client = HttpClient::new(&base_url).unwrap();
    client
        .set_tokens(Some(SessionTokens {
            access_token: "expired-access".to_string(),
            refresh_token: "old-refresh".to_string(),
            session_id: state.session_id,
            expires_in_secs: 900,
        }))
        .await;

    let (me_res, users_res) = tokio::join!(client.get_me(), client.list_users());
    assert!(me_res.is_ok(), "get_me failed: {me_res:?}");
    assert!(users_res.is_ok(), "list_users failed: {users_res:?}");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);

    let tokens = client.tokens().await.unwrap();
    assert_eq!(tokens.access_token, "fresh-access");
    assert_eq!(tokens.refresh_token, "fresh-refresh");
}

// ---------------------------------------------------------------------------
// 2. WS reconnect backoff + per-chat resync reloads chats and messages
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_reconnect_backoff_and_resync_reloads_chats_and_messages() {
    let default_backoff = BackoffPolicy::default();
    assert_eq!(default_backoff.base_delay_ms(0), 500);
    assert_eq!(default_backoff.base_delay_ms(1), 1_000);
    assert_eq!(default_backoff.base_delay_ms(2), 2_000);
    assert_eq!(default_backoff.base_delay_ms(3), 4_000);
    assert_eq!(default_backoff.base_delay_ms(4), 8_000);
    assert_eq!(default_backoff.base_delay_ms(5), 15_000);
    assert_eq!(default_backoff.base_delay_ms(6), 15_000);
    assert_eq!(
        default_backoff.delay_with_jitter(0, -1.0),
        Duration::from_millis(400)
    );
    assert_eq!(
        default_backoff.delay_with_jitter(0, 1.0),
        Duration::from_millis(600)
    );
    assert_eq!(
        default_backoff.delay_with_jitter(5, 1.0),
        Duration::from_millis(18_000)
    );

    #[derive(Clone)]
    struct WsMockState {
        ws_connects: Arc<AtomicUsize>,
        chats_calls: Arc<AtomicUsize>,
        msg_calls: Arc<AtomicUsize>,
        user_id: Uuid,
        chat_resync: Uuid,
        chat_new: Uuid,
        chat_ahead: Uuid,
    }

    let user_id = Uuid::new_v4();
    let chat_resync = Uuid::new_v4();
    let chat_new = Uuid::new_v4();
    let chat_ahead = Uuid::new_v4();

    let mock = WsMockState {
        ws_connects: Arc::new(AtomicUsize::new(0)),
        chats_calls: Arc::new(AtomicUsize::new(0)),
        msg_calls: Arc::new(AtomicUsize::new(0)),
        user_id,
        chat_resync,
        chat_new,
        chat_ahead,
    };

    let app = Router::new()
        .route(
            "/api/v1/ws-ticket",
            post(|| async {
                Json(WsTicketResponse {
                    ticket: "ticket-1".to_string(),
                    expires_in_secs: 30,
                })
            }),
        )
        .route(
            "/api/v1/chats",
            get(|State(st): State<WsMockState>| async move {
                st.chats_calls.fetch_add(1, Ordering::SeqCst);
                Json(vec![
                    make_chat_dto(st.chat_resync, "Resynced", 100, st.user_id),
                    make_chat_dto(st.chat_new, "New Chat", 5, st.user_id),
                    make_chat_dto(st.chat_ahead, "Ahead Chat", 10, st.user_id),
                ])
            }),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages",
            get(
                |State(st): State<WsMockState>, Path(chat_id): Path<Uuid>| async move {
                    st.msg_calls.fetch_add(1, Ordering::SeqCst);
                    Json(MessagesPageResponse {
                        messages: vec![make_message(
                            chat_id,
                            st.user_id,
                            1,
                            Uuid::new_v4(),
                            &format!("resynced-{chat_id}"),
                        )],
                        has_more_before: false,
                        has_more_after: false,
                    })
                },
            ),
        )
        .route(
            "/api/v1/ws",
            get(
                |ws: WebSocketUpgrade, State(st): State<WsMockState>| async move {
                    ws.on_upgrade(move |mut socket: WebSocket| async move {
                        let conn_num = st.ws_connects.fetch_add(1, Ordering::SeqCst);
                        if let Some(Ok(AxumWsMessage::Text(txt))) = socket.recv().await {
                            let parsed: ClientWsFrame = serde_json::from_str(&txt).unwrap();
                            assert!(matches!(parsed, ClientWsFrame::Hello { .. }));
                        }
                        if conn_num == 0 {
                            // Drop immediately on first attempt to verify reconnect + backoff.
                            drop(socket);
                            return;
                        }
                        let ack = ServerWsFrame::HelloAck {
                            chats: vec![
                                ChatSyncSummary {
                                    chat_id: st.chat_resync,
                                    last_event_seq: 100,
                                    last_msg_seq: 100,
                                    unread_count: 2,
                                    resync_required: true,
                                },
                                ChatSyncSummary {
                                    chat_id: st.chat_new,
                                    last_event_seq: 5,
                                    last_msg_seq: 5,
                                    unread_count: 1,
                                    resync_required: false,
                                },
                                ChatSyncSummary {
                                    chat_id: st.chat_ahead,
                                    last_event_seq: 10,
                                    last_msg_seq: 10,
                                    unread_count: 0,
                                    resync_required: false,
                                },
                            ],
                            online_user_ids: vec![st.user_id],
                            active_calls: Vec::new(),
                            negotiated_capabilities: Vec::new(),
                        };
                        let _ = socket
                            .send(AxumWsMessage::Text(
                                serde_json::to_string(&ack).unwrap().into(),
                            ))
                            .await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    })
                },
            ),
        )
        .with_state(mock.clone());

    let base_url = spawn_router(app).await;
    let http = HttpClient::new(&base_url).unwrap();
    http.set_tokens(Some(SessionTokens {
        access_token: "tok".to_string(),
        refresh_token: "ref".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 900,
    }))
    .await;

    let ws_client = WsSyncClient::new(http).with_backoff(BackoffPolicy {
        base_ms: 20,
        max_ms: 50,
        jitter_ratio: 0.1,
    });

    let mut initial_cursors = BTreeMap::new();
    initial_cursors.insert(chat_resync, 10);
    initial_cursors.insert(chat_ahead, 25); // client_cursor > last_event_seq (10)

    let (handle, mut rx) = ws_client.spawn(initial_cursors);
    let mut app_state = AppState::new();
    let mut saw_reconnecting = false;
    let mut resynced_count = 0usize;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && resynced_count < 3 {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            if matches!(
                ev,
                WsSyncEvent::StateChanged(WsConnectionState::Reconnecting)
            ) {
                saw_reconnecting = true;
            }
            if matches!(ev, WsSyncEvent::MessagesResynced { .. }) {
                resynced_count += 1;
            }
            app_state.apply_ws_sync_event(ev);
        }
    }
    handle.stop();

    assert!(saw_reconnecting, "expected Reconnecting state after drop");
    assert_eq!(mock.ws_connects.load(Ordering::SeqCst), 2);
    assert_eq!(mock.chats_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock.msg_calls.load(Ordering::SeqCst), 3);
    assert!(app_state.chats.contains_key(&chat_resync));
    assert!(app_state.chats.contains_key(&chat_new));
    assert!(app_state.chats.contains_key(&chat_ahead));
    assert_eq!(app_state.messages_by_chat[&chat_resync].len(), 1);
    assert_eq!(app_state.messages_by_chat[&chat_new].len(), 1);
    assert_eq!(app_state.messages_by_chat[&chat_ahead].len(), 1);
}

// ---------------------------------------------------------------------------
// 3. WS HelloAck removes kicked chat immediately
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_hello_removes_kicked_chat_immediately() {
    let user_id = Uuid::new_v4();
    let chat_kept = Uuid::new_v4();
    let chat_kicked = Uuid::new_v4();

    let app = Router::new()
        .route(
            "/api/v1/ws-ticket",
            post(|| async {
                Json(WsTicketResponse {
                    ticket: "ticket-kick".to_string(),
                    expires_in_secs: 30,
                })
            }),
        )
        .route(
            "/api/v1/ws",
            get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |mut socket: WebSocket| async move {
                    let _ = socket.recv().await;
                    let ack = ServerWsFrame::HelloAck {
                        chats: vec![ChatSyncSummary {
                            chat_id: chat_kept,
                            last_event_seq: 10,
                            last_msg_seq: 10,
                            unread_count: 0,
                            resync_required: false,
                        }],
                        online_user_ids: Vec::new(),
                        active_calls: Vec::new(),
                        negotiated_capabilities: Vec::new(),
                    };
                    let _ = socket
                        .send(AxumWsMessage::Text(
                            serde_json::to_string(&ack).unwrap().into(),
                        ))
                        .await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                })
            }),
        );

    let base_url = spawn_router(app).await;
    let http = HttpClient::new(&base_url).unwrap();
    http.set_tokens(Some(SessionTokens {
        access_token: "tok".to_string(),
        refresh_token: "ref".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 900,
    }))
    .await;

    let mut app_state = AppState::new();
    app_state.replace_chats(vec![
        make_chat_dto(chat_kept, "Kept", 10, user_id),
        make_chat_dto(chat_kicked, "Kicked", 5, user_id),
    ]);
    app_state.selected_chat_id = Some(chat_kicked);
    app_state.enqueue_outbox(OutboxEntry::new(
        Uuid::new_v4(),
        chat_kicked,
        "pending".to_string(),
        None,
        Vec::new(),
    ));

    let ws_client = WsSyncClient::new(http);
    let (handle, mut rx) = ws_client.spawn(app_state.chat_cursors.clone());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            let is_ack = matches!(ev, WsSyncEvent::HelloAck { .. });
            app_state.apply_ws_sync_event(ev);
            if is_ack {
                break;
            }
        }
    }
    handle.stop();

    assert!(app_state.chats.contains_key(&chat_kept));
    assert!(!app_state.chats.contains_key(&chat_kicked));
    assert!(!app_state.chat_cursors.contains_key(&chat_kicked));
    assert_eq!(app_state.selected_chat_id, None);
    assert!(app_state.outbox.is_empty());
}

// ---------------------------------------------------------------------------
// 4. Outbox deduplicates WS MessageCreated before HTTP POST /messages response
// ---------------------------------------------------------------------------

#[test]
fn outbox_deduplicates_ws_before_http_response() {
    let me_id = Uuid::new_v4();
    let other_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let client_msg_id = Uuid::new_v4();

    let storage = Arc::new(InMemoryStorage::new());
    let secret_store = InMemorySecretStore::new();
    let mut state = AppState::new();
    state.on_authenticated(
        "https://chat.example.test".to_string(),
        make_auth_response(make_user(me_id, "me", "Me"), "a", "r"),
        &secret_store,
        storage,
    );
    state.replace_chats(vec![make_chat_dto(chat_id, "General", 0, me_id)]);

    state.enqueue_outbox(OutboxEntry::new(
        client_msg_id,
        chat_id,
        "hello world".to_string(),
        None,
        Vec::new(),
    ));
    assert_eq!(state.outbox.len(), 1);

    let server_msg = make_message(chat_id, me_id, 1, client_msg_id, "hello world");

    // WS arrives first!
    state.apply_server_ws_frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 1,
        message: Box::new(server_msg.clone()),
    });
    assert!(state.outbox.is_empty());
    assert_eq!(state.messages_by_chat[&chat_id].len(), 1);
    assert_eq!(state.chats[&chat_id].unread_count, 0);

    // HTTP POST /messages response arrives second — must NOT create a duplicate!
    state.on_send_message_ack(server_msg);
    assert!(state.outbox.is_empty());
    assert_eq!(state.messages_by_chat[&chat_id].len(), 1);
    assert_eq!(state.chats[&chat_id].unread_count, 0);

    // Incoming message from another user DOES increment unread_count.
    let other_msg = make_message(chat_id, other_id, 2, Uuid::new_v4(), "hi back");
    state.apply_server_ws_frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 2,
        message: Box::new(other_msg),
    });
    assert_eq!(state.messages_by_chat[&chat_id].len(), 2);
    assert_eq!(state.chats[&chat_id].unread_count, 1);
}

// ---------------------------------------------------------------------------
// 5. Keyring/SecretStore failure degrades to in-memory with banner
// ---------------------------------------------------------------------------

#[test]
fn secret_store_failure_falls_back_to_in_memory_with_banner() {
    let storage = Arc::new(InMemoryStorage::new());
    let secret_store = InMemorySecretStore::new();
    secret_store.set_unavailable(true);

    let user = make_user(Uuid::new_v4(), "bob", "Bob");
    let auth = make_auth_response(user.clone(), "acc-1", "ref-1");

    let mut state = AppState::new();
    state.on_authenticated(
        "https://chat.example.test".to_string(),
        auth,
        &secret_store,
        storage.clone(),
    );

    assert_eq!(state.auth_phase, AuthPhase::Authenticated);
    assert_eq!(state.me, Some(user));
    assert_eq!(
        state.secret_store_warning.as_deref(),
        Some(SECRET_STORE_WARNING)
    );
    // Secret must NEVER be written to StateStorage!
    assert!(storage.list_files("").unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// 6. Logout clears secret, outbox, decoded images, and scoped disk cache
// ---------------------------------------------------------------------------

#[tokio::test]
async fn logout_clears_secret_outbox_and_scoped_cache() {
    let logout_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = logout_calls.clone();

    let app = Router::new().route(
        "/api/v1/auth/logout",
        post(move || {
            let calls = calls_ref.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::NO_CONTENT
            }
        }),
    );

    let base_url = spawn_router(app).await;
    let http = HttpClient::new(&base_url).unwrap();
    let storage = Arc::new(InMemoryStorage::new());
    let secret_store = InMemorySecretStore::new();

    let user_a = make_user(Uuid::new_v4(), "alice", "Alice");
    let user_b_id = Uuid::new_v4();
    let auth_a = make_auth_response(user_a.clone(), "acc-a", "ref-a");
    http.set_tokens(Some(SessionTokens::from(auth_a.tokens.clone())))
        .await;

    let mut state = AppState::new();
    state.on_authenticated(base_url.clone(), auth_a, &secret_store, storage.clone());
    assert!(
        secret_store
            .load_secret(SESSION_SECRET_KEY)
            .unwrap()
            .is_some()
    );

    let att_a = Uuid::new_v4();
    state
        .attachment_cache
        .as_ref()
        .unwrap()
        .put(att_a, b"secret-image-bytes")
        .unwrap();

    // Another user's cache on the same storage must remain untouched.
    let cache_b = AttachmentCache::new(storage.clone(), &base_url, user_b_id);
    cache_b.put(Uuid::new_v4(), b"other-user-bytes").unwrap();

    state.enqueue_outbox(OutboxEntry::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "unsent".to_string(),
        None,
        Vec::new(),
    ));
    state.cache_decoded_image(
        att_a,
        Arc::new(DecodedRgba {
            w: 2,
            h: 2,
            has_alpha: false,
            rgba: vec![255; 16],
            frames: Vec::new(),
        }),
    );
    assert_eq!(state.decoded_image_count(), 1);

    let scope_a = AttachmentCache::scope_dir_for(&base_url, user_a.id);
    assert_eq!(storage.list_files(&scope_a).unwrap().len(), 1);

    state.logout(&http, &secret_store).await;

    assert_eq!(logout_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.auth_phase, AuthPhase::LoggedOut);
    assert!(state.me.is_none());
    assert!(state.outbox.is_empty());
    assert_eq!(state.decoded_image_count(), 0);
    assert!(http.tokens().await.is_none());
    assert!(
        secret_store
            .load_secret(SESSION_SECRET_KEY)
            .unwrap()
            .is_none()
    );
    assert!(storage.list_files(&scope_a).unwrap().is_empty());
    assert_eq!(storage.list_files(cache_b.scope_dir()).unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// 7. Attachment LRU evicts over 256 MiB budget (+ decoded image LRU <= 16)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn attachment_lru_evicts_over_256mib_budget() {
    let storage = Arc::new(InMemoryStorage::new());
    let cache = AttachmentCache::new(storage, "https://chat.example.test", Uuid::new_v4());
    assert_eq!(cache.budget_bytes(), DEFAULT_ATTACHMENT_CACHE_BYTES);
    assert_eq!(cache.budget_bytes(), 256 * 1024 * 1024);

    let chunk_size = 64 * 1024 * 1024; // 64 MiB
    let a1 = Uuid::new_v4();
    let a2 = Uuid::new_v4();
    let a3 = Uuid::new_v4();
    let a4 = Uuid::new_v4();
    let a5 = Uuid::new_v4();

    cache.put(a1, &vec![1u8; chunk_size]).unwrap();
    cache.put(a2, &vec![2u8; chunk_size]).unwrap();
    cache.put(a3, &vec![3u8; chunk_size]).unwrap();
    cache.put(a4, &vec![4u8; chunk_size]).unwrap();
    assert_eq!(cache.total_bytes().unwrap(), 256 * 1024 * 1024);

    // Touch a1 so a2 becomes the least-recently-used entry.
    assert!(cache.get(a1).unwrap().is_some());

    // Inserting a5 (64 MiB) via background task pushes total to 320 MiB -> must evict a2.
    cache
        .put_background(a5, vec![5u8; chunk_size])
        .await
        .unwrap();

    assert!(cache.total_bytes().unwrap() <= DEFAULT_ATTACHMENT_CACHE_BYTES);
    assert!(
        cache.get(a2).unwrap().is_none(),
        "LRU entry a2 must be evicted"
    );
    assert!(
        cache.get(a1).unwrap().is_some(),
        "touched entry a1 must stay"
    );
    assert!(cache.get(a5).unwrap().is_some(), "new entry a5 must stay");

    // Also verify in-memory decoded image LRU cap (<= 16 entries).
    let mut state = AppState::new();
    for _ in 0..(MAX_DECODED_IMAGE_COUNT + 4) {
        state.cache_decoded_image(
            Uuid::new_v4(),
            Arc::new(DecodedRgba {
                w: 1,
                h: 1,
                has_alpha: false,
                rgba: vec![0, 0, 0, 255],
                frames: Vec::new(),
            }),
        );
    }
    assert_eq!(state.decoded_image_count(), MAX_DECODED_IMAGE_COUNT);

    // Multi-frame animated images must be accounted by approx_bytes() (rgba + frames) in LRU budget.
    let mut anim_state = AppState::new();
    let frame_size = MAX_DECODED_IMAGE_BYTES / 3;
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let make_anim = || {
        Arc::new(DecodedRgba {
            w: 1,
            h: 1,
            has_alpha: false,
            rgba: vec![0u8; 4],
            frames: vec![
                DecodedFrame {
                    rgba: vec![0u8; frame_size],
                    delay_ms: 100,
                },
                DecodedFrame {
                    rgba: vec![0u8; frame_size],
                    delay_ms: 100,
                },
            ],
        })
    };
    anim_state.cache_decoded_image(first_id, make_anim());
    assert_eq!(anim_state.decoded_image_count(), 1);
    // Second animated image pushes total approx_bytes over MAX_DECODED_IMAGE_BYTES:
    // oldest animated entry degrades to static frame 0 instead of dropping to blurhash.
    anim_state.cache_decoded_image(second_id, make_anim());
    assert_eq!(anim_state.decoded_image_count(), 2);
    let degraded_first = anim_state
        .get_decoded_image(first_id)
        .expect("degraded first frame must remain cached");
    assert!(
        !degraded_first.is_animated(),
        "first GIF must be degraded to static frame 0 under memory pressure"
    );
    assert!(
        anim_state
            .get_decoded_image(second_id)
            .is_some_and(|img| img.is_animated()),
        "newest GIF must remain animated"
    );

    // Static images exceeding MAX_DECODED_IMAGE_BYTES still fully evict oldest entries.
    let mut static_state = AppState::new();
    let static_size = (MAX_DECODED_IMAGE_BYTES / 3) * 2;
    let s1 = Uuid::new_v4();
    let s2 = Uuid::new_v4();
    let make_static = || {
        Arc::new(DecodedRgba {
            w: 1,
            h: 1,
            has_alpha: false,
            rgba: vec![0u8; static_size],
            frames: Vec::new(),
        })
    };
    static_state.cache_decoded_image(s1, make_static());
    static_state.cache_decoded_image(s2, make_static());
    assert_eq!(static_state.decoded_image_count(), 1);
    assert!(static_state.get_decoded_image(s1).is_none());
    assert!(static_state.get_decoded_image(s2).is_some());
}

// ---------------------------------------------------------------------------
// 8. Negative cases: malformed JSON, HTTP 401/403/409/429/503, broken WS
// ---------------------------------------------------------------------------

#[tokio::test]
async fn negative_malformed_json_and_http_errors() {
    let glare_call_id = Uuid::new_v4();
    let ws_attempts = Arc::new(AtomicUsize::new(0));
    let ws_attempts_ref = ws_attempts.clone();

    let app = Router::new()
        .route("/api/v1/server/info", get(|| async { "{not-valid-json" }))
        .route(
            "/api/v1/auth/refresh",
            post(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(ApiError::new(ErrorCode::SessionRevoked, "revoked")),
                )
            }),
        )
        .route(
            "/api/v1/me",
            get(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(ApiError::new(ErrorCode::Unauthorized, "unauth")),
                )
            }),
        )
        .route(
            "/api/v1/admin/overview",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    Json(ApiError::new(ErrorCode::Forbidden, "admin only")),
                )
            }),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(move || async move {
                (
                    StatusCode::CONFLICT,
                    Json(ApiError::call_already_exists("glare", glare_call_id)),
                )
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(ApiError::new(ErrorCode::RateLimited, "slow down")),
                )
            }),
        )
        .route(
            "/api/v1/chats",
            get(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ApiError::new(
                        ErrorCode::LivekitUnavailable,
                        "service unavailable",
                    )),
                )
            }),
        )
        .route(
            "/api/v1/ws-ticket",
            post(|| async {
                Json(WsTicketResponse {
                    ticket: "t".to_string(),
                    expires_in_secs: 30,
                })
            }),
        )
        .route(
            "/api/v1/ws",
            get(move |ws: WebSocketUpgrade| {
                let attempts = ws_attempts_ref.clone();
                async move {
                    ws.on_upgrade(move |mut socket: WebSocket| async move {
                        let n = attempts.fetch_add(1, Ordering::SeqCst);
                        let _ = socket.recv().await;
                        let ack = ServerWsFrame::HelloAck {
                            chats: Vec::new(),
                            online_user_ids: Vec::new(),
                            active_calls: Vec::new(),
                            negotiated_capabilities: Vec::new(),
                        };
                        let _ = socket
                            .send(AxumWsMessage::Text(
                                serde_json::to_string(&ack).unwrap().into(),
                            ))
                            .await;
                        if n == 0 {
                            // Send malformed JSON mid-stream and close.
                            let _ = socket.send(AxumWsMessage::Text("{{{broken".into())).await;
                        } else {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    })
                }
            }),
        );

    let base_url = spawn_router(app).await;
    let client = HttpClient::new(&base_url).unwrap();
    client
        .set_tokens(Some(SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

    // Malformed JSON
    assert!(matches!(
        client.server_info().await,
        Err(HttpError::InvalidJson { status: 200, .. })
    ));

    // 403 Forbidden
    let err_403 = client.admin_overview().await.unwrap_err();
    assert_eq!(err_403.status(), Some(403));
    assert_eq!(err_403.api_code(), Some(ErrorCode::Forbidden));

    // 409 Conflict with active_call_id
    let err_409 = client
        .start_call(Uuid::new_v4(), &StartCallRequest::default())
        .await
        .unwrap_err();
    assert_eq!(err_409.status(), Some(409));
    assert!(matches!(
        err_409,
        HttpError::Api {
            error: ApiError {
                code: ErrorCode::CallAlreadyExists,
                active_call_id: Some(id),
                ..
            },
            ..
        } if id == glare_call_id
    ));

    // 429 RateLimited
    let err_429 = client.list_users().await.unwrap_err();
    assert_eq!(err_429.status(), Some(429));
    assert_eq!(err_429.api_code(), Some(ErrorCode::RateLimited));

    // 503 ServiceUnavailable
    let err_503 = client.list_chats().await.unwrap_err();
    assert_eq!(err_503.status(), Some(503));
    assert_eq!(err_503.api_code(), Some(ErrorCode::LivekitUnavailable));

    // WS malformed frame mid-stream -> emits ProtocolError and reconnects cleanly
    let ws = WsSyncClient::new(client.clone()).with_backoff(BackoffPolicy {
        base_ms: 20,
        max_ms: 40,
        jitter_ratio: 0.0,
    });
    let (handle, mut rx) = ws.spawn(BTreeMap::new());
    let mut saw_protocol_err = false;
    let mut connected_count = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && connected_count < 2 {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
            match ev {
                WsSyncEvent::ProtocolError(_) => saw_protocol_err = true,
                WsSyncEvent::StateChanged(WsConnectionState::Connected) => connected_count += 1,
                _ => {}
            }
        }
    }
    handle.stop();
    assert!(
        saw_protocol_err,
        "expected ProtocolError on malformed WS JSON"
    );
    assert_eq!(
        connected_count, 2,
        "expected reconnect after malformed WS frame"
    );

    // 401 -> refresh returns 401 SESSION_REVOKED -> clears tokens
    let err_401 = client.get_me().await.unwrap_err();
    assert_eq!(err_401.status(), Some(401));
    assert!(err_401.is_session_revoked());
    assert!(client.tokens().await.is_none());
}

// ---------------------------------------------------------------------------
// 11. Regression I1: cursors only advance after MessagesResynced / real frames
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_resync_failure_preserves_cursor_and_retries_on_reconnect() {
    use tokio::sync::Mutex;

    let (user_id, chat_resync, chat_normal) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    #[derive(Clone)]
    struct I1State {
        user_id: Uuid,
        chat_resync: Uuid,
        chat_normal: Uuid,
        ws_connects: Arc<AtomicUsize>,
        msg_calls: Arc<AtomicUsize>,
        seen_hellos: Arc<Mutex<Vec<BTreeMap<Uuid, i64>>>>,
    }

    let state = I1State {
        user_id,
        chat_resync,
        chat_normal,
        ws_connects: Arc::new(AtomicUsize::new(0)),
        msg_calls: Arc::new(AtomicUsize::new(0)),
        seen_hellos: Arc::new(Mutex::new(Vec::new())),
    };

    let app = Router::new()
        .route(
            "/api/v1/ws-ticket",
            post(|| async {
                Json(WsTicketResponse {
                    ticket: "ticket-i1".to_string(),
                    expires_in_secs: 30,
                })
            }),
        )
        .route(
            "/api/v1/chats",
            get(|State(st): State<I1State>| async move {
                Json(vec![
                    make_chat_dto(st.chat_resync, "Resync", 100, st.user_id),
                    make_chat_dto(st.chat_normal, "Normal", 20, st.user_id),
                ])
            }),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages",
            get(
                |Path(chat_id): Path<Uuid>, State(st): State<I1State>| async move {
                    if st.msg_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(ApiError::new(ErrorCode::InternalError, "transient failure")),
                        )
                            .into_response();
                    }
                    Json(MessagesPageResponse {
                        messages: vec![make_message(
                            chat_id,
                            st.user_id,
                            100,
                            Uuid::new_v4(),
                            "resynced-msg",
                        )],
                        has_more_before: false,
                        has_more_after: false,
                    })
                    .into_response()
                },
            ),
        )
        .route(
            "/api/v1/ws",
            get(
                |ws: WebSocketUpgrade, State(st): State<I1State>| async move {
                    ws.on_upgrade(move |mut socket: WebSocket| async move {
                        let conn = st.ws_connects.fetch_add(1, Ordering::SeqCst);
                        if let Some(Ok(AxumWsMessage::Text(txt))) = socket.recv().await
                            && let Ok(ClientWsFrame::Hello { cursors, .. }) =
                                serde_json::from_str(&txt)
                        {
                            st.seen_hellos.lock().await.push(cursors);
                        }
                        let ack = ServerWsFrame::HelloAck {
                            chats: vec![
                                ChatSyncSummary {
                                    chat_id: st.chat_resync,
                                    last_event_seq: 100,
                                    last_msg_seq: 100,
                                    unread_count: 1,
                                    resync_required: true,
                                },
                                ChatSyncSummary {
                                    chat_id: st.chat_normal,
                                    last_event_seq: 20,
                                    last_msg_seq: 20,
                                    unread_count: 0,
                                    resync_required: false,
                                },
                            ],
                            online_user_ids: Vec::new(),
                            active_calls: Vec::new(),
                            negotiated_capabilities: Vec::new(),
                        };
                        let _ = socket
                            .send(AxumWsMessage::Text(
                                serde_json::to_string(&ack).unwrap().into(),
                            ))
                            .await;
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        if conn == 0 {
                            drop(socket);
                        } else {
                            let frame = ServerWsFrame::MessageCreated {
                                chat_id: st.chat_normal,
                                event_seq: 16,
                                message: Box::new(make_message(
                                    st.chat_normal,
                                    st.user_id,
                                    16,
                                    Uuid::new_v4(),
                                    "live-normal",
                                )),
                            };
                            let _ = socket
                                .send(AxumWsMessage::Text(
                                    serde_json::to_string(&frame).unwrap().into(),
                                ))
                                .await;
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    })
                },
            ),
        )
        .with_state(state.clone());

    let http = HttpClient::new(&spawn_router(app).await).unwrap();
    http.set_tokens(Some(SessionTokens {
        access_token: "tok".to_string(),
        refresh_token: "ref".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 900,
    }))
    .await;

    let mut app_state = AppState::new();
    app_state.replace_chats(vec![
        make_chat_dto(chat_resync, "Resync", 10, user_id),
        make_chat_dto(chat_normal, "Normal", 15, user_id),
    ]);

    let ws_client = WsSyncClient::new(http).with_backoff(BackoffPolicy {
        base_ms: 20,
        max_ms: 40,
        jitter_ratio: 0.0,
    });
    let (handle, mut rx) = ws_client.spawn(app_state.chat_cursors.clone());

    let (mut saw_err, mut saw_resynced, mut saw_live) = (false, false, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !saw_live {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            let is_err = matches!(ev, WsSyncEvent::ResyncError(_));
            let is_resynced = matches!(ev, WsSyncEvent::MessagesResynced { .. });
            let is_live = matches!(
                ev,
                WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
                    chat_id,
                    event_seq: 16,
                    ..
                }) if chat_id == chat_normal
            );
            app_state.apply_ws_sync_event(ev);
            if is_err {
                saw_err = true;
                assert_eq!(app_state.chat_cursors.get(&chat_resync), Some(&10));
                assert_eq!(app_state.chat_cursors.get(&chat_normal), Some(&15));
            }
            if is_resynced {
                saw_resynced = true;
                assert_eq!(app_state.chat_cursors.get(&chat_resync), Some(&100));
                assert_eq!(app_state.chat_cursors.get(&chat_normal), Some(&15));
            }
            if is_live {
                saw_live = true;
                assert_eq!(app_state.chat_cursors.get(&chat_normal), Some(&16));
            }
        }
    }
    handle.stop();

    assert!(saw_err && saw_resynced && saw_live);
    let hellos = state.seen_hellos.lock().await;
    assert!(hellos.len() >= 2);
    assert_eq!(hellos[1].get(&chat_resync), Some(&10));
    assert_eq!(hellos[1].get(&chat_normal), Some(&15));
}

// ---------------------------------------------------------------------------
// 12. Regression I2: await_hello_ack emits Frame/AuthFailed/ProtocolError
// ---------------------------------------------------------------------------

async fn run_hello_ack_handshake_case(
    first_frame: String,
    reconnect_to_ack: bool,
) -> (Vec<WsSyncEvent>, usize) {
    let connects = Arc::new(AtomicUsize::new(0));
    let connects_ref = connects.clone();
    let app = Router::new()
        .route(
            "/api/v1/ws-ticket",
            post(|| async {
                Json(WsTicketResponse {
                    ticket: "t-i2".to_string(),
                    expires_in_secs: 30,
                })
            }),
        )
        .route(
            "/api/v1/ws",
            get(move |ws: WebSocketUpgrade| {
                let connects = connects_ref.clone();
                let first_frame = first_frame.clone();
                async move {
                    ws.on_upgrade(move |mut socket: WebSocket| async move {
                        let n = connects.fetch_add(1, Ordering::SeqCst);
                        let _ = socket.recv().await;
                        if n == 0 || !reconnect_to_ack {
                            let _ = socket.send(AxumWsMessage::Text(first_frame.into())).await;
                        } else {
                            let ack = ServerWsFrame::HelloAck {
                                chats: Vec::new(),
                                online_user_ids: Vec::new(),
                                active_calls: Vec::new(),
                                negotiated_capabilities: Vec::new(),
                            };
                            let _ = socket
                                .send(AxumWsMessage::Text(
                                    serde_json::to_string(&ack).unwrap().into(),
                                ))
                                .await;
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    })
                }
            }),
        );

    let http = HttpClient::new(&spawn_router(app).await).unwrap();
    http.set_tokens(Some(SessionTokens {
        access_token: "tok".to_string(),
        refresh_token: "ref".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 900,
    }))
    .await;
    let ws = WsSyncClient::new(http).with_backoff(BackoffPolicy {
        base_ms: 20,
        max_ms: 40,
        jitter_ratio: 0.0,
    });
    let (handle, mut rx) = ws.spawn(BTreeMap::new());
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
            let done = if reconnect_to_ack {
                matches!(ev, WsSyncEvent::StateChanged(WsConnectionState::Connected))
            } else {
                matches!(
                    ev,
                    WsSyncEvent::StateChanged(WsConnectionState::Disconnected)
                )
            };
            events.push(ev);
            if done {
                break;
            }
        }
    }
    handle.stop();
    (events, connects.load(Ordering::SeqCst))
}

#[tokio::test]
async fn ws_await_hello_ack_emits_events_for_revoked_auth_error_and_malformed_json() {
    let revoked_json = serde_json::to_string(&ServerWsFrame::SessionRevoked {
        session_id: Uuid::new_v4(),
    })
    .unwrap();
    let (evs_a, connects_a) = run_hello_ack_handshake_case(revoked_json, false).await;
    assert!(
        evs_a
            .iter()
            .any(|e| matches!(e, WsSyncEvent::Frame(ServerWsFrame::SessionRevoked { .. })))
    );
    assert_eq!(connects_a, 1);

    let disabled_json = serde_json::to_string(&ServerWsFrame::Error {
        error: ApiError::new(ErrorCode::UserDisabled, "account disabled"),
    })
    .unwrap();
    let (evs_b, connects_b) = run_hello_ack_handshake_case(disabled_json, false).await;
    assert!(
        evs_b
            .iter()
            .any(|e| matches!(e, WsSyncEvent::AuthFailed(_)))
    );
    assert_eq!(connects_b, 1);

    let (evs_c, connects_c) = run_hello_ack_handshake_case("{{{bad-json".to_string(), true).await;
    assert!(
        evs_c
            .iter()
            .any(|e| matches!(e, WsSyncEvent::ProtocolError(_)))
    );
    assert_eq!(connects_c, 2);
}

// ---------------------------------------------------------------------------
// 13. Regression I4: ChatCreated cursor tracking + HelloAck removes absent chats
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_chat_created_tracks_cursor_and_hello_ack_removes_absent_chats() {
    use tokio::sync::Mutex;

    let (user_id, chat_created_id) = (Uuid::new_v4(), Uuid::new_v4());
    let ws_connects = Arc::new(AtomicUsize::new(0));
    let seen_hellos: Arc<Mutex<Vec<BTreeMap<Uuid, i64>>>> = Arc::new(Mutex::new(Vec::new()));
    let (connects_ref, hellos_ref) = (ws_connects.clone(), seen_hellos.clone());

    let app = Router::new()
        .route(
            "/api/v1/ws-ticket",
            post(|| async {
                Json(WsTicketResponse {
                    ticket: "t-i4".to_string(),
                    expires_in_secs: 30,
                })
            }),
        )
        .route(
            "/api/v1/ws",
            get(move |ws: WebSocketUpgrade| {
                let (connects, hellos) = (connects_ref.clone(), hellos_ref.clone());
                async move {
                    ws.on_upgrade(move |mut socket: WebSocket| async move {
                        let n = connects.fetch_add(1, Ordering::SeqCst);
                        if let Some(Ok(AxumWsMessage::Text(txt))) = socket.recv().await
                            && let Ok(ClientWsFrame::Hello { cursors, .. }) =
                                serde_json::from_str(&txt)
                        {
                            hellos.lock().await.push(cursors);
                        }
                        let ack = ServerWsFrame::HelloAck {
                            chats: Vec::new(),
                            online_user_ids: Vec::new(),
                            active_calls: Vec::new(),
                            negotiated_capabilities: Vec::new(),
                        };
                        let _ = socket
                            .send(AxumWsMessage::Text(
                                serde_json::to_string(&ack).unwrap().into(),
                            ))
                            .await;
                        if n == 0 {
                            let created = ServerWsFrame::ChatCreated {
                                chat: Box::new(make_chat_dto(
                                    chat_created_id,
                                    "NewChat",
                                    7,
                                    user_id,
                                )),
                            };
                            let _ = socket
                                .send(AxumWsMessage::Text(
                                    serde_json::to_string(&created).unwrap().into(),
                                ))
                                .await;
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            drop(socket);
                        } else {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    })
                }
            }),
        );

    let http = HttpClient::new(&spawn_router(app).await).unwrap();
    http.set_tokens(Some(SessionTokens {
        access_token: "tok".to_string(),
        refresh_token: "ref".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 900,
    }))
    .await;

    let ws = WsSyncClient::new(http).with_backoff(BackoffPolicy {
        base_ms: 20,
        max_ms: 40,
        jitter_ratio: 0.0,
    });
    let (handle, mut rx) = ws.spawn(BTreeMap::new());
    let mut connected_count = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && connected_count < 2 {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await
            && matches!(ev, WsSyncEvent::StateChanged(WsConnectionState::Connected))
        {
            connected_count += 1;
        }
    }
    handle.stop();

    let hellos = seen_hellos.lock().await;
    assert!(hellos.len() >= 2);
    assert_eq!(hellos[1].get(&chat_created_id), Some(&7));

    // Part B: AppState::apply_ws_sync_event(HelloAck) removes local chats/cursors absent from ack
    let (chat_kept, chat_stale, chat_cursor_only) =
        (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut app_state = AppState::new();
    app_state.replace_chats(vec![
        make_chat_dto(chat_kept, "Kept", 10, user_id),
        make_chat_dto(chat_stale, "Stale", 5, user_id),
    ]);
    app_state.chat_cursors.insert(chat_cursor_only, 3);
    app_state.selected_chat_id = Some(chat_stale);

    app_state.apply_ws_sync_event(WsSyncEvent::HelloAck {
        chats: vec![ChatSyncSummary {
            chat_id: chat_kept,
            last_event_seq: 10,
            last_msg_seq: 10,
            unread_count: 0,
            resync_required: false,
        }],
        online_user_ids: Vec::new(),
        active_calls: Vec::new(),
        removed_chat_ids: Vec::new(),
        resync_chat_ids: Vec::new(),
    });

    assert!(app_state.chats.contains_key(&chat_kept));
    assert!(!app_state.chats.contains_key(&chat_stale));
    assert!(!app_state.chat_cursors.contains_key(&chat_stale));
    assert!(!app_state.chat_cursors.contains_key(&chat_cursor_only));
    assert_eq!(app_state.selected_chat_id, None);
}

#[test]
fn ws_message_created_does_not_corrupt_historical_window_with_has_newer() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();

    let mut state = AppState::new();
    state.me = Some(make_user(alice_id, "alice", "Alice"));
    let mut chat_dto = make_chat_dto(chat_id, "General", 200, alice_id);
    chat_dto.last_msg_seq = 200;
    chat_dto.last_read_seq = 200;
    chat_dto.unread_count = 0;
    state.replace_chats(vec![chat_dto]);

    // Load historical window [1..=50] with has_more_after = true.
    let historical: Vec<MessageDto> = (1..=50)
        .map(|seq| make_message(chat_id, bob_id, seq, Uuid::new_v4(), &format!("msg-{seq}")))
        .collect();
    let msg_25_id = historical[24].id;
    let msg_10 = historical[9].clone();
    state.replace_chat_messages(
        chat_id,
        MessagesPageResponse {
            messages: historical,
            has_more_before: false,
            has_more_after: true,
        },
    );
    assert_eq!(state.has_newer_by_chat.get(&chat_id), Some(&true));
    assert_eq!(state.messages_by_chat[&chat_id].len(), 50);

    // Incoming WS MessageCreated #201 beyond historical window must NOT be appended to [1..=50],
    // while chat preview, last_msg_seq, unread_count, and revision still update.
    let rev_before = state.revision;
    let incoming_201 = make_message(chat_id, bob_id, 201, Uuid::new_v4(), "latest from bob");
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 201,
        message: Box::new(incoming_201),
    }));

    let msgs = &state.messages_by_chat[&chat_id];
    assert_eq!(msgs.len(), 50);
    assert_eq!(msgs.first().map(|m| m.seq), Some(1));
    assert_eq!(msgs.last().map(|m| m.seq), Some(50));
    assert_eq!(state.has_newer_by_chat.get(&chat_id), Some(&true));
    assert!(state.revision > rev_before);

    let chat = &state.chats[&chat_id];
    assert_eq!(chat.last_msg_seq, 201);
    assert_eq!(chat.unread_count, 1);
    assert!(
        chat.last_message_preview
            .as_deref()
            .is_some_and(|p| p.contains("latest from bob"))
    );

    // Editing #25 inside the historical window still updates #25 in place.
    let edited_at = Utc::now();
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageEdited {
        chat_id,
        event_seq: 202,
        message_id: msg_25_id,
        body: "edited-25".to_string(),
        edited_at,
    }));
    let msg_25 = state.messages_by_chat[&chat_id]
        .iter()
        .find(|m| m.id == msg_25_id)
        .expect("#25 must remain in historical window");
    assert_eq!(msg_25.body, "edited-25");
    assert_eq!(msg_25.edited_at, Some(edited_at));

    // In-window upsert (same id as #10) still updates #10 in place without growing the window.
    let mut updated_10 = msg_10;
    updated_10.body = "updated-10".to_string();
    state.on_send_message_ack(updated_10);
    assert_eq!(state.messages_by_chat[&chat_id].len(), 50);
    assert_eq!(state.messages_by_chat[&chat_id][9].body, "updated-10");

    // Own send ack (#202) beyond historical window still clears outbox and advances last_msg_seq
    // without injecting a gap into [1..=50].
    let own_client_id = Uuid::new_v4();
    state.enqueue_outbox(OutboxEntry::new(
        own_client_id,
        chat_id,
        "own latest".to_string(),
        None,
        Vec::new(),
    ));
    assert_eq!(state.outbox.len(), 1);
    let ack_202 = make_message(chat_id, alice_id, 202, own_client_id, "own latest");
    state.on_send_message_ack(ack_202);
    assert!(state.outbox.is_empty());
    assert_eq!(state.messages_by_chat[&chat_id].len(), 50);
    assert_eq!(
        state.messages_by_chat[&chat_id].last().map(|m| m.seq),
        Some(50)
    );
    assert_eq!(state.chats[&chat_id].last_msg_seq, 202);
}

#[test]
fn set_status_banner_increments_seq_on_repeated_identical_errors() {
    let mut state = AppState::new();
    assert_eq!(state.status_banner, None);
    assert_eq!(state.status_banner_seq, 0);
    assert_eq!(state.snapshot().status_banner_seq, 0);

    let rev0 = state.revision;
    state.set_status_banner(Some("Failed to jump to latest messages".to_string()));
    assert_eq!(
        state.status_banner.as_deref(),
        Some("Failed to jump to latest messages")
    );
    assert_eq!(state.status_banner_seq, 1);
    assert!(state.revision > rev0);
    let snap1 = state.snapshot();
    assert_eq!(snap1.status_banner_seq, 1);
    assert_eq!(
        snap1.status_banner.as_deref(),
        Some("Failed to jump to latest messages")
    );

    // Identical second error must still increment status_banner_seq and revision.
    let rev1 = state.revision;
    state.set_status_banner(Some("Failed to jump to latest messages".to_string()));
    assert_eq!(state.status_banner_seq, 2);
    assert!(state.revision > rev1);
    assert_eq!(state.snapshot().status_banner_seq, 2);

    // Clearing the banner bumps revision without incrementing status_banner_seq.
    let rev2 = state.revision;
    state.set_status_banner(None);
    assert_eq!(state.status_banner, None);
    assert_eq!(state.status_banner_seq, 2);
    assert!(state.revision > rev2);
    assert_eq!(state.snapshot().status_banner_seq, 2);

    // WS error paths also route through set_status_banner and increment status_banner_seq.
    state.apply_ws_sync_event(WsSyncEvent::ProtocolError("ws err".to_string()));
    assert_eq!(state.status_banner_seq, 3);
    state.apply_server_ws_frame(ServerWsFrame::Error {
        error: ApiError::new(ErrorCode::InternalError, "server err"),
    });
    assert_eq!(state.status_banner_seq, 4);
}
