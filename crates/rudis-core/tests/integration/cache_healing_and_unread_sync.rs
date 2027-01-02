//! Unmocked integration tests for:
//! 1. Disk `AttachmentCache` self-healing of 0-byte and corrupt cached files with bounded retry.
//! 2. `ServerWsFrame::MessageDeleted` unread count synchronization.
//! 3. WebSocket disconnect during an incoming call followed by `HelloAck` resync clearing stale ring.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::SinkExt;
use rudis_core::{
    AppState, AttachmentCache, AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig,
    CoreCommand, CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore,
    InMemoryStorage, MockMediaEngine, NoopNotificationSink, NotificationSink, StateStorage,
    StorageError, StoredFileEntry, WsConnectionState, WsSyncEvent,
};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, CallKind, CallParticipantDto, CallParticipantState,
    CallStatus, CallSummaryDto, ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, ChatSyncSummary,
    ClientWsFrame, ErrorCode, MessageDto, MessagesPageResponse, ServerWsFrame, UserDto, UserKind,
    UserSummaryDto, WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Real filesystem-backed temporary StateStorage for disk cache tests
// ---------------------------------------------------------------------------

struct TempFsStorage {
    root: PathBuf,
}

impl TempFsStorage {
    fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).expect("create temp cache root");
        Self { root }
    }

    fn resolve(&self, rel_path: &str) -> PathBuf {
        self.root.join(rel_path)
    }

    fn collect_files(
        base: &Path,
        dir: &Path,
        out: &mut Vec<StoredFileEntry>,
    ) -> Result<(), StorageError> {
        let entries = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(StorageError::Io(err.to_string())),
        };
        for entry in entries {
            let entry = entry.map_err(|err| StorageError::Io(err.to_string()))?;
            let path = entry.path();
            if path.is_dir() {
                Self::collect_files(base, &path, out)?;
            } else if path.is_file() {
                let meta = entry
                    .metadata()
                    .map_err(|err| StorageError::Io(err.to_string()))?;
                let modified_unix_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                let rel = path
                    .strip_prefix(base)
                    .map_err(|err| StorageError::Io(err.to_string()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(StoredFileEntry {
                    rel_path: rel,
                    size_bytes: meta.len(),
                    modified_unix_ms,
                });
            }
        }
        Ok(())
    }
}

impl Drop for TempFsStorage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl StateStorage for TempFsStorage {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let path = self.resolve(rel_path);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let path = self.resolve(rel_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| StorageError::Io(err.to_string()))?;
        }
        std::fs::write(&path, bytes).map_err(|err| StorageError::Io(err.to_string()))
    }

    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError> {
        let path = self.resolve(rel_path);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError> {
        let dir = self.resolve(rel_dir);
        let mut out = Vec::new();
        Self::collect_files(&self.root, &dir, &mut out)?;
        Ok(out)
    }

    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError> {
        let dir = self.resolve(rel_dir);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Encodes a valid minimal 1-frame GIF89a image.
fn encode_minimal_gif(w: u16, h: u16) -> Vec<u8> {
    let mut lzw_bytes = Vec::new();
    let mut bit_buf: u32 = 0;
    let mut bit_count: u32 = 0;
    let mut push_code = |code: u16, size: u32| {
        bit_buf |= u32::from(code) << bit_count;
        bit_count += size;
        while bit_count >= 8 {
            lzw_bytes.push((bit_buf & 0xFF) as u8);
            bit_buf >>= 8;
            bit_count -= 8;
        }
    };

    let mut rem = usize::from(w) * usize::from(h);
    let mut code_size: u32 = 3;
    let mut next_code: u16 = 6;
    let mut cur_len: usize = 1;
    let mut first_after_clear = true;
    push_code(4, code_size); // Clear

    while rem > 0 {
        let take = rem.min(cur_len);
        let code = if take == 1 { 0 } else { (take + 4) as u16 };
        push_code(code, code_size);
        rem -= take;
        if first_after_clear {
            first_after_clear = false;
        } else {
            next_code += 1;
            if next_code == (1 << code_size) && code_size < 12 {
                code_size += 1;
            }
        }
        if rem > 0 {
            if next_code >= 4096 {
                push_code(4, code_size);
                code_size = 3;
                next_code = 6;
                cur_len = 1;
                first_after_clear = true;
            } else {
                cur_len += 1;
            }
        }
    }
    push_code(5, code_size); // EOI
    if bit_count > 0 {
        lzw_bytes.push((bit_buf & 0xFF) as u8);
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"GIF89a");
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&[0x80, 0x00, 0x00]); // GCT flag, 2 colors
    out.extend_from_slice(&[0x20, 0xD0, 0x80, 0x00, 0x00, 0x00]);

    out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00]);
    out.push(0x2C);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.push(0x00);
    out.push(2);
    for chunk in lzw_bytes.chunks(255) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out.push(0x00);
    out.push(0x3B);
    out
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
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

