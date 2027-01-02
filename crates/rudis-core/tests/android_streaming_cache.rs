use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path as StdPath, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use image::codecs::gif::{GifEncoder, Repeat};
use image::codecs::png::PngEncoder;
use image::{ColorType, Delay, Frame, ImageEncoder, Rgba, RgbaImage};
use rudis_core::{
    AppState, AppStateSnapshot, AttachmentCache, AttachmentLoadState, AuthPhase, CoreCommand,
    CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore, MemoryTrimLevel,
    MockMediaEngine, NoopNotificationSink, SecretStore, StateStorage, StorageError,
    StoredFileEntry,
};
use rudis_media::DecodedRgba;
use rudis_proto::{
    ApiError, AttachmentDto, AttachmentKind, AttachmentUploadMode, AuthResponse, AuthTokensDto,
    CallDto, CallKind, CallParticipantDto, CallParticipantState, CallStatus, ChatDto, ChatKind,
    ChatMemberDto, ChatMemberRole, ChatSyncSummary, ClientWsFrame, ErrorCode, ServerInfoDto,
    ServerWsFrame, StartCallRequest, StartCallResponse, TelemetryBatchRequest,
    TelemetryBatchResponse, UserDto, UserKind, WsTicketResponse,
};
use tokio::net::TcpListener;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Disk-backed StateStorage with read_file counter for zero-read cache-hit test
// ---------------------------------------------------------------------------

struct DiskCountingStorage {
    root: PathBuf,
    read_file_calls: AtomicUsize,
}

impl DiskCountingStorage {
    fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("rudis-{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create test storage root");
        Self {
            root,
            read_file_calls: AtomicUsize::new(0),
        }
    }

    fn read_calls(&self) -> usize {
        self.read_file_calls.load(Ordering::SeqCst)
    }

    fn abs(&self, rel_path: &str) -> PathBuf {
        self.root.join(rel_path)
    }
}

impl Drop for DiskCountingStorage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn collect_files_recursive(
    root: &StdPath,
    dir: &StdPath,
    out: &mut Vec<StoredFileEntry>,
) -> Result<(), StorageError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(StorageError::Io(err.to_string())),
    };
    for entry in entries {
        let entry = entry.map_err(|err| StorageError::Io(err.to_string()))?;
        let path = entry.path();
        let meta = entry
            .metadata()
            .map_err(|err| StorageError::Io(err.to_string()))?;
        if meta.is_dir() {
            collect_files_recursive(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|err| StorageError::Io(err.to_string()))?
                .to_string_lossy()
                .replace('\\', "/");
            let modified_unix_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64);
            out.push(StoredFileEntry {
                rel_path: rel,
                size_bytes: meta.len(),
                modified_unix_ms,
            });
        }
    }
    Ok(())
}

