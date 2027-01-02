//! Stage 4 Task 8 integration tests:
//! - Persistent per-account FIFO DiskOutbox (`outbox.json`), `Sending -> Queued` normalization,
//!   `HelloAck` duplicate-send guard, `session_epoch` logout guard, `400 AttachmentInvalid`.
//! - `Survival` chat savings: resync `limit=20`, `Typing` 6s throttle, avatar `ETag`/`304`,
//!   chunked resumable uploads (`16 KiB` chunks in `Survival`), auto-preview pause until
//!   `user_initiated == true`.
//! - B4 non-blocking GIF pipeline: `chat_generation` + `CancellationToken` revert to `Idle`,
//!   two-phase GIF keeping `in_flight_image_previews` until Phase 2, `2s -> 5s -> 15s` auto-retry
//!   + `HelloAck` reset of transient `Failed`, 10 GIFs + 1 stalled never blocking text.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::SinkExt;
use rudis_core::{
    AppStateSnapshot, AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand,
    CoreRuntime, CoreRuntimeConfig, CountingUiWaker, DiskOutbox, DiskOutboxEntry, DiskOutboxStatus,
    IMAGE_PREVIEW_RETRY_DELAYS, InMemorySecretStore, InMemoryStorage, MemoryPartFileStorage,
    MemoryTrimLevel, MockMediaEngine, NoopNotificationSink, OUTBOX_ATTACHMENT_EXPIRED_MESSAGE,
    OUTBOX_STORAGE_PATH, OutboxStatus, PartFileStorage, StateStorage, WsConnectionState,
    outbox_backoff_delay,
};
use rudis_proto::{
    ApiError, AttachmentDto, AttachmentKind, AttachmentUploadMode, AuthResponse, AuthTokensDto,
    ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, ChatSyncSummary, ClientWsFrame,
    EffectiveNetworkMode, ErrorCode, MessageDto, MessagesPageResponse,
    ResumableUploadChunkResponse, ResumableUploadInitRequest, ResumableUploadInitResponse,
    ResumableUploadStatus, SendMessageRequest, ServerWsFrame, UserDto, UserKind, UserSummaryDto,
    WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Minimal deterministic image/GIF encoders
// ---------------------------------------------------------------------------

fn encode_minimal_animated_gif(w: u16, h: u16, frame_count: usize) -> Vec<u8> {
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
    push_code(4, code_size);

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
    push_code(5, code_size);
    if bit_count > 0 {
        lzw_bytes.push((bit_buf & 0xFF) as u8);
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"GIF89a");
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&[0x80, 0x00, 0x00]);
    out.extend_from_slice(&[0x20, 0xD0, 0x80, 0x00, 0x00, 0x00]);

    for _ in 0..frame_count {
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
    }
    out.push(0x3B);
    out
}

fn encode_solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut buf = Vec::new();
    let img = image::RgbaImage::from_fn(w, h, |_, _| image::Rgba(rgba));
    let dyn_img = image::DynamicImage::ImageRgba8(img);
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .expect("encode png");
    buf
}

// ---------------------------------------------------------------------------
// Configurable loopback mock server
// ---------------------------------------------------------------------------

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

type SeenRangeHeaders = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

enum AttachmentBehavior {
    Bytes(Vec<u8>),
    FailThenOk {
        remaining_failures: AtomicUsize,
        status: StatusCode,
        bytes: Vec<u8>,
    },
    HoldThenBytes {
        started: Arc<Notify>,
        release: Arc<Notify>,
        bytes: Vec<u8>,
    },
    TruncateFirstThenRange {
        bytes: Vec<u8>,
        split_at: usize,
        etag: String,
        release_drop: Arc<Notify>,
        seen_ranges: SeenRangeHeaders,
    },
}

struct MockServerState {
    user: UserDto,
    chat_a: ChatDto,
    chat_b: ChatDto,
    send_behaviors: Mutex<VecDeque<SendBehavior>>,
    send_hits: AtomicUsize,
    sent_bodies: Mutex<Vec<String>>,
    sent_attachment_ids: Mutex<Vec<Vec<Uuid>>>,
    next_seq: AtomicUsize,
    message_query_limits: Mutex<Vec<(Uuid, Option<u32>)>>,
    typing_frames_received: AtomicUsize,
    ws_kick_tx: tokio::sync::broadcast::Sender<()>,
    avatar_bytes: Mutex<Vec<u8>>,
    avatar_etag: Mutex<String>,
    avatar_200_hits: AtomicUsize,
    avatar_304_hits: AtomicUsize,
    attachments: Mutex<HashMap<Uuid, Arc<AttachmentBehavior>>>,
    attachment_hits: Mutex<HashMap<Uuid, usize>>,
    resumable_chunk_sizes: Mutex<Vec<usize>>,
    resumable_uploads: Mutex<HashMap<Uuid, Vec<u8>>>,
}

