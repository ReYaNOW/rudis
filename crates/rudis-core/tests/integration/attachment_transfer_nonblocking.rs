//! Cross-OS loopback HTTP tests verifying that slow attachment uploads and downloads
//! run in background tasks without blocking `CoreWorker` command handling, and that
//! `Logout` aborts in-flight transfers and discards stale results.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime,
    CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore, InMemoryStorage, MediaEngine,
    MockMediaEngine, NoopNotificationSink, StateStorage,
};
use rudis_proto::{
    ApiError, AttachmentDto, AttachmentKind, AttachmentUploadMode, AuthResponse, AuthTokensDto,
    ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, ErrorCode, MessagesPageResponse, UserDto,
    UserKind, UserSummaryDto,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

struct AttachmentServer {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat_a: Uuid,
    chat_b: Uuid,
    attachment_id: Uuid,
    download_bytes: Vec<u8>,
    upload_started: AtomicBool,
    release_upload: Notify,
    download_started: AtomicBool,
    release_download: Notify,
}

impl AttachmentServer {
    fn new() -> Self {
        Self {
            me: make_user(Uuid::new_v4(), "alice", "Alice"),
            peer: make_user(Uuid::new_v4(), "bob", "Bob"),
            session_id: Uuid::new_v4(),
            chat_a: Uuid::new_v4(),
            chat_b: Uuid::new_v4(),
            attachment_id: Uuid::new_v4(),
            download_bytes: b"hello-rudis-attachment-payload".to_vec(),
            upload_started: AtomicBool::new(false),
            release_upload: Notify::new(),
            download_started: AtomicBool::new(false),
            release_download: Notify::new(),
        }
    }

    fn verify_bearer(&self, headers: &HeaderMap) -> Result<(), Response> {
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if presented == Some("access-att-1") {
            Ok(())
        } else {
            Err((
                StatusCode::UNAUTHORIZED,
                Json(ApiError::new(
                    ErrorCode::Unauthorized,
                    "access token invalid",
                )),
            )
                .into_response())
        }
    }

    fn chat_dto(&self, id: Uuid, title: &str) -> ChatDto {
        ChatDto {
            id,
            kind: ChatKind::Group,
            title: Some(title.to_string()),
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

async fn handle_login(State(st): State<Arc<AttachmentServer>>) -> Response {
    (
        StatusCode::OK,
        Json(AuthResponse {
            user: st.me.clone(),
            tokens: AuthTokensDto {
                access_token: "access-att-1".to_string(),
                refresh_token: "refresh-att-1".to_string(),
                expires_in_secs: 900,
                session_id: st.session_id,
            },
        }),
    )
        .into_response()
}

async fn handle_logout() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_users(headers: HeaderMap, State(st): State<Arc<AttachmentServer>>) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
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
    (StatusCode::OK, Json(users)).into_response()
}

async fn handle_chats(headers: HeaderMap, State(st): State<Arc<AttachmentServer>>) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    let chats = vec![
        st.chat_dto(st.chat_a, "Chat A"),
        st.chat_dto(st.chat_b, "Chat B"),
    ];
    (StatusCode::OK, Json(chats)).into_response()
}

async fn handle_get_messages(
    headers: HeaderMap,
    State(st): State<Arc<AttachmentServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    (
        StatusCode::OK,
        Json(MessagesPageResponse {
            messages: Vec::new(),
            has_more_before: false,
            has_more_after: false,
        }),
    )
        .into_response()
}

async fn handle_ws_ticket() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ApiError::new(
            ErrorCode::ServiceUnavailable,
            "ws disabled in attachment loopback test",
        )),
    )
        .into_response()
}

async fn handle_upload_attachment(
    headers: HeaderMap,
    Path(chat_id): Path<Uuid>,
    State(st): State<Arc<AttachmentServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    st.upload_started.store(true, Ordering::SeqCst);
    st.release_upload.notified().await;

    let dto = AttachmentDto {
        id: st.attachment_id,
        chat_id,
        uploader_id: st.me.id,
        kind: AttachmentKind::File,
        original_filename: "slow.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        size_bytes: 16,
        width: None,
        height: None,
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: Utc::now(),
    };
    (StatusCode::CREATED, Json(dto)).into_response()
}

