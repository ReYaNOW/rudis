//! Regression tests for decoded GIF LRU degradation, cache recovery, WS reconnect
//! retry state reset, and non-blocking `CoreCommand::RequestImagePreview` execution.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AppState, AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand,
    CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore, InMemoryStorage,
    MAX_DECODED_IMAGE_BYTES, MAX_DECODED_IMAGE_COUNT, MockMediaEngine, NoopNotificationSink,
    WsConnectionState, WsSyncEvent,
};
use rudis_media::{DecodedFrame, DecodedRgba};
use rudis_proto::{
    ApiError, AuthResponse, AuthTokensDto, ChatDto, ChatKind, ChatMemberDto, ChatMemberRole,
    ChatSyncSummary, ClientWsFrame, ErrorCode, MessagesPageResponse, ServerWsFrame, UserDto,
    UserKind, UserSummaryDto, WsTicketResponse,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

/// Fast encoder for a valid multi-frame GIF89a with distinct frames.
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

fn make_synthetic_animated(frame_bytes: usize, frame_count: usize, marker: u8) -> Arc<DecodedRgba> {
    let mut first = vec![marker; 16];
    first[3] = 255;
    let frames = (0..frame_count)
        .map(|i| DecodedFrame {
            rgba: vec![marker.wrapping_add(i as u8); frame_bytes],
            delay_ms: 80,
        })
        .collect();
    Arc::new(DecodedRgba {
        w: 2,
        h: 2,
        has_alpha: false,
        rgba: first,
        frames,
    })
}

#[test]
fn decoded_image_lru_degrades_animated_gif_to_first_frame_before_full_eviction() {
    let mut state = AppState::new();
    let frame_bytes = MAX_DECODED_IMAGE_BYTES / 3;
    let gif_a = Uuid::new_v4();
    let gif_b = Uuid::new_v4();
    let gif_c = Uuid::new_v4();

    // Each GIF uses ~2/3 of MAX_DECODED_IMAGE_BYTES animated, but only 16 bytes static.
    state.cache_decoded_image(gif_a, make_synthetic_animated(frame_bytes, 2, 0xAA));
    state.cache_decoded_image(gif_b, make_synthetic_animated(frame_bytes, 2, 0xBB));

    // gif_a must be degraded to its crisp static first frame instead of vanishing to None.
    let degraded_a = state
        .get_decoded_image(gif_a)
        .expect("oldest animated GIF should degrade to frame 0 instead of returning None");
    assert!(
        !degraded_a.is_animated(),
        "degraded GIF must have animation frames stripped to save memory"
    );
    assert_eq!(
        degraded_a.rgba[0], 0xAA,
        "degraded GIF must preserve its crisp first-frame pixels"
    );

    // Inserting gif_c degrades gif_b while keeping gif_a's crisp first frame too.
    state.cache_decoded_image(gif_c, make_synthetic_animated(frame_bytes, 2, 0xCC));
    assert!(state.get_decoded_image(gif_a).is_some());
    assert!(state.get_decoded_image(gif_b).is_some());
    assert!(state.get_decoded_image(gif_c).is_some());
    assert!(
        state
            .get_decoded_image(gif_c)
            .is_some_and(|img| img.is_animated()),
        "newest GIF must stay animated"
    );

    // When count exceeds MAX_DECODED_IMAGE_COUNT, oldest entries are still evicted cleanly.
    for _ in 0..(MAX_DECODED_IMAGE_COUNT + 4) {
        state.cache_decoded_image(
            Uuid::new_v4(),
            Arc::new(DecodedRgba {
                w: 1,
                h: 1,
                has_alpha: false,
                rgba: vec![1, 2, 3, 255],
                frames: Vec::new(),
            }),
        );
    }
    assert_eq!(state.decoded_image_count(), MAX_DECODED_IMAGE_COUNT);
}

#[test]
fn ws_reconnect_clears_failed_attachment_states_in_store() {
    let mut state = AppState::new();
    let failed_id = Uuid::new_v4();
    let ready_id = Uuid::new_v4();
    let loading_id = Uuid::new_v4();

    state.attachment_states.insert(
        failed_id,
        AttachmentLoadState::Failed("transient timeout".to_string()),
    );
    state.attachment_states.insert(
        ready_id,
        AttachmentLoadState::Ready {
            local_path: Some("att/ready".to_string()),
        },
    );
    state.attachment_states.insert(
        loading_id,
        AttachmentLoadState::Loading { progress_pct: None },
    );

    state.apply_ws_sync_event(WsSyncEvent::StateChanged(WsConnectionState::Reconnecting));
    assert!(matches!(
        state.attachment_states.get(&failed_id),
        Some(AttachmentLoadState::Failed(_))
    ));

    state.apply_ws_sync_event(WsSyncEvent::StateChanged(WsConnectionState::Connected));
    assert!(
        !state.attachment_states.contains_key(&failed_id),
        "Failed attachment state must be cleared when WS reconnects"
    );
    assert!(matches!(
        state.attachment_states.get(&ready_id),
        Some(AttachmentLoadState::Ready { .. })
    ));
    assert!(matches!(
        state.attachment_states.get(&loading_id),
        Some(AttachmentLoadState::Loading { .. })
    ));
}

// ---------------------------------------------------------------------------
// Loopback CoreRuntime harness for non-blocking RequestImagePreview & DownloadAttachment
// ---------------------------------------------------------------------------

struct PreviewMockServer {
    me: UserDto,
    peer: UserDto,
    session_id: Uuid,
    chat: ChatDto,
    slow_id: Uuid,
    fast_id: Uuid,
    gif_bytes: Vec<u8>,
    slow_started: Arc<Notify>,
    slow_release: Arc<Notify>,
    download_hits: AtomicUsize,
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

async fn handle_login(State(st): State<Arc<PreviewMockServer>>) -> impl IntoResponse {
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
    State(st): State<Arc<PreviewMockServer>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| drive_ws(socket, st))
}

async fn drive_ws(mut socket: WebSocket, st: Arc<PreviewMockServer>) {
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
}

async fn handle_users(State(st): State<Arc<PreviewMockServer>>) -> impl IntoResponse {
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

async fn handle_chats(State(st): State<Arc<PreviewMockServer>>) -> impl IntoResponse {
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

async fn handle_download_attachment(
    Path(id): Path<Uuid>,
    State(st): State<Arc<PreviewMockServer>>,
) -> impl IntoResponse {
    st.download_hits.fetch_add(1, Ordering::SeqCst);
    if id == st.slow_id {
        st.slow_started.notify_waiters();
        st.slow_release.notified().await;
    }
    (StatusCode::OK, st.gif_bytes.clone())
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

async fn spawn_preview_harness() -> (CoreRuntime, Arc<PreviewMockServer>) {
    let me = make_user(Uuid::new_v4(), "alice", "Alice");
    let peer = make_user(Uuid::new_v4(), "bob", "Bob");
    let chat = make_dm_chat(Uuid::new_v4(), &me, &peer);
    let slow_id = Uuid::new_v4();
    let fast_id = Uuid::new_v4();
    let state = Arc::new(PreviewMockServer {
        me,
        peer,
        session_id: Uuid::new_v4(),
        chat,
        slow_id,
        fast_id,
        gif_bytes: encode_minimal_animated_gif(4, 4, 2),
        slow_started: Arc::new(Notify::new()),
        slow_release: Arc::new(Notify::new()),
        download_hits: AtomicUsize::new(0),
    });

    let app = Router::new()
        .route("/api/v1/auth/login", post(handle_login))
        .route("/api/v1/auth/refresh", post(handle_refresh))
        .route("/api/v1/ws-ticket", post(handle_ws_ticket))
        .route("/api/v1/ws", get(handle_ws))
        .route("/api/v1/users", get(handle_users))
        .route("/api/v1/chats", get(handle_chats))
        .route("/api/v1/chats/{chat_id}/messages", get(handle_messages))
        .route("/api/v1/attachments/{id}", get(handle_download_attachment))
        .with_state(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let server_url = format!("http://{addr}");

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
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

    (runtime, state)
}

#[tokio::test]
async fn request_image_preview_is_non_blocking_when_one_http_hangs() {
    struct ReleaseGuard(Arc<Notify>);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            self.0.notify_waiters();
        }
    }

    let (runtime, server) = spawn_preview_harness().await;
    let _guard = ReleaseGuard(Arc::clone(&server.slow_release));

    // Start a hung preview request first.
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: server.slow_id,
        user_initiated: false,
    });
    tokio::time::timeout(Duration::from_secs(2), server.slow_started.notified())
        .await
        .expect("slow attachment HTTP request should reach mock server");

    // While slow_id is still blocked, a second GIF preview and an unrelated CoreCommand
    // must complete promptly without waiting on slow_id.
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: server.fast_id,
        user_initiated: false,
    });
    runtime.send_command(CoreCommand::SelectChat {
        chat_id: Some(server.chat.id),
    });

    wait_until(Duration::from_secs(2), || {
        let snap = runtime.snapshot();
        snap.selected_chat_id == Some(server.chat.id)
            && snap
                .decoded_images
                .get(&server.fast_id)
                .is_some_and(|img| img.is_animated())
    })
    .await;

    // Release slow_id and verify it completes too.
    server.slow_release.notify_waiters();
    wait_until(Duration::from_secs(2), || {
        runtime
            .snapshot()
            .decoded_images
            .get(&server.slow_id)
            .is_some_and(|img| img.is_animated())
    })
    .await;
}