impl MockServerState {
    fn new() -> Arc<Self> {
        let user_id = Uuid::new_v4();
        let peer_id = Uuid::new_v4();
        let now = Utc::now();
        let user = UserDto {
            id: user_id,
            username: Some("alice".to_string()),
            display_name: "Alice".to_string(),
            kind: UserKind::Registered,
            is_admin: true,
            avatar_hash: None,
            last_seen_at: None,
            created_at: now,
            disabled_at: None,
        };
        let make_chat = |title: &str| ChatDto {
            id: Uuid::new_v4(),
            kind: ChatKind::Group,
            title: Some(title.to_string()),
            members: vec![
                ChatMemberDto {
                    user_id,
                    username: Some("alice".to_string()),
                    display_name: "Alice".to_string(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Owner,
                    avatar_hash: None,
                    online: true,
                    last_seen_at: None,
                    joined_at: now,
                },
                ChatMemberDto {
                    user_id: peer_id,
                    username: Some("bob".to_string()),
                    display_name: "Bob".to_string(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Member,
                    avatar_hash: None,
                    online: false,
                    last_seen_at: None,
                    joined_at: now,
                },
            ],
            last_msg_seq: 0,
            last_event_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message: None,
            active_call: None,
            created_at: now,
        };
        let (ws_kick_tx, _) = tokio::sync::broadcast::channel(16);
        Arc::new(Self {
            user,
            chat_a: make_chat("Chat A"),
            chat_b: make_chat("Chat B"),
            send_behaviors: Mutex::new(VecDeque::new()),
            send_hits: AtomicUsize::new(0),
            sent_bodies: Mutex::new(Vec::new()),
            sent_attachment_ids: Mutex::new(Vec::new()),
            next_seq: AtomicUsize::new(1),
            message_query_limits: Mutex::new(Vec::new()),
            typing_frames_received: AtomicUsize::new(0),
            ws_kick_tx,
            avatar_bytes: Mutex::new(encode_solid_png(8, 8, [40, 120, 220, 255])),
            avatar_etag: Mutex::new("\"av-etag-v1\"".to_string()),
            avatar_200_hits: AtomicUsize::new(0),
            avatar_304_hits: AtomicUsize::new(0),
            attachments: Mutex::new(HashMap::new()),
            attachment_hits: Mutex::new(HashMap::new()),
            resumable_chunk_sizes: Mutex::new(Vec::new()),
            resumable_uploads: Mutex::new(HashMap::new()),
        })
    }

    fn hits_for(&self, id: Uuid) -> usize {
        self.attachment_hits
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .unwrap_or(0)
    }
}

async fn spawn_mock_server(state: Arc<MockServerState>) -> String {
    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route(
            "/api/v1/auth/logout",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route(
            "/api/v1/chats/{id}/messages",
            get(handle_get_messages).post(handle_send_message),
        )
        .route("/api/v1/chats/{id}/uploads/init", post(handle_upload_init))
        .route("/api/v1/uploads/{id}/chunk", put(handle_upload_chunk))
        .route(
            "/api/v1/uploads/{id}/complete",
            post(handle_upload_complete),
        )
        .route("/api/v1/users/{id}/avatar", get(handle_avatar))
        .route("/api/v1/attachments/{id}", get(handle_attachment))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_login(State(st): State<Arc<MockServerState>>) -> Json<AuthResponse> {
    Json(AuthResponse {
        user: st.user.clone(),
        tokens: AuthTokensDto {
            access_token: "access-token".to_string(),
            refresh_token: "refresh-token".to_string(),
            expires_in_secs: 3600,
            session_id: Uuid::new_v4(),
        },
    })
}

async fn handle_users(State(st): State<Arc<MockServerState>>) -> Json<Vec<UserSummaryDto>> {
    Json(vec![UserSummaryDto {
        id: st.user.id,
        username: st.user.username.clone(),
        display_name: st.user.display_name.clone(),
        kind: st.user.kind,
        avatar_hash: None,
        online: true,
        last_seen_at: None,
    }])
}

async fn handle_chats(State(st): State<Arc<MockServerState>>) -> Json<Vec<ChatDto>> {
    Json(vec![st.chat_a.clone(), st.chat_b.clone()])
}

#[derive(serde::Deserialize)]
struct MsgQueryParams {
    limit: Option<u32>,
}

async fn handle_get_messages(
    State(st): State<Arc<MockServerState>>,
    Path(chat_id): Path<Uuid>,
    Query(q): Query<MsgQueryParams>,
) -> Json<MessagesPageResponse> {
    st.message_query_limits
        .lock()
        .unwrap()
        .push((chat_id, q.limit));
    Json(MessagesPageResponse {
        messages: Vec::new(),
        has_more_before: false,
        has_more_after: false,
    })
}

async fn handle_send_message(
    State(st): State<Arc<MockServerState>>,
    Path(chat_id): Path<Uuid>,
    Json(req): Json<SendMessageRequest>,
) -> impl IntoResponse {
    st.send_hits.fetch_add(1, Ordering::SeqCst);
    let behavior = st
        .send_behaviors
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or(SendBehavior::Ok);

    match behavior {
        SendBehavior::Fail { status, code } => (
            status,
            Json(ApiError {
                code,
                message: format!("mock error {code:?}"),
                active_call_id: None,
            }),
        )
            .into_response(),
        SendBehavior::HoldThenOk { arrived, release } => {
            arrived.notify_waiters();
            release.notified().await;
            st.sent_bodies.lock().unwrap().push(req.body.clone());
            st.sent_attachment_ids
                .lock()
                .unwrap()
                .push(req.attachment_ids.clone());
            let seq = st.next_seq.fetch_add(1, Ordering::SeqCst) as i64;
            (
                StatusCode::CREATED,
                Json(MessageDto {
                    id: Uuid::new_v4(),
                    chat_id,
                    seq,
                    sender_id: st.user.id,
                    client_msg_id: req.client_msg_id,
                    body: req.body,
                    reply_to_id: req.reply_to_id,
                    attachments: Vec::new(),
                    reactions: Vec::new(),
                    created_at: Utc::now(),
                    edited_at: None,
                    deleted_at: None,
                }),
            )
                .into_response()
        }
        SendBehavior::Ok => {
            st.sent_bodies.lock().unwrap().push(req.body.clone());
            st.sent_attachment_ids
                .lock()
                .unwrap()
                .push(req.attachment_ids.clone());
            let seq = st.next_seq.fetch_add(1, Ordering::SeqCst) as i64;
            (
                StatusCode::CREATED,
                Json(MessageDto {
                    id: Uuid::new_v4(),
                    chat_id,
                    seq,
                    sender_id: st.user.id,
                    client_msg_id: req.client_msg_id,
                    body: req.body,
                    reply_to_id: req.reply_to_id,
                    attachments: Vec::new(),
                    reactions: Vec::new(),
                    created_at: Utc::now(),
                    edited_at: None,
                    deleted_at: None,
                }),
            )
                .into_response()
        }
    }
}

async fn handle_upload_init(
    State(st): State<Arc<MockServerState>>,
    Json(_req): Json<ResumableUploadInitRequest>,
) -> Json<ResumableUploadInitResponse> {
    let upload_id = Uuid::new_v4();
    st.resumable_uploads
        .lock()
        .unwrap()
        .insert(upload_id, Vec::new());
    Json(ResumableUploadInitResponse {
        upload_id,
        chunk_size: 256 * 1024,
        received_bytes: 0,
        status: ResumableUploadStatus::Uploading,
        attachment: None,
    })
}

#[derive(serde::Deserialize)]
struct ChunkQuery {
    offset: usize,
}

async fn handle_upload_chunk(
    State(st): State<Arc<MockServerState>>,
    Path(upload_id): Path<Uuid>,
    Query(q): Query<ChunkQuery>,
    body: Bytes,
) -> impl IntoResponse {
    st.resumable_chunk_sizes.lock().unwrap().push(body.len());
    let mut map = st.resumable_uploads.lock().unwrap();
    let buf = map.entry(upload_id).or_default();
    if q.offset == buf.len() {
        buf.extend_from_slice(&body);
    }
    Json(ResumableUploadChunkResponse {
        upload_id,
        received_bytes: buf.len() as i64,
        total_bytes: buf.len() as i64,
    })
}

async fn handle_upload_complete(
    State(st): State<Arc<MockServerState>>,
    Path(upload_id): Path<Uuid>,
) -> Json<AttachmentDto> {
    let size = st
        .resumable_uploads
        .lock()
        .unwrap()
        .get(&upload_id)
        .map_or(0, Vec::len) as i64;
    Json(AttachmentDto {
        id: Uuid::new_v4(),
        chat_id: st.chat_a.id,
        uploader_id: st.user.id,
        kind: AttachmentKind::File,
        original_filename: "payload.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        size_bytes: size,
        width: None,
        height: None,
        sha256: Some("0".repeat(64)),
        thumbhash: None,
        source_gif_key: None,
        created_at: Utc::now(),
    })
}

async fn handle_avatar(
    State(st): State<Arc<MockServerState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let etag = st.avatar_etag.lock().unwrap().clone();
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str())
    {
        st.avatar_304_hits.fetch_add(1, Ordering::SeqCst);
        return StatusCode::NOT_MODIFIED.into_response();
    }
    st.avatar_200_hits.fetch_add(1, Ordering::SeqCst);
    let bytes = st.avatar_bytes.lock().unwrap().clone();
    let mut resp_headers = HeaderMap::new();
    if let Ok(val) = HeaderValue::from_str(&etag) {
        resp_headers.insert(header::ETAG, val);
    }
    (StatusCode::OK, resp_headers, bytes).into_response()
}

async fn handle_attachment(
    State(st): State<Arc<MockServerState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> impl IntoResponse {
    *st.attachment_hits.lock().unwrap().entry(id).or_insert(0) += 1;
    let behavior = st.attachments.lock().unwrap().get(&id).cloned();
    let Some(behavior) = behavior else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match behavior.as_ref() {
        AttachmentBehavior::Bytes(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
        AttachmentBehavior::FailThenOk {
            remaining_failures,
            status,
            bytes,
        } => {
            let prev = remaining_failures.load(Ordering::SeqCst);
            if prev > 0 {
                remaining_failures.fetch_sub(1, Ordering::SeqCst);
                (*status, "transient error").into_response()
            } else {
                (StatusCode::OK, bytes.clone()).into_response()
            }
        }
        AttachmentBehavior::HoldThenBytes {
            started,
            release,
            bytes,
        } => {
            started.notify_waiters();
            release.notified().await;
            (StatusCode::OK, bytes.clone()).into_response()
        }
        AttachmentBehavior::TruncateFirstThenRange {
            bytes,
            split_at,
            etag,
            release_drop,
            seen_ranges,
        } => {
            let range_hdr = headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let if_range_hdr = headers
                .get(header::IF_RANGE)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            seen_ranges
                .lock()
                .unwrap()
                .push((range_hdr.clone(), if_range_hdr));

            if let Some(range_val) = range_hdr.as_deref()
                && let Some(start_str) = range_val
                    .strip_prefix("bytes=")
                    .and_then(|s| s.strip_suffix('-'))
                && let Ok(start) = start_str.parse::<usize>()
                && start < bytes.len()
            {
                let tail = bytes[start..].to_vec();
                let end = bytes.len() - 1;
                let total = bytes.len();
                return axum::response::Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_LENGTH, tail.len().to_string())
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{end}/{total}"),
                    )
                    .header(header::ETAG, etag.as_str())
                    .body(axum::body::Body::from(tail))
                    .unwrap();
            }

            enum TruncatedPhase {
                SendFirst(Vec<u8>, Arc<Notify>),
                WaitDrop(Arc<Notify>),
                Done,
            }
            let first_half = bytes[..(*split_at).min(bytes.len())].to_vec();
            let stream = futures_util::stream::unfold(
                TruncatedPhase::SendFirst(first_half, Arc::clone(release_drop)),
                |phase| async move {
                    match phase {
                        TruncatedPhase::SendFirst(chunk, release) => Some((
                            Ok::<Bytes, std::io::Error>(Bytes::from(chunk)),
                            TruncatedPhase::WaitDrop(release),
                        )),
                        TruncatedPhase::WaitDrop(release) => {
                            release.notified().await;
                            Some((
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::UnexpectedEof,
                                    "simulated mid-stream disconnect",
                                )),
                                TruncatedPhase::Done,
                            ))
                        }
                        TruncatedPhase::Done => None,
                    }
                },
            );
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, bytes.len().to_string())
                .header(header::ETAG, etag.as_str())
                .body(axum::body::Body::from_stream(stream))
                .unwrap()
        }
    }
}