// ---------------------------------------------------------------------------
// Test 1: Disk AttachmentCache self-healing (0-byte & corrupt files, bounded retry)
// ---------------------------------------------------------------------------

struct CacheHealingServer {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat: ChatDto,
    payloads: HashMap<Uuid, Vec<u8>>,
    hits_by_id: Mutex<HashMap<Uuid, usize>>,
}

impl CacheHealingServer {
    fn hits(&self, id: Uuid) -> usize {
        self.hits_by_id
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .unwrap_or(0)
    }
}

async fn ch_login(State(st): State<Arc<CacheHealingServer>>) -> impl IntoResponse {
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

async fn ch_refresh() -> impl IntoResponse {
    (
        StatusCode::UNAUTHORIZED,
        Json(ApiError::new(ErrorCode::SessionRevoked, "session revoked")),
    )
}

async fn ch_ws_ticket() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(WsTicketResponse {
            ticket: "ticket-1".to_string(),
            expires_in_secs: 30,
        }),
    )
}

async fn ch_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<CacheHealingServer>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |mut socket: WebSocket| async move {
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
        while let Some(Ok(msg)) = socket.recv().await {
            if matches!(msg, AxumWsMessage::Close(_)) {
                break;
            }
        }
    })
}

async fn ch_users(State(st): State<Arc<CacheHealingServer>>) -> impl IntoResponse {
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

async fn ch_chats(State(st): State<Arc<CacheHealingServer>>) -> impl IntoResponse {
    (StatusCode::OK, Json(vec![st.chat.clone()]))
}

async fn ch_messages() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(MessagesPageResponse {
            messages: Vec::new(),
            has_more_before: false,
            has_more_after: false,
        }),
    )
}

async fn ch_download_attachment(
    AxumPath(id): AxumPath<Uuid>,
    State(st): State<Arc<CacheHealingServer>>,
) -> impl IntoResponse {
    *st.hits_by_id.lock().unwrap().entry(id).or_insert(0) += 1;
    match st.payloads.get(&id) {
        Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[tokio::test]
async fn disk_cache_heals_zero_byte_and_corrupt_entries_without_infinite_retry() {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let chat = make_dm_chat(Uuid::new_v4(), &me, &peer);

    let att_zero = Uuid::new_v4();
    let att_corrupt = Uuid::new_v4();
    let att_server_corrupt = Uuid::new_v4();
    let att_empty_put = Uuid::new_v4();

    let valid_gif = encode_minimal_gif(4, 4);

    let mut payloads = HashMap::new();
    payloads.insert(att_zero, valid_gif.clone());
    payloads.insert(att_corrupt, valid_gif.clone());
    payloads.insert(att_server_corrupt, b"still-corrupt-from-server".to_vec());

    let server = Arc::new(CacheHealingServer {
        me: me.clone(),
        peer,
        session_id: Uuid::new_v4(),
        chat,
        payloads,
        hits_by_id: Mutex::new(HashMap::new()),
    });

    let app = Router::new()
        .route("/api/v1/auth/login", post(ch_login))
        .route("/api/v1/auth/refresh", post(ch_refresh))
        .route("/api/v1/ws-ticket", post(ch_ws_ticket))
        .route("/api/v1/ws", get(ch_ws))
        .route("/api/v1/users", get(ch_users))
        .route("/api/v1/chats", get(ch_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(ch_messages))
        .route("/api/v1/attachments/{id}", get(ch_download_attachment))
        .with_state(Arc::clone(&server));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let server_url = format!("http://{addr}");

    let storage = Arc::new(TempFsStorage::new("rudis-cache-heal"));
    let cache = AttachmentCache::new(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        &server_url,
        me.id,
    );

    // AttachmentCache::put must ignore empty slices without writing a 0-byte file.
    let _ = cache.put(att_empty_put, &[]).unwrap();
    assert!(
        storage
            .read_file(&cache.rel_path_for(att_empty_put))
            .unwrap()
            .is_none(),
        "AttachmentCache::put must not write 0-byte files to disk"
    );

    // Seed real disk cache with poisoned files:
    // - att_zero: 0-byte file
    // - att_corrupt: corrupt bytes ("corrupt")
    // - att_server_corrupt: corrupt bytes ("corrupt"), where server also returns corrupt bytes
    storage
        .write_file(&cache.rel_path_for(att_zero), &[])
        .unwrap();
    storage
        .write_file(&cache.rel_path_for(att_corrupt), b"corrupt")
        .unwrap();
    storage
        .write_file(&cache.rel_path_for(att_server_corrupt), b"corrupt")
        .unwrap();

    let runtime = CoreRuntime::with_config(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        Arc::new(InMemorySecretStore::new()),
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
    wait_until(Duration::from_secs(3), || {
        let snap = runtime.snapshot();
        snap.auth_phase == AuthPhase::Authenticated && snap.ws_state == WsConnectionState::Connected
    })
    .await;

    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: att_zero,
        user_initiated: false,
    });
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: att_corrupt,
        user_initiated: false,
    });
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: att_server_corrupt,
        user_initiated: false,
    });

    wait_until(Duration::from_secs(3), || {
        let snap = runtime.snapshot();
        snap.decoded_images.contains_key(&att_zero)
            && snap.decoded_images.contains_key(&att_corrupt)
            && matches!(
                snap.attachment_states.get(&att_server_corrupt),
                Some(AttachmentLoadState::Failed(_))
            )
    })
    .await;

    // Both poisoned entries were re-downloaded once and decoded into valid images.
    assert_eq!(server.hits(att_zero), 1);
    assert_eq!(server.hits(att_corrupt), 1);
    // Server-side corrupt attachment must fail after exactly one retry (no infinite loop).
    assert_eq!(server.hits(att_server_corrupt), 1);

    // On-disk cache must now contain the valid GIF bytes for both healed attachments.
    assert_eq!(
        storage
            .read_file(&cache.rel_path_for(att_zero))
            .unwrap()
            .as_deref(),
        Some(valid_gif.as_slice()),
        "0-byte cache file should be overwritten with valid bytes"
    );
    assert_eq!(
        storage
            .read_file(&cache.rel_path_for(att_corrupt))
            .unwrap()
            .as_deref(),
        Some(valid_gif.as_slice()),
        "corrupt cache file should be overwritten with valid bytes"
    );
    // Corrupt cache file whose server retry also failed must stay removed from disk.
    assert!(
        storage
            .read_file(&cache.rel_path_for(att_server_corrupt))
            .unwrap()
            .is_none(),
        "corrupt cache file should be removed when server retry also fails decode"
    );
}

