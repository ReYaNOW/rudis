//! Stage 4 low-bandwidth E2E regression tests:
//! - E2E #7: non-blocking background `update_call_state` (stalled HTTP never freezes Mute/Deafen/
//!   Camera or `LeaveCall`, preserves FIFO ordering, and cancels stale updates on leave).
//! - E2E #5: bounded retry with backoff and server-offset resync on transient `PUT /chunk`
//!   failures (5xx / stall timeout), plus bounded termination on persistent 5xx and fail-fast on
//!   permanent 4xx.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use rudis_core::{
    AppStateSnapshot, AuthPhase, CoreCommand, CoreRuntime, CoreRuntimeConfig, CountingUiWaker,
    HttpClient, InMemorySecretStore, InMemoryStorage, MockMediaEngine, NoopNotificationSink,
    ResumableUploadSpec, SessionTokens,
};
use rudis_proto::{
    AttachmentDto, AttachmentKind, AttachmentUploadMode, AuthResponse, AuthTokensDto, CallDto,
    CallKind, CallParticipantDto, CallParticipantState, CallStatus, ResumableUploadChunkResponse,
    ResumableUploadConflict, ResumableUploadInitRequest, ResumableUploadInitResponse,
    ResumableUploadStatus, StartCallRequest, StartCallResponse, UpdateCallStateRequest, UserDto,
    UserKind,
};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use uuid::Uuid;

fn test_tokens() -> SessionTokens {
    SessionTokens {
        access_token: "access-token".to_string(),
        refresh_token: "refresh-token".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 3600,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

async fn wait_for_snapshot(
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
            panic!("timed out waiting for snapshot condition; last={snap:?}");
        };
        let _ = tokio::time::timeout(rem, rx.changed()).await;
    }
}