async fn handle_download_attachment(
    headers: HeaderMap,
    Path(_attachment_id): Path<Uuid>,
    State(st): State<Arc<AttachmentServer>>,
) -> Response {
    if let Err(resp) = st.verify_bearer(&headers) {
        return resp;
    }
    st.download_started.store(true, Ordering::SeqCst);
    st.release_download.notified().await;

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        st.download_bytes.clone(),
    )
        .into_response()
}

async fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn spawn_harness() -> (CoreRuntime, Arc<AttachmentServer>, Arc<InMemoryStorage>) {
    let server = Arc::new(AttachmentServer::new());
    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/auth/logout", post(handle_logout))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(handle_get_messages))
        .route(
            "/api/v1/chats/{chat_id}/attachments",
            post(handle_upload_attachment),
        )
        .route(
            "/api/v1/attachments/{attachment_id}",
            get(handle_download_attachment),
        )
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .with_state(Arc::clone(&server));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let server_url = format!("http://{addr}");

    let storage = Arc::new(InMemoryStorage::new());
    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        Arc::new(InMemorySecretStore::new()),
        media as Arc<dyn MediaEngine>,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            default_server_url: Some(server_url.clone()),
            ws_backoff: BackoffPolicy {
                base_ms: 500,
                max_ms: 1000,
                jitter_ratio: 0.0,
            },
            call_fsm: CallFsmConfig::default(),
            ..CoreRuntimeConfig::default()
        },
    )
    .expect("spawn CoreRuntime");

    runtime.send_command(CoreCommand::Login {
        server_url: server_url.clone(),
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_until(Duration::from_secs(5), || {
        let snap = runtime.snapshot();
        snap.auth_phase == AuthPhase::Authenticated && snap.chats.len() == 2
    })
    .await;

    (runtime, server, storage)
}

#[tokio::test]
async fn slow_upload_and_download_do_not_block_core_worker_commands() {
    let (runtime, server, storage) = spawn_harness().await;

    // 1. Start a slow upload that blocks on the loopback server.
    runtime.send_command(CoreCommand::UploadAttachment {
        chat_id: server.chat_a,
        filename: "slow.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        bytes: vec![0xAB; 16],
        mode: AttachmentUploadMode::File,
    });
    wait_until(Duration::from_secs(5), || {
        server.upload_started.load(Ordering::SeqCst)
    })
    .await;

    // While upload is blocked, CoreWorker must process SelectChat immediately.
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(server.chat_b),
    });
    wait_until(Duration::from_secs(2), || {
        runtime.snapshot().selected_chat_id == Some(server.chat_b)
    })
    .await;
    assert!(runtime.snapshot().pending_uploads.is_empty());

    // Release upload and confirm completion lands in pending_uploads.
    server.release_upload.notify_waiters();
    wait_until(Duration::from_secs(5), || {
        runtime
            .snapshot()
            .pending_uploads
            .iter()
            .any(|a| a.id == server.attachment_id)
    })
    .await;

    // 2. Start a slow download that blocks on the loopback server.
    let save_path = "downloads/slow.bin".to_string();
    runtime.send_command(CoreCommand::DownloadAttachment {
        attachment_id: server.attachment_id,
        save_path: Some(save_path.clone()),
    });
    wait_until(Duration::from_secs(5), || {
        server.download_started.load(Ordering::SeqCst)
    })
    .await;

    // While download is blocked, CoreWorker must process SelectChat immediately.
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(server.chat_a),
    });
    wait_until(Duration::from_secs(2), || {
        runtime.snapshot().selected_chat_id == Some(server.chat_a)
    })
    .await;
    assert!(matches!(
        runtime
            .snapshot()
            .attachment_states
            .get(&server.attachment_id),
        Some(AttachmentLoadState::Loading { .. })
    ));

    // Release download and verify Ready state and written file bytes.
    server.release_download.notify_waiters();
    wait_until(Duration::from_secs(5), || {
        matches!(
            runtime.snapshot().attachment_states.get(&server.attachment_id),
            Some(AttachmentLoadState::Ready {
                local_path: Some(path)
            }) if path == &save_path
        )
    })
    .await;
    assert_eq!(
        storage.read_file(&save_path).expect("read saved file"),
        Some(server.download_bytes.clone())
    );
}