// ---------------------------------------------------------------------------
// Test 2: MessageDeleted unread_count synchronization
// ---------------------------------------------------------------------------

#[test]
fn message_deleted_decrements_unread_only_for_unread_peer_messages_once() {
    let alice_id = Uuid::new_v4();
    let bob_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();

    let alice = make_user(alice_id, "alice", "Alice");
    let bob = make_user(bob_id, "bob", "Bob");
    let mut chat = make_dm_chat(chat_id, &alice, &bob);
    chat.last_read_seq = 1;
    chat.last_msg_seq = 1;
    chat.last_event_seq = 1;
    chat.unread_count = 0;

    let mut state = AppState::default();
    state.me = Some(alice);
    state.replace_chats(vec![chat]);

    // Seed seq=1 (already read peer message) via MessagesResynced.
    let read_peer_msg = make_message(chat_id, bob_id, 1, "already read");
    let read_peer_msg_id = read_peer_msg.id;
    state.apply_ws_sync_event(WsSyncEvent::MessagesResynced {
        chat_id,
        synced_event_seq: 1,
        page: MessagesPageResponse {
            messages: vec![read_peer_msg],
            has_more_before: false,
            has_more_after: false,
        },
    });

    // Incoming unread peer message (seq=2) -> unread_count = 1.
    let unread_peer_1 = make_message(chat_id, bob_id, 2, "unread 1");
    let unread_peer_1_id = unread_peer_1.id;
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 2,
        message: Box::new(unread_peer_1),
    }));

    // Own message (seq=3) -> unread_count stays 1.
    let own_msg = make_message(chat_id, alice_id, 3, "my reply");
    let own_msg_id = own_msg.id;
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 3,
        message: Box::new(own_msg),
    }));

    // Second unread peer message (seq=4) -> unread_count = 2.
    let unread_peer_2 = make_message(chat_id, bob_id, 4, "unread 2");
    let unread_peer_2_id = unread_peer_2.id;
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageCreated {
        chat_id,
        event_seq: 4,
        message: Box::new(unread_peer_2),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 2);

    // 1. Deleting an unread peer message decrements unread_count (2 -> 1).
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 5,
        message_id: unread_peer_1_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // 2. Duplicate MessageDeleted for the same id must NOT decrement again (stays 1).
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 6,
        message_id: unread_peer_1_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // 3. Deleting an already-read peer message (seq <= last_read_seq) must NOT change unread_count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 7,
        message_id: read_peer_msg_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // 4. Deleting own message must NOT change unread_count.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 8,
        message_id: own_msg_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 1);

    // 5. Deleting the remaining unread peer message brings unread_count cleanly to 0.
    state.apply_ws_sync_event(WsSyncEvent::Frame(ServerWsFrame::MessageDeleted {
        chat_id,
        event_seq: 9,
        message_id: unread_peer_2_id,
        deleted_at: Utc::now(),
    }));
    assert_eq!(state.chats[&chat_id].unread_count, 0);
}