async fn handle_ws_ticket() -> Json<WsTicketResponse> {
    Json(WsTicketResponse {
        ticket: "ws-ticket".to_string(),
        expires_in_secs: 60,
    })
}

async fn handle_ws(
    State(st): State<Arc<MockServerState>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| serve_ws(st, socket))
}

async fn serve_ws(st: Arc<MockServerState>, mut socket: WebSocket) {
    let mut kick_rx = st.ws_kick_tx.subscribe();
    let Some(Ok(AxumWsMessage::Text(hello_txt))) = socket.recv().await else {
        return;
    };
    let Ok(ClientWsFrame::Hello { .. }) = serde_json::from_str::<ClientWsFrame>(&hello_txt) else {
        return;
    };
    let ack = ServerWsFrame::HelloAck {
        chats: vec![
            ChatSyncSummary {
                chat_id: st.chat_a.id,
                last_msg_seq: 0,
                last_event_seq: 0,
                unread_count: 0,
                resync_required: false,
            },
            ChatSyncSummary {
                chat_id: st.chat_b.id,
                last_msg_seq: 0,
                last_event_seq: 0,
                unread_count: 0,
                resync_required: false,
            },
        ],
        online_user_ids: vec![st.user.id],
        active_calls: Vec::new(),
        negotiated_capabilities: Vec::new(),
    };
    let _ = socket
        .send(AxumWsMessage::Text(
            serde_json::to_string(&ack).unwrap().into(),
        ))
        .await;

    loop {
        tokio::select! {
            _ = kick_rx.recv() => {
                let _ = socket.close().await;
                break;
            }
            msg = socket.recv() => {
                let Some(Ok(msg)) = msg else {
                    break;
                };
                if let AxumWsMessage::Text(txt) = msg
                    && let Ok(frame) = serde_json::from_str::<ClientWsFrame>(&txt)
                {
                    match frame {
                        ClientWsFrame::Ping { seq } => {
                            let pong = ServerWsFrame::Pong { seq };
                            let _ = socket
                                .send(AxumWsMessage::Text(serde_json::to_string(&pong).unwrap().into()))
                                .await;
                        }
                        ClientWsFrame::Typing { .. } => {
                            st.typing_frames_received.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn spawn_runtime(
    server_url: &str,
    storage: Arc<InMemoryStorage>,
    mut cfg: CoreRuntimeConfig,
) -> CoreRuntime {
    cfg.default_server_url = Some(server_url.to_string());
    cfg.ws_backoff = BackoffPolicy {
        base_ms: 20,
        max_ms: 60,
        jitter_ratio: 0.0,
    };
    cfg.call_fsm = CallFsmConfig::default();
    CoreRuntime::with_config(
        storage,
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        cfg,
    )
    .expect("spawn CoreRuntime")
}

async fn login_and_wait_connected(runtime: &CoreRuntime, server_url: &str) {
    runtime.send_command(CoreCommand::Login {
        server_url: server_url.to_string(),
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_snapshot(runtime, Duration::from_secs(4), |s| {
        s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
    })
    .await;
}

async fn wait_snapshot(
    runtime: &CoreRuntime,
    timeout: Duration,
    mut pred: impl FnMut(&AppStateSnapshot) -> bool,
) -> AppStateSnapshot {
    let deadline = Instant::now() + timeout;
    let mut rx = runtime.subscribe_snapshots();
    loop {
        let snap = runtime.snapshot();
        if pred(&snap) {
            return snap;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            panic!("timed out waiting for snapshot condition");
        };
        let _ = tokio::time::timeout(rem.min(Duration::from_millis(50)), rx.changed()).await;
    }
}

// ---------------------------------------------------------------------------
// 1. Outbox persistence, account scoping, Sending normalization, per-chat FIFO
// ---------------------------------------------------------------------------

#[test]
fn outbox_persists_per_account_normalizes_sending_on_restart_and_enforces_per_chat_fifo() {
    let storage = InMemoryStorage::new();
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();
    let chat_1 = Uuid::new_v4();
    let chat_2 = Uuid::new_v4();

    // Negative case 1: corrupted outbox.json is discarded cleanly.
    storage
        .write_file(OUTBOX_STORAGE_PATH, b"{not-valid-json")
        .unwrap();
    let loaded = DiskOutbox::load(&storage, "https://a.example", user_a);
    assert!(loaded.is_empty());
    assert!(storage.read_file(OUTBOX_STORAGE_PATH).unwrap().is_none());

    // Build outbox with 2 entries in chat_1 and 1 entry in chat_2, with first entry in Sending.
    let msg1 = Uuid::new_v4();
    let msg2 = Uuid::new_v4();
    let msg3 = Uuid::new_v4();
    let mut ob = DiskOutbox::new("https://a.example/", user_a);
    ob.enqueue(DiskOutboxEntry::new_queued(
        msg1,
        chat_1,
        "first".into(),
        None,
        vec![],
    ));
    ob.enqueue(DiskOutboxEntry::new_queued(
        msg2,
        chat_1,
        "second".into(),
        None,
        vec![],
    ));
    ob.enqueue(DiskOutboxEntry::new_queued(
        msg3,
        chat_2,
        "other-chat".into(),
        None,
        vec![],
    ));

    // Per-chat FIFO: take_next_ready dispatches msg1 (chat_1) and msg3 (chat_2), holding msg2.
    let now = Utc::now();
    let batch1 = ob.take_next_ready(now);
    assert_eq!(batch1.len(), 2);
    assert_eq!(batch1[0].client_msg_id, msg1);
    assert_eq!(batch1[1].client_msg_id, msg3);
    assert!(ob.is_sending(msg1));
    assert!(!ob.is_sending(msg2));
    assert!(ob.take_next_ready(now).is_empty());

    // Persist while msg1 is Sending -> reload normalizes Sending back to Queued.
    ob.save(&storage).unwrap();
    // Also test raw Sending written directly to disk (simulated crash).
    let raw_sending = serde_json::json!({
        "version": 1,
        "server_url": "https://a.example",
        "user_id": user_a,
        "entries": [{
            "client_msg_id": msg1,
            "chat_id": chat_1,
            "body": "first",
            "reply_to_id": null,
            "attachment_ids": [],
            "created_at": now,
            "status": { "state": "sending" },
            "attempts": 0
        }, {
            "client_msg_id": msg2,
            "chat_id": chat_1,
            "body": "second",
            "reply_to_id": null,
            "attachment_ids": [],
            "created_at": now,
            "status": { "state": "queued", "attempts": 0, "next_retry_at": null },
            "attempts": 0
        }]
    });
    storage
        .write_file(
            OUTBOX_STORAGE_PATH,
            &serde_json::to_vec(&raw_sending).unwrap(),
        )
        .unwrap();

    let mut reloaded = DiskOutbox::load(&storage, "https://a.example", user_a);
    assert_eq!(reloaded.entries().len(), 2);
    assert!(matches!(
        reloaded.entries()[0].status,
        DiskOutboxStatus::Queued {
            attempts: 0,
            next_retry_at: None
        }
    ));

    // After restart, msg1 dispatches first; msg2 waits until msg1 gets ACK.
    let after_restart = reloaded.take_next_ready(now);
    assert_eq!(after_restart.len(), 1);
    assert_eq!(after_restart[0].client_msg_id, msg1);
    assert!(reloaded.take_next_ready(now).is_empty());
    assert!(reloaded.on_ack(msg1));
    let next = reloaded.take_next_ready(now);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].client_msg_id, msg2);

    // Negative case 2: foreign (server_url, user_id) discards outbox.json.
    reloaded.save(&storage).unwrap();
    let foreign_user = DiskOutbox::load(&storage, "https://a.example", user_b);
    assert!(foreign_user.is_empty());
    assert!(storage.read_file(OUTBOX_STORAGE_PATH).unwrap().is_none());

    reloaded.save(&storage).unwrap();
    let foreign_server = DiskOutbox::load(&storage, "https://other.example", user_a);
    assert!(foreign_server.is_empty());

    // Backoff schedule check: 1s -> 2s -> 4s -> 8s -> 15s -> 30s.
    assert_eq!(outbox_backoff_delay(1), Duration::from_secs(1));
    assert_eq!(outbox_backoff_delay(2), Duration::from_secs(2));
    assert_eq!(outbox_backoff_delay(3), Duration::from_secs(4));
    assert_eq!(outbox_backoff_delay(4), Duration::from_secs(8));
    assert_eq!(outbox_backoff_delay(5), Duration::from_secs(15));
    assert_eq!(outbox_backoff_delay(6), Duration::from_secs(30));
    assert_eq!(outbox_backoff_delay(9), Duration::from_secs(30));
}

#[test]
fn outbox_enforces_head_of_line_per_chat_fifo_during_backoff_and_explicit_retry() {
    let user_id = Uuid::new_v4();
    let chat_1 = Uuid::new_v4();
    let chat_2 = Uuid::new_v4();
    let chat_3 = Uuid::new_v4();
    let t0 = Utc::now();

    let m1 = Uuid::new_v4();
    let m2 = Uuid::new_v4();
    let m2_earlier_timer = Uuid::new_v4();
    let m_other_chat = Uuid::new_v4();

    let mut ob = DiskOutbox::new("https://a.example", user_id);
    ob.enqueue(DiskOutboxEntry::new_queued(
        m1,
        chat_1,
        "M1".into(),
        None,
        vec![],
    ));

    // Dispatch M1 and fail it with transient 503 -> enters 1s backoff (Queued).
    let first = ob.take_next_ready(t0);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].client_msg_id, m1);
    assert!(ob.on_failure(m1, "503 Service Unavailable".into(), true, t0));
    let m1_due = t0 + chrono::Duration::seconds(1);

    // Enqueue M2 (ready now), M2_earlier (with an earlier retry timestamp behind M1),
    // and an unrelated chat_2 message.
    ob.enqueue(DiskOutboxEntry::new_queued(
        m2,
        chat_1,
        "M2".into(),
        None,
        vec![],
    ));
    let mut m2_early_entry =
        DiskOutboxEntry::new_queued(m2_earlier_timer, chat_1, "M2-early".into(), None, vec![]);
    m2_early_entry.attempts = 1;
    m2_early_entry.status = DiskOutboxStatus::Queued {
        attempts: 1,
        next_retry_at: Some(t0 - chrono::Duration::seconds(5)),
    };
    ob.enqueue(m2_early_entry);
    ob.enqueue(DiskOutboxEntry::new_queued(
        m_other_chat,
        chat_2,
        "other-chat".into(),
        None,
        vec![],
    ));

    // While M1 is in backoff, take_next_ready(t0) must NOT dispatch M2 (only chat_2 dispatches).
    let batch = ob.take_next_ready(t0);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].client_msg_id, m_other_chat);
    assert!(!ob.is_sending(m2));
    assert!(ob.on_ack(m_other_chat));

    // Explicit retry on M2 must NOT bypass earlier Queued M1.
    assert!(matches!(
        ob.retry_explicit(m2),
        rudis_core::outbox::OutboxRetryOutcome::RequeuedBehindHead
    ));
    assert!(!ob.is_sending(m2));

    // next_retry_at() must return M1's timer (ignoring the blocked earlier timer behind M1).
    assert_eq!(ob.next_retry_at(), Some(m1_due));

    // Once M1's backoff expires, M1 dispatches first; M2 still waits until M1 is ACKed.
    let retry_batch = ob.take_next_ready(m1_due);
    assert_eq!(retry_batch.len(), 1);
    assert_eq!(retry_batch[0].client_msg_id, m1);
    assert!(ob.take_next_ready(m1_due).is_empty());

    assert!(ob.on_ack(m1));
    let after_m1_ack = ob.take_next_ready(m1_due);
    assert_eq!(after_m1_ack.len(), 1);
    assert_eq!(after_m1_ack[0].client_msg_id, m2);

    // Permanently Failed M1 must NOT block subsequent M2 in the same chat.
    let f1 = Uuid::new_v4();
    let f2 = Uuid::new_v4();
    ob.enqueue(DiskOutboxEntry::new_queued(
        f1,
        chat_3,
        "expired-att".into(),
        None,
        vec![],
    ));
    ob.enqueue(DiskOutboxEntry::new_queued(
        f2,
        chat_3,
        "after-failed".into(),
        None,
        vec![],
    ));
    let f1_dispatch = ob.take_next_ready(m1_due);
    assert_eq!(f1_dispatch.len(), 1);
    assert_eq!(f1_dispatch[0].client_msg_id, f1);
    assert!(ob.on_failure(
        f1,
        OUTBOX_ATTACHMENT_EXPIRED_MESSAGE.to_string(),
        false,
        m1_due
    ));

    // F2 dispatches immediately despite F1 being Failed.
    let f2_dispatch = ob.take_next_ready(m1_due);
    assert_eq!(f2_dispatch.len(), 1);
    assert_eq!(f2_dispatch[0].client_msg_id, f2);

    // If F2 transiently fails, next_retry_at() still sees F2 past permanently Failed F1,
    // and retry_explicit(F2) is allowed because F1 is Failed (not Sending/Queued).
    assert!(ob.on_failure(f2, "503 Service Unavailable".into(), true, m1_due));
    assert_eq!(
        ob.next_retry_at(),
        Some(m1_due + chrono::Duration::seconds(1))
    );
    let f2_explicit = ob.retry_explicit(f2);
    assert!(
        matches!(
            f2_explicit,
            rudis_core::outbox::OutboxRetryOutcome::DispatchNow(ref e) if e.client_msg_id == f2
        ),
        "permanently Failed F1 must not block explicit retry of F2"
    );
}

// ---------------------------------------------------------------------------
// 2. HelloAck skips Sending + Logout discards stale session_epoch & outbox.json
// ---------------------------------------------------------------------------

#[tokio::test]
async fn outbox_skips_sending_on_hello_ack_and_ignores_stale_session_epoch_after_logout() {
    let st = MockServerState::new();
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    st.send_behaviors
        .lock()
        .unwrap()
        .push_back(SendBehavior::HoldThenOk {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        });

    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let runtime = spawn_runtime(
        &server_url,
        Arc::clone(&storage),
        CoreRuntimeConfig::default(),
    );
    login_and_wait_connected(&runtime, &server_url).await;

    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_a.id,
        body: "in-flight-msg".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .expect("POST /messages should reach mock server");

    let snap = runtime.snapshot();
    assert_eq!(snap.outbox.len(), 1);
    let client_msg_id = snap.outbox[0].client_msg_id;
    assert_eq!(snap.outbox[0].status, OutboxStatus::Sending);

    // Trigger RetryOutbox AND force WS reconnect -> HelloAck while entry is Sending.
    runtime.send_command(CoreCommand::RetryOutbox { client_msg_id });
    let _ = st.ws_kick_tx.send(());
    tokio::time::sleep(Duration::from_millis(120)).await;
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.ws_state == WsConnectionState::Connected
    })
    .await;

    assert_eq!(
        st.send_hits.load(Ordering::SeqCst),
        1,
        "Sending entry must NEVER be double-sent on RetryOutbox or HelloAck"
    );

    // Logout while request is still in flight -> clears outbox.json and bumps session_epoch.
    runtime.send_command(CoreCommand::Logout);
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::LoggedOut
    })
    .await;
    assert!(
        storage.read_file(OUTBOX_STORAGE_PATH).unwrap().is_none(),
        "outbox.json must be cleared on logout"
    );

    // Release stale HTTP response after logout -> must be ignored.
    release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let post_logout = runtime.snapshot();
    assert!(post_logout.outbox.is_empty());
    assert!(post_logout.messages.is_empty());
}