impl StateStorage for DiskCountingStorage {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError> {
        if rel_path.starts_with("cache/") {
            self.read_file_calls.fetch_add(1, Ordering::SeqCst);
        }
        let path = self.abs(rel_path);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let path = self.abs(rel_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| StorageError::Io(err.to_string()))?;
        }
        std::fs::write(&path, bytes).map_err(|err| StorageError::Io(err.to_string()))
    }

    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError> {
        let path = self.abs(rel_path);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError> {
        let mut out = Vec::new();
        collect_files_recursive(&self.root, &self.abs(rel_dir), &mut out)?;
        Ok(out)
    }

    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError> {
        let path = self.abs(rel_dir);
        match std::fs::remove_dir_all(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn resolve_path(&self, rel_path: &str) -> Option<PathBuf> {
        Some(self.abs(rel_path))
    }

    fn exists_file(&self, rel_path: &str) -> bool {
        self.abs(rel_path).is_file()
    }
}

// ---------------------------------------------------------------------------
// In-process axum harness
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct HarnessState {
    user_id: Uuid,
    peer_id: Uuid,
    chat_id: Uuid,
    fail_first_upload_401: Arc<AtomicBool>,
    return_413_on_upload: Arc<AtomicBool>,
    upload_attempts: Arc<AtomicUsize>,
    refresh_calls: Arc<AtomicUsize>,
    uploaded_payloads: Arc<Mutex<Vec<Vec<u8>>>>,
    attachments: Arc<Mutex<HashMap<Uuid, Vec<u8>>>>,
    download_calls: Arc<AtomicUsize>,
    avatars: Arc<Mutex<HashMap<Uuid, Vec<u8>>>>,
    hang_logout_tail: Arc<AtomicBool>,
    hang_uploads: Arc<AtomicBool>,
    hold_downloads: Arc<AtomicBool>,
    download_release: Arc<tokio::sync::Notify>,
    leave_call_hits: Arc<AtomicUsize>,
    logout_hits: Arc<AtomicUsize>,
}

impl HarnessState {
    fn new() -> Self {
        Self {
            user_id: Uuid::new_v4(),
            peer_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            fail_first_upload_401: Arc::new(AtomicBool::new(false)),
            return_413_on_upload: Arc::new(AtomicBool::new(false)),
            upload_attempts: Arc::new(AtomicUsize::new(0)),
            refresh_calls: Arc::new(AtomicUsize::new(0)),
            uploaded_payloads: Arc::new(Mutex::new(Vec::new())),
            attachments: Arc::new(Mutex::new(HashMap::new())),
            download_calls: Arc::new(AtomicUsize::new(0)),
            avatars: Arc::new(Mutex::new(HashMap::new())),
            hang_logout_tail: Arc::new(AtomicBool::new(false)),
            hang_uploads: Arc::new(AtomicBool::new(false)),
            hold_downloads: Arc::new(AtomicBool::new(false)),
            download_release: Arc::new(tokio::sync::Notify::new()),
            leave_call_hits: Arc::new(AtomicUsize::new(0)),
            logout_hits: Arc::new(AtomicUsize::new(0)),
        }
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
                    max_attachment_bytes: 100 * 1024 * 1024,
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
                        access_token: "access-initial".to_string(),
                        refresh_token: "refresh-initial".to_string(),
                        expires_in_secs: 3600,
                        session_id: Uuid::new_v4(),
                    },
                })
            }),
        )
        .route(
            "/api/v1/auth/refresh",
            post(|State(st): State<HarnessState>| async move {
                st.refresh_calls.fetch_add(1, Ordering::SeqCst);
                Json(AuthTokensDto {
                    access_token: "access-refreshed".to_string(),
                    refresh_token: "refresh-rotated".to_string(),
                    expires_in_secs: 3600,
                    session_id: Uuid::new_v4(),
                })
            }),
        )
        .route(
            "/api/v1/auth/logout",
            post(|State(st): State<HarnessState>| async move {
                st.logout_hits.fetch_add(1, Ordering::SeqCst);
                if st.hang_logout_tail.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                }
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/api/v1/users",
            get(|State(st): State<HarnessState>| async move { Json(vec![st.make_user()]) }),
        )
        .route(
            "/api/v1/chats",
            get(|State(st): State<HarnessState>| async move { Json(vec![st.make_chat()]) }),
        )
        .route(
            "/api/v1/ws-ticket",
            post(|| async {
                Json(WsTicketResponse {
                    ticket: "ws-ticket".to_string(),
                    expires_in_secs: 60,
                })
            }),
        )
        .route(
            "/api/v1/ws",
            get(
                |ws: WebSocketUpgrade, State(st): State<HarnessState>| async move {
                    ws.on_upgrade(move |socket| handle_ws(socket, st))
                },
            ),
        )
        .route(
            "/api/v1/chats/{chat_id}/attachments",
            post(
                |State(st): State<HarnessState>,
                 Path(chat_id): Path<Uuid>,
                 headers: HeaderMap,
                 mut multipart: Multipart| async move {
                    let attempt = st.upload_attempts.fetch_add(1, Ordering::SeqCst);
                    if st.hang_uploads.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_secs(15)).await;
                    }
                    if st.fail_first_upload_401.load(Ordering::SeqCst) && attempt == 0 {
                        // Drain multipart body before replying 401 so hyper doesn't reset the socket.
                        while let Ok(Some(field)) = multipart.next_field().await {
                            let _ = field.bytes().await;
                        }
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(ApiError::new(ErrorCode::Unauthorized, "token expired")),
                        )
                            .into_response();
                    }

                    if st.return_413_on_upload.load(Ordering::SeqCst) {
                        while let Ok(Some(field)) = multipart.next_field().await {
                            let _ = field.bytes().await;
                        }
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(ApiError::new(
                                ErrorCode::PayloadTooLarge,
                                "attachment too large",
                            )),
                        )
                            .into_response();
                    }

                    let auth_hdr = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if st.fail_first_upload_401.load(Ordering::SeqCst)
                        && auth_hdr != "Bearer access-refreshed"
                    {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(ApiError::new(ErrorCode::Unauthorized, "wrong token")),
                        )
                            .into_response();
                    }

                    let mut filename = "file.bin".to_string();
                    let mut content_type = "application/octet-stream".to_string();
                    let mut data = Vec::new();
                    while let Ok(Some(field)) = multipart.next_field().await {
                        if let Some(name) = field.file_name() {
                            filename = name.to_string();
                        }
                        if let Some(ct) = field.content_type() {
                            content_type = ct.to_string();
                        }
                        if let Ok(bytes) = field.bytes().await {
                            data.extend_from_slice(&bytes);
                        }
                    }

                    let id = Uuid::new_v4();
                    let size_bytes = data.len() as i64;
                    st.uploaded_payloads.lock().unwrap().push(data.clone());
                    st.attachments.lock().unwrap().insert(id, data);

                    let dto = AttachmentDto {
                        id,
                        chat_id,
                        uploader_id: st.user_id,
                        kind: AttachmentKind::File,
                        original_filename: filename,
                        mime_type: content_type,
                        size_bytes,
                        width: None,
                        height: None,
                        thumbhash: None,
                        sha256: None,
                        source_gif_key: None,
                        created_at: Utc::now(),
                    };
                    (StatusCode::OK, Json(dto)).into_response()
                },
            ),
        )
        .route(
            "/api/v1/attachments/{attachment_id}",
            get(
                |State(st): State<HarnessState>, Path(attachment_id): Path<Uuid>| async move {
                    st.download_calls.fetch_add(1, Ordering::SeqCst);
                    if st.hold_downloads.load(Ordering::SeqCst) {
                        st.download_release.notified().await;
                    }
                    let maybe = st.attachments.lock().unwrap().get(&attachment_id).cloned();
                    match maybe {
                        Some(bytes) => (StatusCode::OK, bytes).into_response(),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(ApiError::new(ErrorCode::NotFound, "attachment not found")),
                        )
                            .into_response(),
                    }
                },
            ),
        )
        .route(
            "/api/v1/users/{user_id}/avatar",
            get(
                |State(st): State<HarnessState>, Path(user_id): Path<Uuid>| async move {
                    let maybe = st.avatars.lock().unwrap().get(&user_id).cloned();
                    match maybe {
                        Some(bytes) => (StatusCode::OK, bytes).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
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
                    let call_id = Uuid::new_v4();
                    Json(StartCallResponse {
                        call: CallDto {
                            id: call_id,
                            chat_id,
                            kind: CallKind::Dm,
                            status: CallStatus::Active,
                            started_by: st.user_id,
                            livekit_room: format!("room-{call_id}"),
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
                        },
                        livekit_url: "wss://livekit.test".to_string(),
                        token: "lk-token".to_string(),
                        expires_in_secs: 3600,
                    })
                },
            ),
        )
        .route(
            "/api/v1/calls/{call_id}/leave",
            post(
                |State(st): State<HarnessState>, Path(_call_id): Path<Uuid>| async move {
                    st.leave_call_hits.fetch_add(1, Ordering::SeqCst);
                    if st.hang_logout_tail.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_secs(15)).await;
                    }
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/api/v1/telemetry",
            post(
                |State(st): State<HarnessState>, Json(req): Json<TelemetryBatchRequest>| async move {
                    if st.hang_logout_tail.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_secs(15)).await;
                    }
                    Json(TelemetryBatchResponse {
                        accepted: req.events.len(),
                    })
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_ws(mut socket: WebSocket, st: HarnessState) {
    if let Some(Ok(AxumWsMessage::Text(text))) = socket.recv().await
        && let Ok(ClientWsFrame::Hello { .. }) = serde_json::from_str(&text)
    {
        let ack = ServerWsFrame::HelloAck {
            chats: vec![ChatSyncSummary {
                chat_id: st.chat_id,
                last_msg_seq: 0,
                last_event_seq: 0,
                unread_count: 0,
                resync_required: false,
            }],
            online_user_ids: vec![st.user_id, st.peer_id],
            active_calls: Vec::new(),
            negotiated_capabilities: Vec::new(),
        };
        if let Ok(payload) = serde_json::to_string(&ack)
            && socket
                .send(AxumWsMessage::Text(payload.into()))
                .await
                .is_err()
        {
            return;
        }
    }

    while let Some(Ok(msg)) = socket.recv().await {
        if matches!(msg, AxumWsMessage::Close(_)) {
            break;
        }
    }
}

async fn wait_snapshot<F>(rt: &CoreRuntime, timeout: Duration, mut pred: F) -> Arc<AppStateSnapshot>
where
    F: FnMut(&AppStateSnapshot) -> bool,
{
    let mut rx = rt.subscribe_snapshots();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snap = rx.borrow_and_update().clone();
        if pred(&snap) {
            return snap;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            panic!("timed out waiting for snapshot condition");
        }
        if tokio::time::timeout(deadline - now, rx.changed())
            .await
            .is_err()
        {
            let snap = rx.borrow_and_update().clone();
            if pred(&snap) {
                return snap;
            }
            panic!("timed out waiting for snapshot condition");
        }
    }
}

fn login_runtime(rt: &CoreRuntime, server_url: &str) {
    rt.send_command(CoreCommand::Login {
        server_url: server_url.to_string(),
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
}

fn encode_solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, Rgba(rgba));
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(img.as_raw(), w, h, ColorType::Rgba8.into())
        .expect("encode png");
    out
}

fn encode_animated_gif(w: u32, h: u32, frame_count: usize) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new(Cursor::new(&mut out));
        encoder.set_repeat(Repeat::Infinite).expect("set repeat");
        for i in 0..frame_count {
            let color = Rgba([(i as u8).wrapping_mul(25), 120, 200, 255]);
            let img = RgbaImage::from_pixel(w, h, color);
            let frame = Frame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(100, 1));
            encoder.encode_frame(frame).expect("encode gif frame");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_upload_attachment_from_path_streams_and_retries_401() {
    let state = HarnessState::new();
    state.fail_first_upload_401.store(true, Ordering::SeqCst);
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("upload-401"));
    let secrets = Arc::new(InMemorySecretStore::default());
    let media = Arc::new(MockMediaEngine::default());
    let rt = CoreRuntime::with_config(
        storage,
        secrets,
        media,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    let temp_dir = std::env::temp_dir().join(format!("rudis-t5-up-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let delete_path = temp_dir.join("ephemeral.bin");
    let keep_path = temp_dir.join("keep.bin");
    let payload_a: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
    let payload_b: Vec<u8> = (0..64 * 1024).map(|i| ((i * 7) % 251) as u8).collect();
    std::fs::write(&delete_path, &payload_a).unwrap();
    std::fs::write(&keep_path, &payload_b).unwrap();

    // Upload 1: 401 on first attempt -> refresh -> reopen file -> 200 OK; delete_source = true.
    rt.send_command(CoreCommand::UploadAttachmentFromPath {
        chat_id: state.chat_id,
        path: delete_path.clone(),
        filename: "ephemeral.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        mode: AttachmentUploadMode::File,
        delete_source: true,
    });

    let snap = wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.pending_uploads.len() == 1
    })
    .await;
    assert_eq!(snap.pending_uploads[0].original_filename, "ephemeral.bin");
    assert_eq!(state.upload_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.uploaded_payloads.lock().unwrap()[0], payload_a);
    assert!(
        !delete_path.exists(),
        "delete_source = true must delete the temporary file after upload"
    );

    // Upload 2: delete_source = false must preserve the file.
    rt.send_command(CoreCommand::UploadAttachmentFromPath {
        chat_id: state.chat_id,
        path: keep_path.clone(),
        filename: "keep.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        mode: AttachmentUploadMode::File,
        delete_source: false,
    });

    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.pending_uploads.len() == 2
    })
    .await;
    assert!(
        keep_path.exists(),
        "delete_source = false must leave the source file untouched"
    );
    assert_eq!(std::fs::read(&keep_path).unwrap(), payload_b);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_upload_from_path_missing_or_oversized_fails_cleanly() {
    let state = HarnessState::new();
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("upload-err"));
    let secrets = Arc::new(InMemorySecretStore::default());
    let media = Arc::new(MockMediaEngine::default());
    let rt = CoreRuntime::with_config(
        storage,
        secrets,
        media,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    // 1. Missing file fails cleanly without blocking CoreWorker.
    let missing_path =
        std::env::temp_dir().join(format!("rudis-does-not-exist-{}.bin", Uuid::new_v4()));
    rt.send_command(CoreCommand::UploadAttachmentFromPath {
        chat_id: state.chat_id,
        path: missing_path,
        filename: "missing.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        mode: AttachmentUploadMode::File,
        delete_source: true,
    });

    let snap1 = wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.status_banner
            .as_deref()
            .is_some_and(|b| b.contains("failed to open attachment file"))
    })
    .await;
    assert!(snap1.pending_uploads.is_empty());

    // 2. Server 413 Payload Too Large fails cleanly and still deletes source when delete_source = true.
    state.return_413_on_upload.store(true, Ordering::SeqCst);
    let oversized_path =
        std::env::temp_dir().join(format!("rudis-oversized-{}.bin", Uuid::new_v4()));
    std::fs::write(&oversized_path, vec![0xABu8; 4096]).unwrap();

    rt.send_command(CoreCommand::UploadAttachmentFromPath {
        chat_id: state.chat_id,
        path: oversized_path.clone(),
        filename: "huge.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        mode: AttachmentUploadMode::File,
        delete_source: true,
    });

    let snap2 = wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.status_banner
            .as_deref()
            .is_some_and(|b| b.contains("attachment too large"))
    })
    .await;
    assert!(snap2.pending_uploads.is_empty());
    assert!(
        !oversized_path.exists(),
        "delete_source = true must delete temp file even on HTTP 413"
    );

    // CoreWorker remains responsive.
    rt.send_command(CoreCommand::SelectChat {
        chat_id: Some(state.chat_id),
    });
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.selected_chat_id == Some(state.chat_id)
    })
    .await;
}