#[tokio::test]
async fn e2e_7_stalled_update_call_state_never_blocks_controls_or_leave() {
    let user = UserDto {
        id: Uuid::new_v4(),
        username: Some("alice".to_string()),
        display_name: "Alice".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        avatar_hash: None,
        last_seen_at: None,
        created_at: Utc::now(),
        disabled_at: None,
    };
    let peer_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();

    let state_arrived = Arc::new(Notify::new());
    let state_release = Arc::new(Notify::new());
    let leave_called = Arc::new(AtomicBool::new(false));
    let leave_notify = Arc::new(Notify::new());

    let user_login = user.clone();
    let me_id = user.id;
    let state_arrived_srv = Arc::clone(&state_arrived);
    let state_release_srv = Arc::clone(&state_release);
    let leave_called_srv = Arc::clone(&leave_called);
    let leave_notify_srv = Arc::clone(&leave_notify);

    let app = Router::new()
        .route(
            "/api/v1/auth/login",
            post(move || {
                let u = user_login.clone();
                async move {
                    Json(AuthResponse {
                        user: u,
                        tokens: AuthTokensDto {
                            access_token: "access-token".to_string(),
                            refresh_token: "refresh-token".to_string(),
                            expires_in_secs: 3600,
                            session_id: Uuid::new_v4(),
                        },
                    })
                }
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<UserDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(
                move |Path(cid): Path<Uuid>, Json(req): Json<StartCallRequest>| async move {
                    let call = CallDto {
                        id: call_id,
                        chat_id: cid,
                        kind: CallKind::Dm,
                        status: CallStatus::Ringing,
                        livekit_room: format!("room-{call_id}"),
                        started_by: me_id,
                        started_at: Utc::now(),
                        activated_at: None,
                        ended_at: None,
                        end_reason: None,
                        participants: vec![
                            CallParticipantDto {
                                user_id: me_id,
                                state: CallParticipantState::Joined,
                                muted: false,
                                deafened: false,
                                camera_on: req.with_video,
                                joined_at: Some(Utc::now()),
                            },
                            CallParticipantDto {
                                user_id: peer_id,
                                state: CallParticipantState::Ringing,
                                muted: false,
                                deafened: false,
                                camera_on: false,
                                joined_at: None,
                            },
                        ],
                    };
                    Json(StartCallResponse {
                        call,
                        livekit_url: "wss://livekit.loopback.test".to_string(),
                        token: format!("lk-token-{call_id}"),
                        expires_in_secs: 300,
                    })
                },
            ),
        )
        .route(
            "/api/v1/calls/{call_id}/state",
            post(move |Json(_req): Json<UpdateCallStateRequest>| {
                let arrived = Arc::clone(&state_arrived_srv);
                let release = Arc::clone(&state_release_srv);
                async move {
                    arrived.notify_one();
                    release.notified().await;
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .route(
            "/api/v1/calls/{call_id}/leave",
            post(move || {
                let called = Arc::clone(&leave_called_srv);
                let notify = Arc::clone(&leave_notify_srv);
                async move {
                    called.store(true, Ordering::SeqCst);
                    notify.notify_one();
                    StatusCode::NO_CONTENT
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media.clone(),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    runtime.send_command(CoreCommand::Login {
        server_url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    runtime.send_command(CoreCommand::StartCall {
        chat_id,
        with_video: false,
    });
    wait_for_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.active_call.as_ref().is_some_and(|c| c.call_id == call_id)
    })
    .await;

    // Trigger first update_call_state and confirm it is stalled in-flight on the server.
    runtime.send_command(CoreCommand::SetMuted(true));
    tokio::time::timeout(Duration::from_secs(2), state_arrived.notified())
        .await
        .expect("first update_call_state must reach server in background");

    // While /state is still blocked, Deafen + Camera must apply immediately without waiting.
    let controls_started = Instant::now();
    runtime.send_command(CoreCommand::SetDeafened(true));
    runtime.send_command(CoreCommand::SetCameraEnabled(true));
    wait_for_snapshot(&runtime, Duration::from_secs(1), |s| {
        s.active_call
            .as_ref()
            .is_some_and(|c| c.muted && c.deafened && c.camera_on)
    })
    .await;
    assert!(
        controls_started.elapsed() < Duration::from_secs(1),
        "mute/deafen/camera must not block on stalled update_call_state"
    );
    let m = media.snapshot();
    assert!(m.muted && m.deafened && m.camera_enabled);

    // LeaveCall must also succeed immediately while /state is still stalled.
    let leave_started = Instant::now();
    runtime.send_command(CoreCommand::LeaveCall);
    wait_for_snapshot(&runtime, Duration::from_secs(2), |s| {
        s.active_call.is_none()
    })
    .await;
    assert!(
        leave_started.elapsed() < Duration::from_secs(2),
        "LeaveCall must not block on stalled update_call_state"
    );
    if !leave_called.load(Ordering::SeqCst) {
        tokio::time::timeout(Duration::from_secs(2), leave_notify.notified())
            .await
            .expect("POST /calls/{id}/leave must be sent");
    }
    assert!(media.snapshot().leave_count >= 1);

    state_release.notify_waiters();
    drop(runtime);
    server_task.abort();
}

#[tokio::test]
async fn e2e_7_rapid_call_state_toggles_preserve_fifo_order() {
    let user = UserDto {
        id: Uuid::new_v4(),
        username: Some("alice".to_string()),
        display_name: "Alice".to_string(),
        kind: UserKind::Registered,
        is_admin: false,
        avatar_hash: None,
        last_seen_at: None,
        created_at: Utc::now(),
        disabled_at: None,
    };
    let peer_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();

    let first_arrived = Arc::new(Notify::new());
    let first_release = Arc::new(Notify::new());
    let first_held = Arc::new(AtomicBool::new(false));
    let updates: Arc<Mutex<Vec<(Uuid, UpdateCallStateRequest)>>> = Arc::new(Mutex::new(Vec::new()));
    let update_notify = Arc::new(Notify::new());

    let user_login = user.clone();
    let me_id = user.id;
    let first_arrived_srv = Arc::clone(&first_arrived);
    let first_release_srv = Arc::clone(&first_release);
    let first_held_srv = Arc::clone(&first_held);
    let updates_srv = Arc::clone(&updates);
    let update_notify_srv = Arc::clone(&update_notify);

    let app = Router::new()
        .route(
            "/api/v1/auth/login",
            post(move || {
                let u = user_login.clone();
                async move {
                    Json(AuthResponse {
                        user: u,
                        tokens: AuthTokensDto {
                            access_token: "access-token".to_string(),
                            refresh_token: "refresh-token".to_string(),
                            expires_in_secs: 3600,
                            session_id: Uuid::new_v4(),
                        },
                    })
                }
            }),
        )
        .route(
            "/api/v1/users",
            get(|| async { Json(Vec::<UserDto>::new()) }),
        )
        .route(
            "/api/v1/chats",
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(
                move |Path(cid): Path<Uuid>, Json(req): Json<StartCallRequest>| async move {
                    let call = CallDto {
                        id: call_id,
                        chat_id: cid,
                        kind: CallKind::Dm,
                        status: CallStatus::Ringing,
                        livekit_room: format!("room-{call_id}"),
                        started_by: me_id,
                        started_at: Utc::now(),
                        activated_at: None,
                        ended_at: None,
                        end_reason: None,
                        participants: vec![
                            CallParticipantDto {
                                user_id: me_id,
                                state: CallParticipantState::Joined,
                                muted: false,
                                deafened: false,
                                camera_on: req.with_video,
                                joined_at: Some(Utc::now()),
                            },
                            CallParticipantDto {
                                user_id: peer_id,
                                state: CallParticipantState::Ringing,
                                muted: false,
                                deafened: false,
                                camera_on: false,
                                joined_at: None,
                            },
                        ],
                    };
                    Json(StartCallResponse {
                        call,
                        livekit_url: "wss://livekit.loopback.test".to_string(),
                        token: format!("lk-token-{call_id}"),
                        expires_in_secs: 300,
                    })
                },
            ),
        )
        .route(
            "/api/v1/calls/{call_id}/state",
            post(
                move |Path(cid): Path<Uuid>, Json(req): Json<UpdateCallStateRequest>| {
                    let arrived = Arc::clone(&first_arrived_srv);
                    let release = Arc::clone(&first_release_srv);
                    let held = Arc::clone(&first_held_srv);
                    let log = Arc::clone(&updates_srv);
                    let notify = Arc::clone(&update_notify_srv);
                    async move {
                        if !held.swap(true, Ordering::SeqCst) {
                            arrived.notify_one();
                            release.notified().await;
                        }
                        log.lock().unwrap().push((cid, req));
                        notify.notify_waiters();
                        StatusCode::NO_CONTENT
                    }
                },
            ),
        )
        .route(
            "/api/v1/calls/{call_id}/leave",
            post(|| async { StatusCode::NO_CONTENT }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let media = Arc::new(MockMediaEngine::new());
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        media,
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig::default(),
    )
    .expect("spawn CoreRuntime");

    runtime.send_command(CoreCommand::Login {
        server_url,
        username: "alice".to_string(),
        password: "secret".to_string(),
    });
    wait_for_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.auth_phase == AuthPhase::Authenticated
    })
    .await;

    runtime.send_command(CoreCommand::StartCall {
        chat_id,
        with_video: false,
    });
    wait_for_snapshot(&runtime, Duration::from_secs(3), |s| {
        s.active_call.as_ref().is_some_and(|c| c.call_id == call_id)
    })
    .await;

    runtime.send_command(CoreCommand::SetMuted(true));
    tokio::time::timeout(Duration::from_secs(2), first_arrived.notified())
        .await
        .expect("first toggle must reach server");
    runtime.send_command(CoreCommand::SetMuted(false));
    wait_for_snapshot(&runtime, Duration::from_secs(1), |s| {
        s.active_call.as_ref().is_some_and(|c| !c.muted)
    })
    .await;

    first_release.notify_one();

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if updates.lock().unwrap().len() >= 2 {
            break;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            panic!("timed out waiting for 2 ordered state updates");
        };
        let _ = tokio::time::timeout(rem, update_notify.notified()).await;
    }

    let recorded = updates.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].0, call_id);
    assert_eq!(recorded[0].1.muted, Some(true));
    assert_eq!(recorded[1].0, call_id);
    assert_eq!(recorded[1].1.muted, Some(false));

    drop(runtime);
    server_task.abort();
}

#[tokio::test]
async fn e2e_5_resumable_upload_retries_transient_chunk_drop_and_resumes_from_server_offset() {
    #[derive(Default)]
    struct UploadState {
        buf: Vec<u8>,
        init_calls: usize,
        chunk_offsets: Vec<usize>,
        stalled_once: bool,
        committed_then_502_once: bool,
    }

    let state = Arc::new(tokio::sync::Mutex::new(UploadState::default()));
    let upload_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let att_id = Uuid::new_v4();

    let st_init = Arc::clone(&state);
    let st_chunk = Arc::clone(&state);
    let st_complete = Arc::clone(&state);

    let app = Router::new()
        .route(
            "/api/v1/chats/{chat_id}/uploads/init",
            post(move |Json(_req): Json<ResumableUploadInitRequest>| {
                let st = Arc::clone(&st_init);
                async move {
                    let mut guard = st.lock().await;
                    guard.init_calls += 1;
                    Json(ResumableUploadInitResponse {
                        upload_id,
                        chunk_size: 16,
                        received_bytes: guard.buf.len() as i64,
                        status: ResumableUploadStatus::Uploading,
                        attachment: None,
                    })
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v1/uploads/{id}/chunk",
            put(
                move |Path(id): Path<Uuid>, Query(q): Query<HashMap<String, u64>>, body: Bytes| {
                    let st = Arc::clone(&st_chunk);
                    async move {
                        let offset = *q.get("offset").unwrap_or(&0) as usize;
                        {
                            let mut guard = st.lock().await;
                            guard.chunk_offsets.push(offset);
                            // Chunk 2 (offset=16): stall once to trigger client stall timeout.
                            if offset == 16 && !guard.stalled_once {
                                guard.stalled_once = true;
                                drop(guard);
                                tokio::time::sleep(Duration::from_millis(400)).await;
                                return (StatusCode::GATEWAY_TIMEOUT, "stalled").into_response();
                            }
                            if offset != guard.buf.len() {
                                return (
                                    StatusCode::CONFLICT,
                                    Json(ResumableUploadConflict {
                                        received_bytes: guard.buf.len() as i64,
                                    }),
                                )
                                    .into_response();
                            }
                            guard.buf.extend_from_slice(&body);
                            // Chunk 3 (offset=32): server commits bytes 32..48, then proxy returns
                            // 502 so client must resync via init and skip directly to offset=48.
                            if offset == 32 && !guard.committed_then_502_once {
                                guard.committed_then_502_once = true;
                                return (StatusCode::BAD_GATEWAY, "response lost after commit")
                                    .into_response();
                            }
                            Json(ResumableUploadChunkResponse {
                                upload_id: id,
                                received_bytes: guard.buf.len() as i64,
                                total_bytes: 64,
                            })
                            .into_response()
                        }
                    }
                },
            ),
        )
        .route(
            "/api/v1/uploads/{id}/complete",
            post(move || {
                let st = Arc::clone(&st_complete);
                async move {
                    let guard = st.lock().await;
                    let sha = sha256_hex(&guard.buf);
                    Json(AttachmentDto {
                        id: att_id,
                        chat_id,
                        uploader_id: Uuid::new_v4(),
                        kind: AttachmentKind::File,
                        original_filename: "sample.bin".to_string(),
                        mime_type: "application/octet-stream".to_string(),
                        size_bytes: guard.buf.len() as i64,
                        width: None,
                        height: None,
                        thumbhash: None,
                        sha256: Some(sha),
                        source_gif_key: None,
                        created_at: Utc::now(),
                    })
                }
            }),
        )
        .route(
            "/api/v1/uploads/{id}",
            delete(|| async { StatusCode::NO_CONTENT }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = HttpClient::new(&server_url)
        .expect("create HttpClient")
        .with_stall_timeout(Duration::from_millis(120));
    client.set_tokens(Some(test_tokens())).await;

    let payload: Vec<u8> = (0u8..64).collect();
    let sha = sha256_hex(&payload);
    let spec = ResumableUploadSpec {
        chat_id,
        client_upload_id: Uuid::new_v4(),
        mode: AttachmentUploadMode::File,
        filename: "sample.bin",
        mime_type: "application/octet-stream",
        sha256_expected: Some(&sha),
        chunk_size: 16,
    };

    let dto = client
        .upload_attachment_resumable(&spec, &payload, |_, _| {})
        .await
        .expect("upload must recover from stall timeout and post-commit 502");

    assert_eq!(dto.id, att_id);
    assert_eq!(dto.size_bytes, 64);
    assert_eq!(dto.sha256.as_deref(), Some(sha.as_str()));

    let guard = state.lock().await;
    assert_eq!(guard.buf, payload);
    assert!(
        guard.init_calls >= 3,
        "expected initial init + 2 resync inits, got {}",
        guard.init_calls
    );
    // Offset 32 was committed before 502, so after init resync client must jump straight to 48
    // without re-uploading offset 32.
    assert_eq!(
        guard.chunk_offsets.iter().filter(|&&o| o == 32).count(),
        1,
        "offset 32 must not be re-uploaded after server confirmed received_bytes=48: {:?}",
        guard.chunk_offsets
    );
    assert_eq!(guard.chunk_offsets.last().copied(), Some(48));

    server_task.abort();
}

#[tokio::test]
async fn e2e_5_resumable_upload_bounds_persistent_5xx_and_fails_fast_on_4xx() {
    let persistent_503_attempts = Arc::new(AtomicUsize::new(0));
    let permanent_400_attempts = Arc::new(AtomicUsize::new(0));
    let abort_calls = Arc::new(AtomicUsize::new(0));

    let upload_503_id = Uuid::new_v4();
    let upload_400_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();

    let p503 = Arc::clone(&persistent_503_attempts);
    let p400 = Arc::clone(&permanent_400_attempts);
    let aborts = Arc::clone(&abort_calls);

    let app = Router::new()
        .route(
            "/api/v1/chats/{chat_id}/uploads/init",
            post(
                move |Json(req): Json<ResumableUploadInitRequest>| async move {
                    let upload_id = if req.filename == "bad.bin" {
                        upload_400_id
                    } else {
                        upload_503_id
                    };
                    Json(ResumableUploadInitResponse {
                        upload_id,
                        chunk_size: 16,
                        received_bytes: 0,
                        status: ResumableUploadStatus::Uploading,
                        attachment: None,
                    })
                },
            ),
        )
        .route(
            "/api/v1/uploads/{id}/chunk",
            put(move |Path(id): Path<Uuid>| {
                let p503 = Arc::clone(&p503);
                let p400 = Arc::clone(&p400);
                async move {
                    if id == upload_400_id {
                        p400.fetch_add(1, Ordering::SeqCst);
                        return (StatusCode::BAD_REQUEST, "invalid chunk").into_response();
                    }
                    p503.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::SERVICE_UNAVAILABLE, "still down").into_response()
                }
            }),
        )
        .route(
            "/api/v1/uploads/{id}",
            delete(move || {
                let aborts = Arc::clone(&aborts);
                async move {
                    aborts.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = HttpClient::new(&server_url).expect("create HttpClient");
    client.set_tokens(Some(test_tokens())).await;
    let payload: Vec<u8> = (0u8..32).collect();

    // 1. Permanent 400 fails immediately with 0 retries and aborts upload on server.
    let spec_400 = ResumableUploadSpec {
        chat_id,
        client_upload_id: Uuid::new_v4(),
        mode: AttachmentUploadMode::File,
        filename: "bad.bin",
        mime_type: "application/octet-stream",
        sha256_expected: None,
        chunk_size: 16,
    };
    let err_400 = client
        .upload_attachment_resumable(&spec_400, &payload, |_, _| {})
        .await
        .expect_err("400 must fail immediately");
    assert_eq!(err_400.status(), Some(400));
    assert_eq!(permanent_400_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(abort_calls.load(Ordering::SeqCst), 1);

    // 2. Persistent 503 retries bounded number of times (1 initial + 3 retries = 4) and returns 503.
    let spec_503 = ResumableUploadSpec {
        chat_id,
        client_upload_id: Uuid::new_v4(),
        mode: AttachmentUploadMode::File,
        filename: "down.bin",
        mime_type: "application/octet-stream",
        sha256_expected: None,
        chunk_size: 16,
    };
    let err_503 = client
        .upload_attachment_resumable(&spec_503, &payload, |_, _| {})
        .await
        .expect_err("persistent 503 must terminate with error");
    assert_eq!(err_503.status(), Some(503));
    assert_eq!(persistent_503_attempts.load(Ordering::SeqCst), 4);

    server_task.abort();
}