// ---------------------------------------------------------------------------
// 3. 400 AttachmentInvalid maps to clear offline-expired status
// ---------------------------------------------------------------------------

#[tokio::test]
async fn outbox_400_attachment_invalid_maps_to_expired_offline_status() {
    let st = MockServerState::new();
    st.send_behaviors
        .lock()
        .unwrap()
        .push_back(SendBehavior::Fail {
            status: StatusCode::BAD_REQUEST,
            code: ErrorCode::AttachmentInvalid,
        });

    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let runtime = spawn_runtime(
        &server_url,
        Arc::clone(&storage),
        CoreRuntimeConfig::default(),
    );
    login_and_wait_connected(&runtime, &server_url).await;

    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_a.id,
        body: "with-expired-att".to_string(),
        reply_to_id: None,
        attachment_ids: vec![Uuid::new_v4()],
    });

    let snap = wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.outbox.len() == 1 && matches!(s.outbox[0].status, OutboxStatus::Failed { .. })
    })
    .await;

    assert_eq!(
        snap.outbox[0].status,
        OutboxStatus::Failed {
            error: OUTBOX_ATTACHMENT_EXPIRED_MESSAGE.to_string(),
            retryable: false,
        }
    );

    // Reconnect (HelloAck) must NOT retry a non-retryable 400 AttachmentInvalid entry.
    let _ = st.ws_kick_tx.send(());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(st.send_hits.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 4. Survival chat savings: resync limit=20, Typing 6s, avatar ETag/304, 16KiB upload
// ---------------------------------------------------------------------------

#[tokio::test]
async fn survival_resync_uses_limit_20_throttles_typing_6s_and_caches_avatar_etag_304() {
    let st = MockServerState::new();
    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let runtime = spawn_runtime(
        &server_url,
        Arc::clone(&storage),
        CoreRuntimeConfig::default(),
    );
    login_and_wait_connected(&runtime, &server_url).await;

    // Switch to Survival mode.
    runtime.set_effective_network_mode(EffectiveNetworkMode::Survival);
    tokio::time::sleep(Duration::from_millis(40)).await;

    // SelectChat on unloaded chat_a must request limit=20 in Survival.
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(st.chat_a.id),
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.selected_chat_id == Some(st.chat_a.id)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        st.message_query_limits
            .lock()
            .unwrap()
            .contains(&(st.chat_a.id, Some(20))),
        "Survival mode must query GET /messages with limit=20, got {:?}",
        *st.message_query_limits.lock().unwrap()
    );

    // Typing throttle in Survival is 6s (second Typing at 3.2s must be suppressed).
    runtime.send_command(CoreCommand::SendTyping {
        chat_id: st.chat_a.id,
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(st.typing_frames_received.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_millis(3200)).await;
    runtime.send_command(CoreCommand::SendTyping {
        chat_id: st.chat_a.id,
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        st.typing_frames_received.load(Ordering::SeqCst),
        1,
        "Survival mode must throttle Typing to 6s (not 3s)"
    );

    // Avatar ETag / 304 caching.
    let target_user = st.chat_a.members[1].user_id;
    let initial_hash = "a".repeat(64);
    runtime.send_command(CoreCommand::RequestUserAvatar {
        user_id: target_user,
        avatar_hash: initial_hash,
    });
    let snap_av = wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.avatar_images.keys().any(|(uid, _)| *uid == target_user)
    })
    .await;
    assert_eq!(st.avatar_200_hits.load(Ordering::SeqCst), 1);
    let actual_hash = snap_av
        .avatar_images
        .keys()
        .find(|(uid, _)| *uid == target_user)
        .map(|(_, h)| h.clone())
        .unwrap();

    // Evict in-memory avatar cache and request with another hash -> sends If-None-Match -> 304
    // and reuses disk-cached bytes without re-downloading!
    runtime.send_command(CoreCommand::TrimMemory {
        level: MemoryTrimLevel::Critical,
        pinned_image_ids: Default::default(),
        pinned_avatar_ids: Default::default(),
    });
    wait_snapshot(&runtime, Duration::from_secs(2), |s| {
        s.avatar_images.is_empty()
    })
    .await;

    runtime.send_command(CoreCommand::RequestUserAvatar {
        user_id: target_user,
        avatar_hash: "b".repeat(64),
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.avatar_images
            .contains_key(&(target_user, actual_hash.clone()))
    })
    .await;
    assert_eq!(st.avatar_200_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        st.avatar_304_hits.load(Ordering::SeqCst),
        1,
        "second avatar fetch must hit 304 Not Modified and reuse disk cache"
    );

    // Chunked resumable upload in Survival uses <= 16 KiB chunks even for < 2 MiB payload.
    let payload = vec![0x5Au8; 40 * 1024];
    runtime.send_command(CoreCommand::UploadAttachment {
        chat_id: st.chat_a.id,
        filename: "small.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        bytes: payload,
        mode: AttachmentUploadMode::File,
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        !s.pending_uploads.is_empty()
    })
    .await;
    let chunk_sizes = st.resumable_chunk_sizes.lock().unwrap().clone();
    assert_eq!(chunk_sizes, vec![16 * 1024, 16 * 1024, 8 * 1024]);
}

// ---------------------------------------------------------------------------
// 5. GIF preview cancels on chat switch and reverts to Idle (not Loading/Failed)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn gif_preview_cancels_on_chat_switch_and_reverts_to_idle_not_loading_or_failed() {
    let st = MockServerState::new();
    let gif_id = Uuid::new_v4();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gif_bytes = encode_minimal_animated_gif(4, 4, 3);
    st.attachments.lock().unwrap().insert(
        gif_id,
        Arc::new(AttachmentBehavior::HoldThenBytes {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            bytes: gif_bytes.clone(),
        }),
    );

    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let runtime = spawn_runtime(
        &server_url,
        Arc::clone(&storage),
        CoreRuntimeConfig::default(),
    );
    login_and_wait_connected(&runtime, &server_url).await;

    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(st.chat_a.id),
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.selected_chat_id == Some(st.chat_a.id)
    })
    .await;

    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: gif_id,
        user_initiated: true,
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("preview download should start");
    wait_snapshot(&runtime, Duration::from_secs(2), |s| {
        matches!(
            s.attachment_states.get(&gif_id),
            Some(AttachmentLoadState::Loading { .. })
        )
    })
    .await;

    // Switch to chat_b -> must cancel task and revert attachment state to Idle (not Loading/Failed).
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(st.chat_b.id),
    });
    let switched = wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.selected_chat_id == Some(st.chat_b.id)
    })
    .await;
    assert_eq!(
        switched.attachment_states.get(&gif_id),
        Some(&AttachmentLoadState::Idle),
        "cancelled preview on chat switch must revert to Idle, never Loading or Failed"
    );

    // Release the old stalled server response -> stale chat_generation must be ignored.
    release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let after_release = runtime.snapshot();
    assert!(!after_release.decoded_images.contains_key(&gif_id));
    assert_eq!(
        after_release.attachment_states.get(&gif_id),
        Some(&AttachmentLoadState::Idle)
    );

    // Switch back to chat_a with fast bytes -> loads cleanly immediately!
    st.attachments
        .lock()
        .unwrap()
        .insert(gif_id, Arc::new(AttachmentBehavior::Bytes(gif_bytes)));
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(st.chat_a.id),
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.selected_chat_id == Some(st.chat_a.id)
    })
    .await;
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: gif_id,
        user_initiated: true,
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.decoded_images
            .get(&gif_id)
            .is_some_and(|img| img.is_animated())
    })
    .await;
}