#[tokio::test]
async fn test_download_attachment_streams_and_cache_hit_skips_memory_read() {
    let state = HarnessState::new();
    let att_id = Uuid::new_v4();
    let payload: Vec<u8> = (0..256 * 1024).map(|i| (i % 199) as u8).collect();
    state
        .attachments
        .lock()
        .unwrap()
        .insert(att_id, payload.clone());
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("dl-stream"));
    let secrets = Arc::new(InMemorySecretStore::default());
    let media = Arc::new(MockMediaEngine::default());
    let rt = CoreRuntime::with_config(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        secrets,
        media,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    let reads_before = storage.read_calls();

    // First download streams from HTTP directly to disk cache without calling storage.read_file.
    rt.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: None,
    });
    let snap1 = wait_snapshot(&rt, Duration::from_secs(5), |s| {
        matches!(
            s.attachment_states.get(&att_id),
            Some(AttachmentLoadState::Ready {
                local_path: Some(_)
            })
        )
    })
    .await;
    assert_eq!(state.download_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        storage.read_calls(),
        reads_before,
        "streamed download must not read bytes into memory"
    );
    let Some(AttachmentLoadState::Ready {
        local_path: Some(rel_path),
    }) = snap1.attachment_states.get(&att_id)
    else {
        panic!("expected Ready with local_path");
    };
    assert_eq!(std::fs::read(storage.abs(rel_path)).unwrap(), payload);

    // Second DownloadAttachment with save_path: None is a cache hit with zero HTTP and zero read_file.
    let rev_before = snap1.revision;
    rt.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: None,
    });
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.revision > rev_before
            && matches!(
                s.attachment_states.get(&att_id),
                Some(AttachmentLoadState::Ready {
                    local_path: Some(_)
                })
            )
    })
    .await;
    assert_eq!(
        state.download_calls.load(Ordering::SeqCst),
        1,
        "cache hit must not issue a second HTTP GET"
    );
    assert_eq!(
        storage.read_calls(),
        reads_before,
        "cache hit with save_path: None must not call read_file into Vec<u8>"
    );
}