#[tokio::test]
async fn download_attachment_followed_by_request_image_preview_decodes_from_disk_cache() {
    let (runtime, server) = spawn_preview_harness().await;
    let att_id = server.fast_id;

    // DownloadAttachment sets Ready without populating decoded_images.
    runtime.send_command(CoreCommand::DownloadAttachment {
        attachment_id: att_id,
        save_path: Some("downloads/clip.gif".to_string()),
    });
    wait_until(Duration::from_secs(2), || {
        matches!(
            runtime.snapshot().attachment_states.get(&att_id),
            Some(AttachmentLoadState::Ready { .. })
        )
    })
    .await;
    assert!(!runtime.snapshot().decoded_images.contains_key(&att_id));
    let hits_after_download = server.download_hits.load(Ordering::SeqCst);

    // Subsequent RequestImagePreview decodes from cached disk bytes (no extra network GET).
    runtime.send_command(CoreCommand::RequestImagePreview {
        attachment_id: att_id,
        user_initiated: false,
    });
    wait_until(Duration::from_secs(2), || {
        runtime
            .snapshot()
            .decoded_images
            .get(&att_id)
            .is_some_and(|img| img.is_animated())
    })
    .await;
    assert_eq!(
        server.download_hits.load(Ordering::SeqCst),
        hits_after_download,
        "RequestImagePreview after DownloadAttachment should decode from local AttachmentCache"
    );
}