// ---------------------------------------------------------------------------
// 6. Two-phase GIF holds in_flight_image_previews until Phase 2 (no duplicate GET)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn gif_preview_two_phase_keeps_in_flight_until_phase2_preventing_duplicate_request() {
    let st = MockServerState::new();
    let gif_id = Uuid::new_v4();
    let gif_bytes = encode_minimal_animated_gif(16, 16, 8);
    st.attachments
        .lock()
        .unwrap()
        .insert(gif_id, Arc::new(AttachmentBehavior::Bytes(gif_bytes)));

    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let runtime = spawn_runtime(
        &server_url,
        Arc::clone(&storage),
        CoreRuntimeConfig::default(),
    );
    login_and_wait_connected(&runtime, &server_url).await;

    // Fire multiple RequestImagePreview commands back-to-back (simulating reconcile during Phase 1).
    for _ in 0..4 {
        runtime.send_command(CoreCommand::RequestImagePreview {
            attachment_id: gif_id,
            user_initiated: false,
        });
    }

    let snap = wait_snapshot(&runtime, Duration::from_secs(4), |s| {
        s.decoded_images
            .get(&gif_id)
            .is_some_and(|img| img.is_animated())
    })
    .await;
    assert!(matches!(
        snap.attachment_states.get(&gif_id),
        Some(AttachmentLoadState::Ready { .. })
    ));
    assert_eq!(
        st.hits_for(gif_id),
        1,
        "two-phase GIF must hold in_flight_image_previews until Phase 2 so only 1 GET is issued"
    );
}