#[tokio::test]
async fn test_decode_image_downscales_over_1600px_and_gif_fallback() {
    let state = HarnessState::new();
    let png_id = Uuid::new_v4();
    let gif_id = Uuid::new_v4();
    let png_bytes = encode_solid_png(4000, 3000, [40, 120, 220, 255]);
    // 800x800 x 10 frames => ~28 MiB decoded (> 16 MiB Android DecodedImageLru),
    // while frame 0 alone is 800*800*4 = 2.56 MiB (<= 16 MiB).
    let gif_bytes = encode_animated_gif(800, 800, 10);

    state
        .attachments
        .lock()
        .unwrap()
        .insert(png_id, png_bytes.clone());
    state
        .attachments
        .lock()
        .unwrap()
        .insert(gif_id, gif_bytes.clone());
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("decode-scale"));
    let secrets = Arc::new(InMemorySecretStore::default());
    let media = Arc::new(MockMediaEngine::default());
    let rt = CoreRuntime::with_config(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        secrets,
        media,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    // 1. 4000x3000 PNG downscales to 1600x1200 in RAM, while original stays in AttachmentCache.
    // RequestImageOriginal fetches the full attachment into AttachmentCache (setting local_path: Some),
    // whereas RequestImagePreview fetches `?variant=preview` into the separate preview cache.
    rt.send_command(CoreCommand::RequestImageOriginal {
        attachment_id: png_id,
    });
    let snap = wait_snapshot(&rt, Duration::from_secs(15), |s| {
        matches!(
            s.attachment_states.get(&png_id),
            Some(AttachmentLoadState::Ready {
                local_path: Some(_)
            })
        )
    })
    .await;
    let decoded_png = snap
        .decoded_images
        .get(&png_id)
        .expect("downscaled PNG must be present in decoded_images");
    assert_eq!(decoded_png.w, 1600);
    assert_eq!(decoded_png.h, 1200);
    assert!(decoded_png.approx_bytes() <= 16 * 1024 * 1024);

    let Some(AttachmentLoadState::Ready {
        local_path: Some(png_rel),
    }) = snap.attachment_states.get(&png_id)
    else {
        panic!("expected Ready with local_path for PNG");
    };
    assert_eq!(
        std::fs::read(storage.abs(png_rel)).unwrap(),
        png_bytes,
        "disk cache must keep original unscaled PNG bytes"
    );

    // 2. Oversized multi-frame GIF falls back to 1st frame instead of blank Ready.
    rt.send_command(CoreCommand::RequestImagePreview {
        attachment_id: gif_id,
        user_initiated: false,
    });
    let snap_gif = wait_snapshot(&rt, Duration::from_secs(15), |s| {
        matches!(
            s.attachment_states.get(&gif_id),
            Some(AttachmentLoadState::Ready { .. } | AttachmentLoadState::Failed(_))
        )
    })
    .await;
    assert!(
        matches!(
            snap_gif.attachment_states.get(&gif_id),
            Some(AttachmentLoadState::Ready { .. })
        ),
        "first frame of 800x800 GIF fits in 16 MiB and should fall back to static Ready"
    );
    let decoded_gif = snap_gif
        .decoded_images
        .get(&gif_id)
        .expect("Ready state must never be blank in decoded_images");
    assert!(!decoded_gif.is_animated());
    assert_eq!(decoded_gif.w, 800);
    assert_eq!(decoded_gif.h, 800);

    // 3. When even the first frame exceeds DecodedImageLru budget, result is Failed (never blank Ready).
    let tiny_storage = Arc::new(DiskCountingStorage::new("decode-tiny-budget"));
    let mut tiny_cfg = CoreRuntimeConfig::for_android(
        "pixel".into(),
        Some(server_url.clone()),
        "Android 15".into(),
    );
    tiny_cfg.decoded_image_cache_bytes = 1024;
    let tiny_rt = CoreRuntime::with_config(
        tiny_storage,
        Arc::new(InMemorySecretStore::default()),
        Arc::new(MockMediaEngine::default()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        tiny_cfg,
    )
    .expect("spawn tiny runtime");
    login_runtime(&tiny_rt, &server_url);
    wait_snapshot(&tiny_rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;
    tiny_rt.send_command(CoreCommand::RequestImagePreview {
        attachment_id: gif_id,
        user_initiated: false,
    });
    let snap_fail = wait_snapshot(&tiny_rt, Duration::from_secs(10), |s| {
        matches!(
            s.attachment_states.get(&gif_id),
            Some(AttachmentLoadState::Failed(_))
        )
    })
    .await;
    assert!(!snap_fail.decoded_images.contains_key(&gif_id));
}

#[tokio::test]
async fn test_trim_memory_moderate_and_critical_preserves_pinned() {
    let mut app_state = AppState::new();
    let img_pinned = Uuid::new_v4();
    let img_evict = Uuid::new_v4();
    let av_pinned = Uuid::new_v4();
    let av_evict = Uuid::new_v4();

    let dummy_img = Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        has_alpha: false,
        rgba: vec![255u8; 16],
        frames: Vec::new(),
    });
    assert!(app_state.cache_decoded_image(img_pinned, Arc::clone(&dummy_img)));
    assert!(app_state.cache_decoded_image(img_evict, Arc::clone(&dummy_img)));
    app_state.insert_avatar_image(av_pinned, "aa11".to_string(), Arc::clone(&dummy_img));
    app_state.insert_avatar_image(av_evict, "bb22".to_string(), Arc::clone(&dummy_img));
    app_state.insert_gif_preview_compact(
        "gif:1".to_string(),
        Arc::new(vec![1, 2, 3]),
        Arc::clone(&dummy_img),
        true,
    );
    app_state.insert_gif_preview_animated("gif:1".to_string(), Arc::clone(&dummy_img));

    let pinned_images: HashSet<Uuid> = [img_pinned].into_iter().collect();
    let pinned_avatars: HashSet<Uuid> = [av_pinned].into_iter().collect();

    // Moderate: clears unpinned decoded_images + GIF Level 2 (keeps Level 1 and all avatars).
    app_state.trim_memory(MemoryTrimLevel::Moderate, &pinned_images, &pinned_avatars);
    let snap_mod = app_state.snapshot();
    assert!(snap_mod.decoded_images.contains_key(&img_pinned));
    assert!(!snap_mod.decoded_images.contains_key(&img_evict));
    assert!(
        snap_mod
            .avatar_images
            .contains_key(&(av_pinned, "aa11".to_string()))
    );
    assert!(
        snap_mod
            .avatar_images
            .contains_key(&(av_evict, "bb22".to_string()))
    );
    assert!(matches!(
        snap_mod.gif_previews.get("gif:1"),
        Some(rudis_core::GifPreviewState::ReadyStatic { .. })
    ));

    // Critical: clears unpinned decoded_images, both GIF levels, and unpinned avatars.
    app_state.trim_memory(MemoryTrimLevel::Critical, &pinned_images, &pinned_avatars);
    let snap_crit = app_state.snapshot();
    assert!(snap_crit.decoded_images.contains_key(&img_pinned));
    assert!(!snap_crit.decoded_images.contains_key(&img_evict));
    assert!(
        snap_crit
            .avatar_images
            .contains_key(&(av_pinned, "aa11".to_string()))
    );
    assert!(
        !snap_crit
            .avatar_images
            .contains_key(&(av_evict, "bb22".to_string()))
    );
    assert!(snap_crit.gif_previews.is_empty());

    // Also verify end-to-end CoreCommand::TrimMemory through CoreRuntime.
    let state = HarnessState::new();
    let png_a = Uuid::new_v4();
    let png_b = Uuid::new_v4();
    let small_png = encode_solid_png(16, 16, [10, 20, 30, 255]);
    state
        .attachments
        .lock()
        .unwrap()
        .insert(png_a, small_png.clone());
    state.attachments.lock().unwrap().insert(png_b, small_png);
    let server_url = spawn_harness(state).await;

    let rt = CoreRuntime::with_config(
        Arc::new(DiskCountingStorage::new("trim-rt")),
        Arc::new(InMemorySecretStore::default()),
        Arc::new(MockMediaEngine::default()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");
    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    rt.send_command(CoreCommand::RequestImagePreview {
        attachment_id: png_a,
        user_initiated: false,
    });
    rt.send_command(CoreCommand::RequestImagePreview {
        attachment_id: png_b,
        user_initiated: false,
    });
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.decoded_images.contains_key(&png_a) && s.decoded_images.contains_key(&png_b)
    })
    .await;

    rt.send_command(CoreCommand::TrimMemory {
        level: MemoryTrimLevel::Moderate,
        pinned_image_ids: [png_a].into_iter().collect(),
        pinned_avatar_ids: HashSet::new(),
    });
    let trimmed = wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.decoded_images.contains_key(&png_a) && !s.decoded_images.contains_key(&png_b)
    })
    .await;
    assert_eq!(trimmed.decoded_images.len(), 1);
}