#[tokio::test]
async fn logout_aborts_in_flight_attachment_transfer_and_ignores_stale_outcome() {
    let (runtime, server, _storage) = spawn_harness().await;

    runtime.send_command(CoreCommand::UploadAttachment {
        chat_id: server.chat_a,
        filename: "slow.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        bytes: vec![0xCD; 16],
        mode: AttachmentUploadMode::File,
    });
    wait_until(Duration::from_secs(5), || {
        server.upload_started.load(Ordering::SeqCst)
    })
    .await;

    // Logout must complete without waiting for the blocked upload and abort the task.
    runtime.send_command(CoreCommand::Logout);
    wait_until(Duration::from_secs(2), || {
        runtime.snapshot().auth_phase == AuthPhase::LoggedOut
    })
    .await;

    // Even if the server unblocks afterwards, stale upload outcome must never leak into state.
    server.release_upload.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let snap = runtime.snapshot();
    assert_eq!(snap.auth_phase, AuthPhase::LoggedOut);
    assert!(snap.pending_uploads.is_empty());
    assert!(snap.attachment_states.is_empty());
}

#[tokio::test]
async fn attachment_cache_clear_serializes_with_background_put_and_blocks_post_logout_writes() {
    use rudis_core::AttachmentCache;
    use std::sync::{Barrier, Mutex};

    struct BlockingFirstWriteStorage {
        inner: InMemoryStorage,
        gate: Mutex<Option<Arc<Barrier>>>,
    }

    impl StateStorage for BlockingFirstWriteStorage {
        fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, rudis_core::StorageError> {
            self.inner.read_file(rel_path)
        }

        fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), rudis_core::StorageError> {
            if let Some(barrier) = self.gate.lock().unwrap().take() {
                barrier.wait();
                barrier.wait();
            }
            self.inner.write_file(rel_path, bytes)
        }

        fn delete_file(&self, rel_path: &str) -> Result<(), rudis_core::StorageError> {
            self.inner.delete_file(rel_path)
        }

        fn remove_dir_all(&self, rel_path: &str) -> Result<(), rudis_core::StorageError> {
            self.inner.remove_dir_all(rel_path)
        }

        fn list_files(
            &self,
            rel_dir: &str,
        ) -> Result<Vec<rudis_core::StoredFileEntry>, rudis_core::StorageError> {
            self.inner.list_files(rel_dir)
        }
    }

    let barrier = Arc::new(Barrier::new(2));
    let storage = Arc::new(BlockingFirstWriteStorage {
        inner: InMemoryStorage::new(),
        gate: Mutex::new(Some(Arc::clone(&barrier))),
    });
    let user_id = Uuid::new_v4();
    let cache = AttachmentCache::new(
        Arc::clone(&storage) as Arc<dyn StateStorage>,
        "http://127.0.0.1:1",
        user_id,
    );

    let att_inflight = Uuid::new_v4();
    let att_after_clear = Uuid::new_v4();

    // 1. Start an in-flight put_background that is inside write_file when clear() starts.
    let cache_inflight = cache.clone();
    let put_handle = tokio::spawn(async move {
        cache_inflight
            .put_background(att_inflight, b"in-flight-bytes".to_vec())
            .await
    });

    // Wait until put_background has entered write_file (holding io_lock).
    tokio::task::spawn_blocking({
        let barrier = Arc::clone(&barrier);
        move || barrier.wait()
    })
    .await
    .expect("enter write gate");

    // 2. Start clear() on a blocking thread: it must wait for the in-flight write to finish,
    //    then wipe the entire scoped directory so no file survives.
    let cache_clear = cache.clone();
    let clear_handle = tokio::task::spawn_blocking(move || cache_clear.clear());

    // Release the in-flight write so it completes, then clear() removes its file.
    tokio::task::spawn_blocking(move || barrier.wait())
        .await
        .expect("release write gate");

    let _ = put_handle.await.expect("in-flight put task");
    clear_handle
        .await
        .expect("clear task")
        .expect("clear succeeds");

    // 3. Any subsequent put_background (or put_avatar_background) on the cleared cache
    //    must fail and leave the cleared directory completely empty.
    let post_put = cache
        .put_background(att_after_clear, b"post-logout-bytes".to_vec())
        .await;
    assert!(
        post_put.is_err(),
        "post-clear put_background must be rejected"
    );

    let remaining = storage
        .list_files(cache.scope_dir())
        .expect("list cleared cache dir");
    assert!(
        remaining.is_empty(),
        "cleared cache must not contain any files after racing/post-logout writes: {remaining:?}"
    );
}