// ---------------------------------------------------------------------------
// 7. Auto-retry 2s -> 5s -> 15s + HelloAck reset of transient Failed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn gif_preview_retries_2s_5s_15s_and_resets_transient_failed_on_hello_ack() {
    assert_eq!(
        IMAGE_PREVIEW_RETRY_DELAYS,
        [
            Duration::from_secs(2),
            Duration::from_secs(5),
            Duration::from_secs(15),
        ]
    );

    let st = MockServerState::new();
    let gif_recover = Uuid::new_v4();
    let gif_exhaust = Uuid::new_v4();
    let gif_bytes = encode_minimal_animated_gif(4, 4, 2);

    // Fails 3 times (initial + 2 retries), succeeds on 3rd retry (4th total hit).
    st.attachments.lock().unwrap().insert(
        gif_recover,
        Arc::new(AttachmentBehavior::FailThenOk {
            remaining_failures: AtomicUsize::new(3),
            status: StatusCode::SERVICE_UNAVAILABLE,
            bytes: gif_bytes.clone(),
        }),
    );
    // Fails all 4 attempts -> lands in transient Failed until HelloAck resets it to Idle.
    st.attachments.lock().unwrap().insert(
        gif_exhaust,
        Arc::new(AttachmentBehavior::FailThenOk {
            remaining_failures: AtomicUsize::new(4),
            status: StatusCode::SERVICE_UNAVAILABLE,
            bytes: gif_bytes,
        }),
    );

    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let cfg = CoreRuntimeConfig {
        image_preview_retry_delays: [
            Duration::from_millis(30),
            Duration::from_millis(50),
            Duration::from_millis(80),
        ],
        ..CoreRuntimeConfig::default()
    };
    let runtime = spawn_runtime(&server_url, Arc::clone(&storage), cfg);
    login_and_wait_connected(&runtime, &server_url).await;

    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: gif_recover,
        user_initiated: false,
    });
    wait_snapshot(&runtime, Duration::from_secs(4), |s| {
        s.decoded_images
            .get(&gif_recover)
            .is_some_and(|img| img.is_animated())
    })
    .await;
    assert_eq!(st.hits_for(gif_recover), 4);

    // Exhaust retries on gif_exhaust -> stays Failed until HelloAck resets it.
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: gif_exhaust,
        user_initiated: false,
    });
    wait_snapshot(&runtime, Duration::from_secs(4), |_| {
        st.hits_for(gif_exhaust) == 4
    })
    .await;
    let failed_snap = wait_snapshot(&runtime, Duration::from_secs(2), |s| {
        matches!(
            s.attachment_states.get(&gif_exhaust),
            Some(AttachmentLoadState::Failed(_))
        )
    })
    .await;
    assert!(matches!(
        failed_snap.attachment_states.get(&gif_exhaust),
        Some(AttachmentLoadState::Failed(_))
    ));

    // Force WS drop + reconnect -> HelloAck resets transient Failed to Idle (or removes Failed).
    let _ = st.ws_kick_tx.send(());
    wait_snapshot(&runtime, Duration::from_secs(4), |s| {
        !matches!(
            s.attachment_states.get(&gif_exhaust),
            Some(AttachmentLoadState::Failed(_))
        )
    })
    .await;

    // Now re-requesting succeeds on 5th hit!
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: gif_exhaust,
        user_initiated: false,
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.decoded_images
            .get(&gif_exhaust)
            .is_some_and(|img| img.is_animated())
    })
    .await;
}