#[tokio::test]
async fn test_clear_media_cache_updates_bytes_counter() {
    let state = HarnessState::new();
    let att_id = Uuid::new_v4();
    let payload = vec![0x5Au8; 64 * 1024];
    state
        .attachments
        .lock()
        .unwrap()
        .insert(att_id, payload.clone());
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("clear-cache"));
    let rt = CoreRuntime::with_config(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        Arc::new(InMemorySecretStore::default()),
        Arc::new(MockMediaEngine::default()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    rt.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: None,
    });
    let snap_filled = wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.media_cache_bytes >= payload.len() as u64
    })
    .await;
    assert!(snap_filled.media_cache_bytes >= payload.len() as u64);

    let scope_dir = AttachmentCache::scope_dir_for(&server_url, state.user_id);
    assert!(!storage.list_files(&scope_dir).unwrap().is_empty());

    rt.send_command(CoreCommand::ClearMediaCache);
    wait_snapshot(&rt, Duration::from_secs(5), |s| s.media_cache_bytes == 0).await;
    assert!(
        storage.list_files(&scope_dir).unwrap().is_empty(),
        "ClearMediaCache must remove cached files on disk"
    );
}

#[tokio::test]
async fn test_logout_during_call_with_hanging_server_completes_within_5s() {
    let state = HarnessState::new();
    let att_id = Uuid::new_v4();
    state
        .attachments
        .lock()
        .unwrap()
        .insert(att_id, vec![0x33u8; 32 * 1024]);
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("logout-hang"));
    let secrets = Arc::new(InMemorySecretStore::default());
    let media = Arc::new(MockMediaEngine::default());
    let rt = CoreRuntime::with_config(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        media,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    // Populate disk cache before logout.
    rt.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: None,
    });
    wait_snapshot(&rt, Duration::from_secs(5), |s| s.media_cache_bytes > 0).await;

    // Join an active call.
    rt.send_command(CoreCommand::StartCall {
        chat_id: state.chat_id,
        with_video: false,
    });
    wait_snapshot(&rt, Duration::from_secs(5), |s| s.active_call.is_some()).await;

    // Now make /calls/{id}/leave, /telemetry/events, and /auth/logout hang for 15s.
    state.hang_logout_tail.store(true, Ordering::SeqCst);

    let started = Instant::now();
    rt.send_command(CoreCommand::Logout);
    let snap_out = wait_snapshot(&rt, Duration::from_secs(6), |s| {
        s.auth_phase == AuthPhase::LoggedOut
    })
    .await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "Logout with hanging server must complete within 5s (took {elapsed:?})"
    );
    assert!(snap_out.active_call.is_none());
    assert_eq!(snap_out.media_cache_bytes, 0);
    assert!(
        secrets.load_secret("session_tokens").unwrap().is_none(),
        "Logout must delete stored session secret"
    );
    let scope_dir = AttachmentCache::scope_dir_for(&server_url, state.user_id);
    assert!(
        storage.list_files(&scope_dir).unwrap().is_empty(),
        "Logout must clear scoped AttachmentCache on disk"
    );
}