// ---------------------------------------------------------------------------
// Test 3: WS disconnect during incoming call + HelloAck resync clears stale ring
// ---------------------------------------------------------------------------

struct RingtoneTrackingSink {
    ringing: AtomicBool,
    start_count: AtomicUsize,
    stop_count: AtomicUsize,
}

impl RingtoneTrackingSink {
    fn new() -> Self {
        Self {
            ringing: AtomicBool::new(false),
            start_count: AtomicUsize::new(0),
            stop_count: AtomicUsize::new(0),
        }
    }
}

impl NotificationSink for RingtoneTrackingSink {
    fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {}

    fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {
        self.ringing.store(true, Ordering::SeqCst);
        self.start_count.fetch_add(1, Ordering::SeqCst);
    }

    fn stop_ringtone(&self) {
        self.ringing.store(false, Ordering::SeqCst);
        self.stop_count.fetch_add(1, Ordering::SeqCst);
    }

    fn play_message_sound(&self) {}

    fn set_unread_badge(&self, _count: u32) {}
}

struct CallResyncServer {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat: ChatDto,
    ws_connections: AtomicUsize,
    active_calls_on_hello: Mutex<Vec<CallSummaryDto>>,
    ws_tx: Mutex<Option<mpsc::UnboundedSender<ServerWsFrame>>>,
    drop_ws: Notify,
}

impl CallResyncServer {
    fn push_ws(&self, frame: ServerWsFrame) {
        if let Some(tx) = self.ws_tx.lock().unwrap().as_ref() {
            let _ = tx.send(frame);
        }
    }
}

async fn cr_login(State(st): State<Arc<CallResyncServer>>) -> impl IntoResponse {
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

async fn cr_refresh() -> impl IntoResponse {
    (
        StatusCode::UNAUTHORIZED,
        Json(ApiError::new(ErrorCode::SessionRevoked, "session revoked")),
    )
}

async fn cr_ws_ticket() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(WsTicketResponse {
            ticket: "ticket-1".to_string(),
            expires_in_secs: 30,
        }),
    )
}

async fn cr_users(State(st): State<Arc<CallResyncServer>>) -> impl IntoResponse {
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

async fn cr_chats(State(st): State<Arc<CallResyncServer>>) -> impl IntoResponse {
    (StatusCode::OK, Json(vec![st.chat.clone()]))
}

async fn cr_messages() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(MessagesPageResponse {
            messages: Vec::new(),
            has_more_before: false,
            has_more_after: false,
        }),
    )
}