// ---------------------------------------------------------------------------
// 8. Survival pauses auto-preview until user_initiated=true + 10 GIFs + 1 stalled != block text
// ---------------------------------------------------------------------------

#[tokio::test]
async fn survival_pauses_auto_image_preview_until_user_initiated_true_and_10_gifs_plus_1_stalled_do_not_block_text()
 {
    let st = MockServerState::new();
    let gif_bytes = encode_minimal_animated_gif(4, 4, 2);

    let survival_gif = Uuid::new_v4();
    st.attachments.lock().unwrap().insert(
        survival_gif,
        Arc::new(AttachmentBehavior::Bytes(gif_bytes.clone())),
    );

    let stalled_gif = Uuid::new_v4();
    let stalled_started = Arc::new(Notify::new());
    let stalled_release = Arc::new(Notify::new());
    st.attachments.lock().unwrap().insert(
        stalled_gif,
        Arc::new(AttachmentBehavior::HoldThenBytes {
            started: Arc::clone(&stalled_started),
            release: Arc::clone(&stalled_release),
            bytes: gif_bytes.clone(),
        }),
    );

    let mut fast_gifs = Vec::with_capacity(10);
    for _ in 0..10 {
        let id = Uuid::new_v4();
        st.attachments
            .lock()
            .unwrap()
            .insert(id, Arc::new(AttachmentBehavior::Bytes(gif_bytes.clone())));
        fast_gifs.push(id);
    }

    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let runtime = spawn_runtime(
        &server_url,
        Arc::clone(&storage),
        CoreRuntimeConfig::default(),
    );
    login_and_wait_connected(&runtime, &server_url).await;

    // 1. In Survival mode, user_initiated=false must stay paused (0 HTTP hits).
    runtime.set_effective_network_mode(EffectiveNetworkMode::Survival);
    tokio::time::sleep(Duration::from_millis(40)).await;
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: survival_gif,
        user_initiated: false,
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        st.hits_for(survival_gif),
        0,
        "Survival mode must pause auto image/GIF preview when user_initiated == false"
    );
    assert!(!matches!(
        runtime.snapshot().attachment_states.get(&survival_gif),
        Some(AttachmentLoadState::Loading { .. } | AttachmentLoadState::Failed(_))
    ));

    // Explicit tap (user_initiated=true) starts immediately even in Survival mode.
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: survival_gif,
        user_initiated: true,
    });
    wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.decoded_images
            .get(&survival_gif)
            .is_some_and(|img| img.is_animated())
    })
    .await;

    // 2. 10 parallel GIFs + 1 stalled GIF must never block text sending or neighboring GIFs.
    runtime.set_effective_network_mode(EffectiveNetworkMode::Normal);
    tokio::time::sleep(Duration::from_millis(40)).await;

    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: stalled_gif,
        user_initiated: false,
    });
    tokio::time::timeout(Duration::from_secs(2), stalled_started.notified())
        .await
        .expect("stalled gif request should reach server");

    for &id in &fast_gifs {
        runtime.send_command(CoreCommand::RequestImagePreview {
            attachment_id: id,
            user_initiated: false,
        });
    }
    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_a.id,
        body: "text-must-not-block".to_string(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });

    wait_snapshot(&runtime, Duration::from_secs(5), |s| {
        let text_delivered = s.outbox.is_empty()
            && st
                .sent_bodies
                .lock()
                .unwrap()
                .iter()
                .any(|b| b == "text-must-not-block");
        let all_10_decoded = fast_gifs.iter().all(|id| {
            s.decoded_images
                .get(id)
                .is_some_and(|img| img.is_animated())
        });
        text_delivered && all_10_decoded
    })
    .await;

    // Release stalled_gif cleanly before exit.
    stalled_release.notify_waiters();
}

// ---------------------------------------------------------------------------
// 9. Resumable attachment download via CoreRuntime with progress_pct & .part resume
// ---------------------------------------------------------------------------