#[test]
fn test_eviction_and_total_bytes_ignore_in_flight_part_files() {
    let storage = Arc::new(DiskCountingStorage::new("i1-part-evict"));
    let user_id = Uuid::new_v4();
    let cache = AttachmentCache::with_budget_bytes(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        "https://example.invalid",
        user_id,
        1000,
    );

    let att_a = Uuid::new_v4();
    let att_in_flight = Uuid::new_v4();
    let att_b = Uuid::new_v4();

    cache.put(att_a, &vec![0x11u8; 600]).expect("put att_a");

    let temp_path = cache
        .temp_download_path(att_in_flight)
        .expect("disk-backed temp_download_path");
    std::fs::write(&temp_path, vec![0x22u8; 500]).expect("write in-flight .part file");

    assert_eq!(
        cache.total_bytes().expect("total_bytes"),
        600,
        "total_bytes must ignore in-flight .part.<uuid> files"
    );

    // Committing att_b pushes committed total to 1200 > 1000 and triggers evict_over_budget.
    cache.put(att_b, &vec![0x33u8; 600]).expect("put att_b");

    assert!(
        temp_path.is_file(),
        "evict_over_budget must not delete an active .part.<uuid> file from another download"
    );
    assert!(
        !cache.has_cached(att_a),
        "oldest committed entry must be evicted"
    );
    assert!(cache.has_cached(att_b), "new entry must remain cached");
    assert_eq!(cache.total_bytes().expect("total_bytes after evict"), 600);
}