async fn cr_ws(ws: WebSocketUpgrade, State(st): State<Arc<CallResyncServer>>) -> impl IntoResponse {
    ws.on_upgrade(move |mut socket: WebSocket| async move {
        let (tx, mut rx) = mpsc::unbounded_channel::<ServerWsFrame>();
        *st.ws_tx.lock().unwrap() = Some(tx);

        while let Some(Ok(msg)) = socket.recv().await {
            if let AxumWsMessage::Text(txt) = msg
                && let Ok(ClientWsFrame::Hello { .. }) = serde_json::from_str::<ClientWsFrame>(&txt)
            {
                let active_calls = st.active_calls_on_hello.lock().unwrap().clone();
                let ack = ServerWsFrame::HelloAck {
                    chats: vec![ChatSyncSummary {
                        chat_id: st.chat.id,
                        last_event_seq: 0,
                        last_msg_seq: 0,
                        unread_count: 0,
                        resync_required: false,
                    }],
                    online_user_ids: vec![st.me.id, st.peer.id],
                    active_calls,
                    negotiated_capabilities: Vec::new(),
                };
                let _ = socket
                    .send(AxumWsMessage::Text(
                        serde_json::to_string(&ack).unwrap().into(),
                    ))
                    .await;
                st.ws_connections.fetch_add(1, Ordering::SeqCst);
                break;
            }
        }

        loop {
            tokio::select! {
                () = st.drop_ws.notified() => {
                    let _ = socket.close().await;
                    break;
                }
                maybe_frame = rx.recv() => {
                    let Some(frame) = maybe_frame else { break; };
                    if socket
                        .send(AxumWsMessage::Text(
                            serde_json::to_string(&frame).unwrap().into(),
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                maybe_msg = socket.recv() => {
                    match maybe_msg {
                        Some(Ok(AxumWsMessage::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
            }
        }
    })
}

#[tokio::test]
async fn ws_disconnect_during_call_resyncs_via_hello_ack_and_clears_ringing() {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let chat = make_dm_chat(Uuid::new_v4(), &me, &peer);

    let server = Arc::new(CallResyncServer {
        me: me.clone(),
        peer: peer.clone(),
        session_id: Uuid::new_v4(),
        chat: chat.clone(),
        ws_connections: AtomicUsize::new(0),
        active_calls_on_hello: Mutex::new(Vec::new()),
        ws_tx: Mutex::new(None),
        drop_ws: Notify::new(),
    });

    let app = Router::new()
        .route("/api/v1/auth/login", post(cr_login))
        .route("/api/v1/auth/refresh", post(cr_refresh))
        .route("/api/v1/ws-ticket", post(cr_ws_ticket))
        .route("/api/v1/ws", get(cr_ws))
        .route("/api/v1/users", get(cr_users))
        .route("/api/v1/chats", get(cr_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(cr_messages))
        .with_state(Arc::clone(&server));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let server_url = format!("http://{addr}");

    let notifications = Arc::new(RingtoneTrackingSink::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::clone(&notifications) as Arc<dyn NotificationSink>,
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            default_server_url: Some(server_url.clone()),
            ws_backoff: BackoffPolicy {
                base_ms: 20,
                max_ms: 60,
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
    wait_until(Duration::from_secs(3), || {
        let snap = runtime.snapshot();
        snap.auth_phase == AuthPhase::Authenticated
            && snap.ws_state == WsConnectionState::Connected
            && server.ws_connections.load(Ordering::SeqCst) == 1
    })
    .await;

    // 1. Server delivers an incoming DM call over real WS -> local incoming_call & ringtone start.
    let call_id = Uuid::new_v4();
    let incoming_call = CallSummaryDto {
        id: call_id,
        chat_id: chat.id,
        kind: CallKind::Dm,
        status: CallStatus::Ringing,
        started_by: peer.id,
        started_at: Utc::now(),
        participants: vec![
            CallParticipantDto {
                user_id: peer.id,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: Some(Utc::now()),
            },
            CallParticipantDto {
                user_id: me.id,
                state: CallParticipantState::Ringing,
                muted: false,
                deafened: false,
                camera_on: false,
                joined_at: None,
            },
        ],
    };
    server.push_ws(ServerWsFrame::CallRinging {
        call: Box::new(incoming_call),
    });

    wait_until(Duration::from_secs(2), || {
        let snap = runtime.snapshot();
        snap.incoming_call
            .as_ref()
            .is_some_and(|c| c.call_id == call_id)
            && notifications.ringing.load(Ordering::SeqCst)
    })
    .await;
    assert_eq!(notifications.start_count.load(Ordering::SeqCst), 1);

    // 2. Call ends on server while WS drops (no CallEnded frame delivered); next HelloAck has empty active_calls.
    server.active_calls_on_hello.lock().unwrap().clear();
    server.drop_ws.notify_waiters();

    // 3. Client reconnects, receives HelloAck without the call, and cleanly clears incoming_call + ringtone.
    wait_until(Duration::from_secs(3), || {
        let snap = runtime.snapshot();
        server.ws_connections.load(Ordering::SeqCst) >= 2
            && snap.ws_state == WsConnectionState::Connected
            && snap.incoming_call.is_none()
            && snap.active_call.is_none()
            && !notifications.ringing.load(Ordering::SeqCst)
    })
    .await;

    let snap = runtime.snapshot();
    assert!(snap.incoming_call.is_none());
    assert!(snap.active_call.is_none());
    assert!(
        snap.chats
            .iter()
            .find(|c| c.id == chat.id)
            .is_some_and(|c| c.active_call_id.is_none()),
        "chat active_call_id must also be cleared after HelloAck without active calls"
    );
    assert!(
        notifications.stop_count.load(Ordering::SeqCst) >= 1,
        "ringtone must be explicitly stopped after HelloAck resync"
    );
}