#[tokio::test]
async fn core_runtime_download_attachment_resumes_from_part_storage_and_reports_progress_pct() {
    let st = MockServerState::new();
    let att_id = Uuid::new_v4();
    let payload: Vec<u8> = (0..(64 * 1024))
        .map(|i: usize| ((i.wrapping_mul(31).wrapping_add(7)) & 0xFF) as u8)
        .collect();
    let split_at = payload.len() / 2;
    let etag = "\"resumable-att-etag-1\"".to_string();
    let release_drop = Arc::new(Notify::new());
    let seen_ranges = Arc::new(Mutex::new(Vec::new()));

    st.attachments.lock().unwrap().insert(
        att_id,
        Arc::new(AttachmentBehavior::TruncateFirstThenRange {
            bytes: payload.clone(),
            split_at,
            etag: etag.clone(),
            release_drop: Arc::clone(&release_drop),
            seen_ranges: Arc::clone(&seen_ranges),
        }),
    );

    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let part_storage = Arc::new(MemoryPartFileStorage::new());
    let cfg = CoreRuntimeConfig::default()
        .with_part_storage(Arc::clone(&part_storage) as Arc<dyn PartFileStorage>);
    let runtime = spawn_runtime(&server_url, Arc::clone(&storage), cfg);
    login_and_wait_connected(&runtime, &server_url).await;

    let save_path = "downloads/resumed_attachment.bin".to_string();
    runtime.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: Some(save_path.clone()),
    });

    // Attempt 1 streams half of the file and updates AttachmentLoadState::Loading { progress_pct }.
    let snap_progress = wait_snapshot(&runtime, Duration::from_secs(4), |s| {
        matches!(
            s.attachment_states.get(&att_id),
            Some(AttachmentLoadState::Loading {
                progress_pct: Some(pct)
            }) if (45..=55).contains(pct)
        )
    })
    .await;
    assert!(matches!(
        snap_progress.attachment_states.get(&att_id),
        Some(AttachmentLoadState::Loading {
            progress_pct: Some(50)
        })
    ));

    // Drop the first stream mid-transfer -> Failed, with .part preserved in part_storage.
    release_drop.notify_waiters();
    wait_snapshot(&runtime, Duration::from_secs(4), |s| {
        matches!(
            s.attachment_states.get(&att_id),
            Some(AttachmentLoadState::Failed(_))
        )
    })
    .await;
    assert_eq!(
        part_storage
            .file_len(&att_id.to_string())
            .expect("part file_len after disconnect"),
        split_at as u64,
        ".part file must be preserved after mid-stream disconnect for Range resume"
    );

    // Attempt 2 resumes with Range + If-Range, completes to Ready, and writes full payload.
    runtime.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: Some(save_path.clone()),
    });
    wait_snapshot(&runtime, Duration::from_secs(4), |s| {
        matches!(
            s.attachment_states.get(&att_id),
            Some(AttachmentLoadState::Ready {
                local_path: Some(path)
            }) if path == &save_path
        )
    })
    .await;

    assert_eq!(
        storage
            .read_file(&save_path)
            .expect("read saved attachment")
            .as_deref(),
        Some(payload.as_slice()),
        "resumed download must reassemble exact payload"
    );
    assert_eq!(
        part_storage
            .file_len(&att_id.to_string())
            .expect("part file_len after commit"),
        0,
        ".part file must be committed and removed after completion"
    );
    let recorded = seen_ranges.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "expected initial GET + Range resume GET");
    assert_eq!(recorded[0].0, None);
    assert_eq!(
        recorded[1].0.as_deref(),
        Some(format!("bytes={split_at}-").as_str())
    );
    assert_eq!(recorded[1].1.as_deref(), Some(etag.as_str()));
}

// ---------------------------------------------------------------------------
// 10. Rapid 2x Send and offline Send clear pending_uploads on enqueue (E2E #3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rapid_double_send_and_offline_send_clear_pending_uploads_on_enqueue() {
    let st = MockServerState::new();
    let server_url = spawn_mock_server(Arc::clone(&st)).await;
    let storage = Arc::new(InMemoryStorage::new());
    let runtime = spawn_runtime(
        &server_url,
        Arc::clone(&storage),
        CoreRuntimeConfig::default(),
    );
    login_and_wait_connected(&runtime, &server_url).await;

    // Upload an attachment via resumable endpoints (Survival uses chunked upload for small files).
    runtime.set_effective_network_mode(EffectiveNetworkMode::Survival);
    wait_snapshot(&runtime, Duration::from_secs(2), |s| {
        s.effective_network_mode == EffectiveNetworkMode::Survival
    })
    .await;
    runtime.send_command(CoreCommand::UploadAttachment {
        chat_id: st.chat_a.id,
        filename: "first.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        bytes: vec![0x42u8; 32 * 1024],
        mode: AttachmentUploadMode::File,
    });
    let snap_uploaded = wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.pending_uploads.len() == 1
    })
    .await;
    let att_id = snap_uploaded.pending_uploads[0].id;

    // Hold msg-1 HTTP send in flight to simulate rapid double Send before HTTP ACK arrives.
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    st.send_behaviors
        .lock()
        .unwrap()
        .push_back(SendBehavior::HoldThenOk {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        });

    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_a.id,
        body: "msg-with-att".to_string(),
        reply_to_id: None,
        attachment_ids: vec![att_id],
    });
    tokio::time::timeout(Duration::from_secs(3), arrived.notified())
        .await
        .expect("msg-1 should reach server");

    // Even before HTTP ACK, pending_uploads must already be cleared upon enqueue.
    let snap_before_ack = wait_snapshot(&runtime, Duration::from_secs(2), |s| {
        s.outbox.len() == 1 && s.pending_uploads.is_empty()
    })
    .await;
    assert!(
        snap_before_ack.pending_uploads.is_empty(),
        "pending_uploads must be cleared immediately on outbox enqueue"
    );

    // Second rapid Send reads current pending_uploads (empty) and must not re-attach att_id.
    let followup_atts: Vec<Uuid> = snap_before_ack
        .pending_uploads
        .iter()
        .map(|u| u.id)
        .collect();
    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_a.id,
        body: "msg-followup".to_string(),
        reply_to_id: None,
        attachment_ids: followup_atts,
    });
    wait_snapshot(&runtime, Duration::from_secs(2), |s| s.outbox.len() == 2).await;

    release.notify_waiters();
    wait_snapshot(&runtime, Duration::from_secs(3), |s| s.outbox.is_empty()).await;

    assert_eq!(
        *st.sent_bodies.lock().unwrap(),
        vec!["msg-with-att".to_string(), "msg-followup".to_string()]
    );
    assert_eq!(
        *st.sent_attachment_ids.lock().unwrap(),
        vec![vec![att_id], Vec::new()]
    );
    assert!(runtime.snapshot().pending_uploads.is_empty());

    // Offline / transient-failure send: pending_uploads must also clear immediately on enqueue.
    runtime.send_command(CoreCommand::UploadAttachment {
        chat_id: st.chat_a.id,
        filename: "second.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        bytes: vec![0x99u8; 20 * 1024],
        mode: AttachmentUploadMode::File,
    });
    let snap_uploaded_2 = wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.pending_uploads.len() == 1
    })
    .await;
    let att_id_2 = snap_uploaded_2.pending_uploads[0].id;

    st.send_behaviors
        .lock()
        .unwrap()
        .push_back(SendBehavior::Fail {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: ErrorCode::InternalError,
        });
    runtime.send_command(CoreCommand::SendMessage {
        chat_id: st.chat_a.id,
        body: "msg-offline".to_string(),
        reply_to_id: None,
        attachment_ids: vec![att_id_2],
    });
    let snap_offline = wait_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.outbox.len() == 1 && s.pending_uploads.is_empty()
    })
    .await;
    assert!(
        snap_offline.pending_uploads.is_empty(),
        "offline/retrying send must not leave used attachment_ids in pending_uploads"
    );
}