#[tokio::test]
async fn test_logout_cancels_hanging_upload_and_deletes_temp_source() {
    let state = HarnessState::new();
    state.hang_uploads.store(true, Ordering::SeqCst);
    let server_url = spawn_harness(state.clone()).await;

    let rt = CoreRuntime::with_config(
        Arc::new(DiskCountingStorage::new("i2-upload-cancel")),
        Arc::new(InMemorySecretStore::default()),
        Arc::new(MockMediaEngine::default()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    let temp_dir = std::env::temp_dir().join(format!("rudis-i2-up-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");
    let delete_path = temp_dir.join("ephemeral.bin");
    let keep_path = temp_dir.join("keep.bin");
    std::fs::write(&delete_path, vec![0xAAu8; 4096]).expect("write ephemeral");
    std::fs::write(&keep_path, vec![0xBBu8; 4096]).expect("write keep");

    rt.send_command(CoreCommand::UploadAttachmentFromPath {
        chat_id: state.chat_id,
        path: delete_path.clone(),
        filename: "ephemeral.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        mode: AttachmentUploadMode::File,
        delete_source: true,
    });
    rt.send_command(CoreCommand::UploadAttachmentFromPath {
        chat_id: state.chat_id,
        path: keep_path.clone(),
        filename: "keep.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        mode: AttachmentUploadMode::File,
        delete_source: false,
    });

    let wait_started = Instant::now();
    while state.upload_attempts.load(Ordering::SeqCst) < 2 {
        assert!(
            wait_started.elapsed() < Duration::from_secs(3),
            "uploads did not reach server"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    rt.send_command(CoreCommand::Logout);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::LoggedOut
    })
    .await;

    let delete_deadline = Instant::now() + Duration::from_secs(2);
    while delete_path.exists() && Instant::now() < delete_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !delete_path.exists(),
        "Logout must immediately cancel hanging upload and delete delete_source=true file"
    );
    assert!(
        keep_path.exists(),
        "Logout must not delete delete_source=false file"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_logout_cancels_in_flight_download_without_writing_cache_or_save_path() {
    let state = HarnessState::new();
    let att_id = Uuid::new_v4();
    state
        .attachments
        .lock()
        .unwrap()
        .insert(att_id, vec![0x44u8; 16 * 1024]);
    state.hold_downloads.store(true, Ordering::SeqCst);
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("i2-download-cancel"));
    let rt = CoreRuntime::with_config(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        Arc::new(InMemorySecretStore::default()),
        Arc::new(MockMediaEngine::default()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::default()),
        CoreRuntimeConfig::for_android(
            "pixel".into(),
            Some(server_url.clone()),
            "Android 15".into(),
        ),
    )
    .expect("spawn runtime");

    login_runtime(&rt, &server_url);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    rt.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: Some("saved/after_logout.bin".to_string()),
    });

    let wait_started = Instant::now();
    while state.download_calls.load(Ordering::SeqCst) < 1 {
        assert!(
            wait_started.elapsed() < Duration::from_secs(3),
            "download did not reach server"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    rt.send_command(CoreCommand::Logout);
    wait_snapshot(&rt, Duration::from_secs(5), |s| {
        s.auth_phase == AuthPhase::LoggedOut
    })
    .await;

    // Release the held HTTP response after Logout and allow any uncanceled task to run.
    state.download_release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let scope_dir = AttachmentCache::scope_dir_for(&server_url, state.user_id);
    assert!(
        storage.list_files(&scope_dir).unwrap().is_empty(),
        "Cancelled download must not commit or recreate files in AttachmentCache after Logout"
    );
    assert!(
        !storage.exists_file("saved/after_logout.bin"),
        "Cancelled download must not write save_path after Logout"
    );
}

#[tokio::test]
async fn test_clear_contents_keeps_cache_usable_until_logout_clear() {
    let storage = Arc::new(DiskCountingStorage::new("f1-clear-contents"));
    let cache = AttachmentCache::new(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        "https://chat.example.test",
        Uuid::new_v4(),
    );

    let put_id_before = Uuid::new_v4();
    let stream_id_before = Uuid::new_v4();
    cache
        .put(put_id_before, b"before-put")
        .expect("initial put");
    let temp_before = cache
        .temp_download_path(stream_id_before)
        .expect("temp path before");
    std::fs::create_dir_all(temp_before.parent().expect("parent dir")).expect("mkdir");
    std::fs::write(&temp_before, b"before-stream").expect("write temp before");
    cache
        .commit_streamed_file(stream_id_before, &temp_before)
        .expect("initial commit_streamed_file");
    assert!(cache.has_cached(put_id_before));
    assert!(cache.has_cached(stream_id_before));

    cache.clear_contents().expect("clear_contents");
    assert!(!cache.has_cached(put_id_before));
    assert!(!cache.has_cached(stream_id_before));
    assert_eq!(cache.get(put_id_before).expect("get after clear"), None);
    assert_eq!(
        cache
            .get(stream_id_before)
            .expect("get streamed after clear"),
        None
    );

    // Subsequent writes and reads in the same session must still succeed.
    let put_id_after = Uuid::new_v4();
    let stream_id_after = Uuid::new_v4();
    cache
        .put(put_id_after, b"after-put")
        .expect("put after clear_contents");
    let temp_after = cache
        .temp_download_path(stream_id_after)
        .expect("temp path after");
    std::fs::create_dir_all(temp_after.parent().expect("parent dir")).expect("mkdir");
    std::fs::write(&temp_after, b"after-stream").expect("write temp after");
    cache
        .commit_streamed_file(stream_id_after, &temp_after)
        .expect("commit_streamed_file after clear_contents");
    assert!(cache.has_cached(put_id_after));
    assert!(cache.has_cached(stream_id_after));
    assert_eq!(
        cache.get(put_id_after).expect("get put after"),
        Some(b"after-put".to_vec())
    );
    assert_eq!(
        cache.get(stream_id_after).expect("get stream after"),
        Some(b"after-stream".to_vec())
    );

    // Background variant also keeps cache usable.
    cache
        .clear_contents_background()
        .await
        .expect("clear_contents_background");
    assert!(!cache.has_cached(put_id_after));
    cache
        .put(put_id_after, b"after-bg-clear")
        .expect("put after clear_contents_background");
    assert_eq!(
        cache.get(put_id_after).expect("get after bg clear"),
        Some(b"after-bg-clear".to_vec())
    );

    // Logout clear() permanently disables the cache instance, and clear_contents() does not undo it.
    cache.clear().expect("logout clear");
    assert!(
        cache.put(Uuid::new_v4(), b"after-logout").is_err(),
        "put must fail after logout clear()"
    );
    cache
        .clear_contents()
        .expect("clear_contents after logout must be no-op Ok");
    assert!(
        cache.put(Uuid::new_v4(), b"still-logged-out").is_err(),
        "clear_contents must not reset cleared flag after logout clear()"
    );
}

struct DiskPartStorageAdapter {
    storage: Arc<DiskCountingStorage>,
    inner: rudis_core::MemoryPartFileStorage,
}

impl std::fmt::Debug for DiskPartStorageAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskPartStorageAdapter").finish()
    }
}

impl DiskPartStorageAdapter {
    fn new(storage: Arc<DiskCountingStorage>) -> Self {
        Self {
            storage,
            inner: rudis_core::MemoryPartFileStorage::new(),
        }
    }
}

impl rudis_core::PartFileStorage for DiskPartStorageAdapter {
    fn file_len(&self, key: &str) -> Result<u64, StorageError> {
        rudis_core::PartFileStorage::file_len(&self.inner, key)
    }

    fn append_chunk(&self, key: &str, chunk: &[u8]) -> Result<u64, StorageError> {
        rudis_core::PartFileStorage::append_chunk(&self.inner, key, chunk)
    }

    fn truncate(&self, key: &str, len: u64) -> Result<(), StorageError> {
        rudis_core::PartFileStorage::truncate(&self.inner, key, len)
    }

    fn read_chunk(&self, key: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        rudis_core::PartFileStorage::read_chunk(&self.inner, key, offset, buf)
    }

    fn commit_atomic(&self, key: &str, dest_rel_path: &str) -> Result<(), StorageError> {
        let mut bytes = Vec::new();
        let mut buf = [0u8; 4096];
        let mut offset = 0u64;
        loop {
            let n = rudis_core::PartFileStorage::read_chunk(&self.inner, key, offset, &mut buf)?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
            offset = offset.saturating_add(n as u64);
        }
        rudis_core::PartFileStorage::commit_atomic(&self.inner, key, dest_rel_path)?;
        self.storage.write_file(dest_rel_path, &bytes)
    }

    fn delete_part(&self, key: &str) -> Result<(), StorageError> {
        rudis_core::PartFileStorage::delete_part(&self.inner, key)
    }

    fn read_meta(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        rudis_core::PartFileStorage::read_meta(&self.inner, key)
    }

    fn write_meta(&self, key: &str, bytes: &[u8]) -> Result<(), StorageError> {
        rudis_core::PartFileStorage::write_meta(&self.inner, key, bytes)
    }
}

#[tokio::test]
async fn test_finalize_committed_file_evicts_over_budget_after_resumable_download() {
    let state = HarnessState::new();
    let att_old = Uuid::new_v4();
    let att_new = Uuid::new_v4();
    state
        .attachments
        .lock()
        .unwrap()
        .insert(att_new, vec![0xABu8; 600]);
    let server_url = spawn_harness(state.clone()).await;

    let storage = Arc::new(DiskCountingStorage::new("k-i1-r1-evict"));
    let cache = AttachmentCache::with_budget_bytes(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        &server_url,
        state.user_id,
        1000,
    );
    cache
        .put(att_old, &vec![0x11u8; 600])
        .expect("seed oldest cached attachment");
    assert_eq!(cache.total_bytes().expect("initial total"), 600);

    let http = rudis_core::HttpClient::new(&server_url).expect("http client");
    http.set_tokens(Some(rudis_core::SessionTokens {
        access_token: "test-access".to_string(),
        refresh_token: "test-refresh".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 900,
    }))
    .await;

    let rel_path = cache.rel_path_for(att_new);
    let part_key = att_new.to_string();
    let part_storage = DiskPartStorageAdapter::new(Arc::clone(&storage));
    let spec = rudis_core::ResumableDownloadSpec {
        attachment_id: att_new,
        part_key: &part_key,
        dest_rel_path: &rel_path,
        expected_sha256: None,
        if_range_etag: None,
        max_allowed_bytes: 1024 * 1024,
    };
    let outcome = http
        .download_attachment_resumable(&spec, &part_storage, |_, _| {})
        .await
        .expect("resumable download succeeds");
    assert_eq!(outcome.total_bytes, 600);

    let total_after = cache
        .finalize_committed_file_background(att_new)
        .await
        .expect("finalize committed file");
    assert_eq!(
        total_after, 600,
        "LRU eviction must keep cache within max_bytes budget after resumable download"
    );
    assert!(
        !cache.has_cached(att_old),
        "oldest entry must be evicted once resumable download exceeds budget"
    );
    assert!(
        cache.has_cached(att_new),
        "newly downloaded entry must remain cached"
    );
}

#[tokio::test]
async fn test_finalize_committed_file_deletes_file_when_cache_cleared() {
    let storage = Arc::new(DiskCountingStorage::new("k-i1-r1-cleared"));
    let user_id = Uuid::new_v4();
    let cache = AttachmentCache::with_budget_bytes(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        "https://example.invalid",
        user_id,
        1024 * 1024,
    );
    let att_id = Uuid::new_v4();
    let rel_path = cache.rel_path_for(att_id);
    let abs_path = storage.abs(&rel_path);

    // Clear the cache (simulating logout/session revoke), then simulate a racing commit writing
    // directly to rel_path before finalize runs.
    cache.clear().expect("clear cache");
    storage
        .write_file(&rel_path, &[0xCDu8; 256])
        .expect("simulate racing committed file");
    assert!(
        abs_path.is_file(),
        "precondition: racing file exists on disk"
    );

    let err = cache
        .finalize_committed_file_background(att_id)
        .await
        .expect_err("finalize must fail when cache is cleared");
    assert!(
        err.to_string().contains("cleared"),
        "unexpected error: {err}"
    );
    assert!(
        !abs_path.exists(),
        "finalize must delete racing committed file when cache is cleared"
    );
    assert_eq!(
        cache
            .total_bytes()
            .expect("total_bytes after cleared finalize"),
        0
    );
}
