//! End-to-end acceptance tests exercising real `rudis-core` (`CoreRuntime`) against
//! a real `rudis-server` + Postgres database + `WsHub` + mock `LiveKitClient`.
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test e2e_core_server -- --ignored --test-threads=4`

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode as AxumStatusCode};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use futures_util::future::BoxFuture;
use reqwest::{Client, StatusCode};
use rudis_core::diagnostics::{
    build_pending_crash_marker, encode_pending_crash_marker, normalize_diagnostic_server_url,
    pending_crash_storage_path, telemetry_queue_storage_path,
};
use rudis_core::{
    AppStateSnapshot, AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand,
    CorePreparedUpdate, CoreRuntime, CoreRuntimeConfig, CoreStagedArtifactKind, CoreUpdateError,
    CoreUpdateTargetAccess, CountingUiWaker, DiagnosticReportStatus, InMemorySecretStore,
    InMemoryStorage, MediaEvent, MockMediaEngine, NoopNotificationSink, SESSION_SECRET_KEY,
    ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenShareConfig,
    ScreenSourceKind, SecretStore, StateStorage, StorageError, StoredFileEntry, StoredSession,
    UpdateInstaller, UpdateUiState, WsConnectionState, current_target_platform,
};
use rudis_media::{ImageFormat, decode_image_premul, detect_image_format};
use rudis_proto::{
    AdminDiagnosticReportDetailDto, AdminDiagnosticReportsResponse, AdminTelemetryEventsResponse,
    ApiError, AppVersion, AttachmentUploadMode, AuthResponse, AuthTokensDto, CallStatus, ChatKind,
    CreateInviteRequest, DiagnosticReportKind, ErrorCode, LoginRequest, RefreshRequest,
    UpdateManifestDto, UpdateTargetDto, UserKind,
};
use rudis_server::auth::hash_password;
use rudis_server::config::{LiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Mock LiveKit client & test server harness
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RecordingLiveKit {
    removed: Mutex<Vec<(String, String)>>,
    deleted: Mutex<Vec<String>>,
}

impl LiveKitClient for RecordingLiveKit {
    fn is_healthy(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }

    fn remove_participant<'a>(
        &'a self,
        room: &'a str,
        identity: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.removed
            .lock()
            .expect("lock")
            .push((room.to_owned(), identity.to_owned()));
        Box::pin(async { Ok(()) })
    }

    fn delete_room<'a>(&'a self, room: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.deleted.lock().expect("lock").push(room.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn list_participants<'a>(
        &'a self,
        _room: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct E2eServer {
    addr: SocketAddr,
    base_url: String,
    static_invite: String,
    storage_dir: PathBuf,
    fail_telemetry: Arc<AtomicBool>,
}

impl Drop for E2eServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
    }
}

impl E2eServer {
    async fn start(pool: PgPool) -> Self {
        Self::start_with_releases(pool, None).await
    }

    async fn start_with_releases(pool: PgPool, releases_dir: Option<PathBuf>) -> Self {
        init_crypto_provider();
        let storage_dir = std::env::temp_dir().join(format!("rudis-e2e-server-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x4Du8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.releases_dir = releases_dir;
        cfg.livekit_public_url = "wss://livekit.e2e.local".to_owned();
        cfg.livekit_api_key = "e2e-lk-key".to_owned();
        cfg.livekit_api_secret = "e2e-lk-secret-32-bytes-minimum!!".to_owned();

        let livekit = Arc::new(RecordingLiveKit::default());
        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), WsHubConfig::default()));
        let state =
            AppState::with_ws_hub(pool.clone(), cfg, livekit, ws_hub).expect("build AppState");
        bootstrap_db(&pool, &state.keys)
            .await
            .expect("bootstrap_db");

        let row = sqlx::query(
            "SELECT static_invite_code_encrypted, static_invite_nonce \
             FROM server_settings WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .expect("load static invite");
        let ct: Vec<u8> = row.try_get("static_invite_code_encrypted").expect("ct");
        let nonce: Vec<u8> = row.try_get("static_invite_nonce").expect("nonce");
        let static_invite = state
            .keys
            .decrypt_invite(&ct, &nonce)
            .expect("decrypt static invite");

        let fail_telemetry = Arc::new(AtomicBool::new(false));
        let fail_flag = Arc::clone(&fail_telemetry);
        let app = build_router(state).layer(middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                let fail_flag = Arc::clone(&fail_flag);
                async move {
                    if fail_flag.load(Ordering::SeqCst)
                        && req.method() == Method::POST
                        && req.uri().path() == "/api/v1/telemetry"
                    {
                        return AxumStatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    next.run(req).await
                }
            },
        ));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind e2e server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        Self {
            addr,
            base_url: format!("http://{addr}"),
            static_invite,
            storage_dir,
            fail_telemetry,
        }
    }
}

async fn seed_admin(pool: &PgPool, username: &str, password: &str) -> Uuid {
    let id = Uuid::new_v4();
    let hash = hash_password(password.to_owned())
        .await
        .expect("hash admin password");
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
         VALUES ($1, $2, $3, $4, 'registered', TRUE)",
    )
    .bind(id)
    .bind(username)
    .bind("Server Admin")
    .bind(hash)
    .execute(pool)
    .await
    .expect("insert admin user");
    id
}

// ---------------------------------------------------------------------------
// Controllable TCP proxy for deterministic WS disconnect / reconnect testing
// ---------------------------------------------------------------------------

struct ControllableProxy {
    base_url: String,
    online: Arc<AtomicBool>,
    drop_connections: Arc<Notify>,
}

impl ControllableProxy {
    async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind tcp proxy");
        let addr = listener.local_addr().expect("proxy local addr");
        let online = Arc::new(AtomicBool::new(true));
        let drop_connections = Arc::new(Notify::new());

        let accept_online = Arc::clone(&online);
        let accept_drop = Arc::clone(&drop_connections);
        tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    break;
                };
                if !accept_online.load(Ordering::SeqCst) {
                    drop(inbound);
                    continue;
                }
                let drop_signal = Arc::clone(&accept_drop);
                tokio::spawn(async move {
                    let Ok(mut outbound) = TcpStream::connect(upstream).await else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                        _ = drop_signal.notified() => {}
                    }
                });
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            online,
            drop_connections,
        }
    }

    fn cut_network(&self) {
        self.online.store(false, Ordering::SeqCst);
        self.drop_connections.notify_waiters();
    }

    fn restore_network(&self) {
        self.online.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// CoreRuntime test client wrapper
// ---------------------------------------------------------------------------

struct TestClient {
    runtime: CoreRuntime,
    snapshots: watch::Receiver<Arc<AppStateSnapshot>>,
    storage: Arc<dyn StateStorage>,
    secrets: Arc<InMemorySecretStore>,
    media: Arc<MockMediaEngine>,
    waker: Arc<CountingUiWaker>,
}

impl TestClient {
    fn spawn(label: &str) -> Self {
        let config = CoreRuntimeConfig {
            call_fsm: CallFsmConfig::default(),
            ws_backoff: BackoffPolicy {
                base_ms: 40,
                max_ms: 150,
                jitter_ratio: 0.1,
            },
            device_label: label.to_owned(),
            ..CoreRuntimeConfig::default()
        };
        Self::spawn_with(Arc::new(InMemoryStorage::new()), config)
    }

    fn spawn_with(storage: Arc<dyn StateStorage>, config: CoreRuntimeConfig) -> Self {
        let secrets = Arc::new(InMemorySecretStore::new());
        let media = Arc::new(MockMediaEngine::new());
        let notifications = Arc::new(NoopNotificationSink);
        let waker = Arc::new(CountingUiWaker::new());
        let runtime = CoreRuntime::with_config(
            Arc::clone(&storage),
            secrets.clone(),
            media.clone(),
            notifications,
            waker.clone(),
            config,
        )
        .expect("spawn CoreRuntime");
        let snapshots = runtime.subscribe_snapshots();
        Self {
            runtime,
            snapshots,
            storage,
            secrets,
            media,
            waker,
        }
    }

    fn send(&self, cmd: CoreCommand) {
        assert!(self.runtime.send_command(cmd), "CoreRuntime channel closed");
    }

    async fn wait_for<F>(&mut self, description: &str, mut predicate: F) -> AppStateSnapshot
    where
        F: FnMut(&AppStateSnapshot) -> bool,
    {
        {
            let current = (**self.snapshots.borrow()).clone();
            if predicate(&current) {
                return current;
            }
        }

        let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let latest = (**self.snapshots.borrow()).clone();
                panic!(
                    "timed out waiting for {description}; auth={:?} ws={:?} banner={:?} auth_err={:?}",
                    latest.auth_phase, latest.ws_state, latest.status_banner, latest.auth_error
                );
            }
            match tokio::time::timeout(remaining, self.snapshots.changed()).await {
                Ok(Ok(())) => {
                    let current = (**self.snapshots.borrow()).clone();
                    if predicate(&current) {
                        return current;
                    }
                }
                Ok(Err(_)) => panic!("snapshot channel closed while waiting for {description}"),
                Err(_) => {
                    let latest = (**self.snapshots.borrow()).clone();
                    panic!(
                        "timed out waiting for {description}; auth={:?} ws={:?} banner={:?} auth_err={:?}",
                        latest.auth_phase, latest.ws_state, latest.status_banner, latest.auth_error
                    );
                }
            }
        }
    }
}

/// Minimal pure-Rust valid PNG encoder (RGB or RGBA) using stored zlib blocks.
fn make_minimal_png(width: u32, height: u32, rgba: bool, pixel: [u8; 4]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn adler32(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out.extend_from_slice(&crc32(&out[4..]).to_be_bytes());
        out
    }

    let bpp = if rgba { 4usize } else { 3usize };
    let mut scanline = Vec::with_capacity(1 + (width as usize) * bpp);
    scanline.push(0u8);
    for _ in 0..width {
        scanline.extend_from_slice(&pixel[..bpp]);
    }
    let mut raw = Vec::with_capacity((height as usize) * scanline.len());
    for _ in 0..height {
        raw.extend_from_slice(&scanline);
    }

    let mut zlib = vec![0x78u8, 0x01];
    let mut offset = 0usize;
    while offset < raw.len() {
        let take = (raw.len() - offset).min(65535);
        zlib.push(u8::from(offset + take == raw.len()));
        let len = take as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + take]);
        offset += take;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, if rgba { 6 } else { 2 }, 0, 0, 0]);

    let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
    png.extend_from_slice(&chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&chunk(b"IDAT", &zlib));
    png.extend_from_slice(&chunk(b"IEND", &[]));
    png
}

// ---------------------------------------------------------------------------
// E2E Test 1: Auth, guest upgrade, DM + group, messages, WebP media, calls
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn e2e_auth_chats_messages_media_and_calls(pool: PgPool) {
    let admin_id = seed_admin(&pool, "e2e_admin", "AdminPass123!").await;
    let server = E2eServer::start(pool).await;

    // 1. Admin login, overview, and invite creation.
    let mut admin = TestClient::spawn("admin-e2e");
    admin.send(CoreCommand::Login {
        server_url: server.base_url.clone(),
        username: "e2e_admin".to_owned(),
        password: "AdminPass123!".to_owned(),
    });
    let snap = admin
        .wait_for("admin authenticated + WS connected", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && s.me
                    .as_ref()
                    .is_some_and(|u| u.id == admin_id && u.is_admin)
        })
        .await;
    assert!(snap.me.as_ref().is_some_and(|u| u.is_admin));
    assert!(
        admin
            .secrets
            .load_secret(SESSION_SECRET_KEY)
            .expect("read admin secret")
            .is_some()
    );
    assert!(admin.waker.wake_count() > 0);

    admin.send(CoreCommand::AdminLoadOverview);
    admin
        .wait_for("admin overview loaded", |s| s.admin_overview.is_some())
        .await;

    admin.send(CoreCommand::AdminCreateInvite(CreateInviteRequest {
        max_uses: Some(2),
        expires_in_hours: Some(24),
    }));
    let snap = admin
        .wait_for("admin invite created", |s| {
            s.last_created_invite_plaintext.is_some()
        })
        .await;
    let invite_code = snap
        .last_created_invite_plaintext
        .expect("invite plaintext");

    // Register Alice with the admin-created invite.
    let mut alice = TestClient::spawn("alice-e2e");
    alice.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "alice_e2e".to_owned(),
        display_name: "Alice E2E".to_owned(),
        password: "AlicePassword123!".to_owned(),
        invite_code: Some(invite_code),
    });
    let alice_snap = alice
        .wait_for("alice registered + WS connected", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && s.me.is_some()
        })
        .await;
    let alice_id = alice_snap.me.as_ref().expect("alice me").id;

    // Guest login Bob, then upgrade Bob to a registered account and verify session re-login.
    let mut bob = TestClient::spawn("bob-e2e");
    bob.send(CoreCommand::GuestLogin {
        server_url: server.base_url.clone(),
        display_name: "Bob Guest".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    let bob_guest = bob
        .wait_for("bob guest logged in", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && s.me.as_ref().is_some_and(|u| u.kind == UserKind::Guest)
        })
        .await;
    let bob_id = bob_guest.me.as_ref().expect("bob me").id;

    bob.send(CoreCommand::UpgradeGuest {
        username: "bob_upgraded".to_owned(),
        password: "BobUpgraded123!".to_owned(),
        display_name: Some("Bob Upgraded".to_owned()),
    });
    bob.wait_for("bob upgraded to registered", |s| {
        s.me.as_ref().is_some_and(|u| {
            u.id == bob_id
                && u.kind == UserKind::Registered
                && u.username.as_deref() == Some("bob_upgraded")
                && u.display_name == "Bob Upgraded"
        })
    })
    .await;

    // Verify upgraded credentials work on a fresh session after logout.
    bob.send(CoreCommand::Logout);
    bob.wait_for("bob logged out", |s| s.auth_phase == AuthPhase::LoggedOut)
        .await;
    bob.send(CoreCommand::Login {
        server_url: server.base_url.clone(),
        username: "bob_upgraded".to_owned(),
        password: "BobUpgraded123!".to_owned(),
    });
    bob.wait_for("bob re-logged in with upgraded credentials", |s| {
        s.auth_phase == AuthPhase::Authenticated
            && s.ws_state == WsConnectionState::Connected
            && s.me.as_ref().is_some_and(|u| u.id == bob_id)
    })
    .await;
    assert!(
        bob.secrets
            .load_secret(SESSION_SECRET_KEY)
            .expect("read bob secret")
            .is_some()
    );

    // 2. DM + group chat creation and member management.
    alice.send(CoreCommand::CreateDm {
        peer_user_id: bob_id,
    });
    let snap = alice
        .wait_for("alice DM created", |s| {
            s.chats.iter().any(|c| c.kind == ChatKind::Dm)
        })
        .await;
    let dm_id = snap
        .chats
        .iter()
        .find(|c| c.kind == ChatKind::Dm)
        .expect("dm chat")
        .id;

    bob.wait_for("bob sees DM", |s| s.chats.iter().any(|c| c.id == dm_id))
        .await;

    alice.send(CoreCommand::CreateGroup {
        title: "E2E Squad".to_owned(),
        member_ids: vec![bob_id],
    });
    let snap = alice
        .wait_for("alice group created", |s| {
            s.chats
                .iter()
                .any(|c| c.kind == ChatKind::Group && c.title == "E2E Squad")
        })
        .await;
    let group_id = snap
        .chats
        .iter()
        .find(|c| c.kind == ChatKind::Group && c.title == "E2E Squad")
        .expect("group chat")
        .id;

    alice.send(CoreCommand::AddMember {
        chat_id: group_id,
        user_id: admin_id,
    });
    alice
        .wait_for("group has 3 members", |s| {
            s.chats
                .iter()
                .find(|c| c.id == group_id)
                .is_some_and(|c| c.member_count == 3)
        })
        .await;
    bob.wait_for("bob sees group", |s| {
        s.chats.iter().any(|c| c.id == group_id)
    })
    .await;

    // 3. Messages: send, edit, delete, reactions add/remove, search, around_seq.
    alice.send(CoreCommand::SelectChat {
        chat_id: Some(group_id),
    });
    bob.send(CoreCommand::SelectChat {
        chat_id: Some(group_id),
    });
    alice
        .wait_for("alice selected group", |s| {
            s.selected_chat_id == Some(group_id)
        })
        .await;
    bob.wait_for("bob selected group", |s| {
        s.selected_chat_id == Some(group_id)
    })
    .await;

    let bodies = [
        "hello-1",
        "needle quantum_pineapple message",
        "to-be-edited",
        "to-be-deleted",
        "tail-message",
    ];
    for body in bodies {
        alice.send(CoreCommand::SendMessage {
            chat_id: group_id,
            body: body.to_owned(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
        });
    }

    let bob_msgs = bob
        .wait_for("bob received all 5 messages", |s| {
            bodies
                .iter()
                .all(|b| s.messages.iter().any(|m| m.body == *b))
        })
        .await;
    let needle_msg = bob_msgs
        .messages
        .iter()
        .find(|m| m.body == "needle quantum_pineapple message")
        .expect("needle msg")
        .clone();
    let edit_msg = bob_msgs
        .messages
        .iter()
        .find(|m| m.body == "to-be-edited")
        .expect("edit msg")
        .clone();
    let delete_msg = bob_msgs
        .messages
        .iter()
        .find(|m| m.body == "to-be-deleted")
        .expect("delete msg")
        .clone();

    // Edit message.
    alice.send(CoreCommand::EditMessage {
        chat_id: group_id,
        message_id: edit_msg.id,
        body: "edited-body-v2".to_owned(),
    });
    bob.wait_for("bob sees edited message", |s| {
        s.messages
            .iter()
            .find(|m| m.id == edit_msg.id)
            .is_some_and(|m| m.body == "edited-body-v2" && m.edited_at.is_some())
    })
    .await;

    // Add and remove reaction.
    alice.send(CoreCommand::ToggleReaction {
        chat_id: group_id,
        message_id: edit_msg.id,
        emoji: "🔥".to_owned(),
    });
    bob.wait_for("bob sees added reaction", |s| {
        s.messages
            .iter()
            .find(|m| m.id == edit_msg.id)
            .is_some_and(|m| {
                m.reactions
                    .iter()
                    .any(|r| r.emoji == "🔥" && r.user_ids.len() == 1)
            })
    })
    .await;
    alice
        .wait_for("alice sees own reaction before toggle off", |s| {
            s.messages
                .iter()
                .find(|m| m.id == edit_msg.id)
                .is_some_and(|m| {
                    m.reactions
                        .iter()
                        .any(|r| r.emoji == "🔥" && r.user_ids.contains(&alice_id))
                })
        })
        .await;
    alice.send(CoreCommand::ToggleReaction {
        chat_id: group_id,
        message_id: edit_msg.id,
        emoji: "🔥".to_owned(),
    });
    bob.wait_for("bob sees removed reaction", |s| {
        s.messages
            .iter()
            .find(|m| m.id == edit_msg.id)
            .is_some_and(|m| m.reactions.iter().all(|r| r.emoji != "🔥"))
    })
    .await;

    // Delete message.
    alice.send(CoreCommand::DeleteMessage {
        chat_id: group_id,
        message_id: delete_msg.id,
    });
    bob.wait_for("bob sees deleted message", |s| {
        s.messages
            .iter()
            .find(|m| m.id == delete_msg.id)
            .is_some_and(|m| m.deleted_at.is_some())
    })
    .await;

    // Search messages.
    bob.send(CoreCommand::SearchMessages {
        chat_id: group_id,
        query: "quantum_pineapple".to_owned(),
    });
    bob.wait_for("bob search finds needle", |s| {
        s.search_results.iter().any(|m| m.id == needle_msg.id)
    })
    .await;

    // Pagination around_seq.
    bob.send(CoreCommand::JumpAroundSeq {
        chat_id: group_id,
        seq: needle_msg.seq,
    });
    bob.wait_for("bob jumped around_seq", |s| {
        s.around_seq == Some(needle_msg.seq) && s.messages.iter().any(|m| m.seq == needle_msg.seq)
    })
    .await;

    // 4. Upload and download WebP attachment (server transcodes PNG -> WebP).
    let png_bytes = make_minimal_png(16, 12, false, [200, 100, 50, 255]);
    alice.send(CoreCommand::UploadAttachment {
        chat_id: group_id,
        filename: "e2e-photo.png".to_owned(),
        mime_type: "image/png".to_owned(),
        bytes: png_bytes,
        mode: AttachmentUploadMode::Image,
    });
    let upload_snap = alice
        .wait_for("alice uploaded WebP attachment", |s| {
            !s.pending_uploads.is_empty()
        })
        .await;
    let attachment = upload_snap.pending_uploads[0].clone();
    assert_eq!(attachment.mime_type, "image/webp");

    alice.send(CoreCommand::SendMessage {
        chat_id: group_id,
        body: "photo attached".to_owned(),
        reply_to_id: None,
        attachment_ids: vec![attachment.id],
    });
    bob.wait_for("bob received attachment message", |s| {
        s.messages
            .iter()
            .any(|m| m.attachments.iter().any(|a| a.id == attachment.id))
    })
    .await;

    let save_rel = "downloads/e2e-photo.webp".to_owned();
    bob.send(CoreCommand::DownloadAttachment {
        attachment_id: attachment.id,
        save_path: Some(save_rel.clone()),
    });
    bob.wait_for("bob downloaded WebP attachment", |s| {
        matches!(
            s.attachment_states.get(&attachment.id),
            Some(AttachmentLoadState::Ready { local_path: Some(p) }) if p == &save_rel
        )
    })
    .await;
    let saved_bytes = bob
        .storage
        .read_file(&save_rel)
        .expect("read downloaded file")
        .expect("downloaded file exists");
    assert!(!saved_bytes.is_empty());
    assert_eq!(detect_image_format(&saved_bytes), Some(ImageFormat::WebP));
    let decoded = decode_image_premul(&saved_bytes, 4096, 16_777_216).expect("decode saved webp");
    assert_eq!((decoded.w, decoded.h), (16, 12));

    bob.send(CoreCommand::RequestImagePreview {
        attachment_id: attachment.id,
        user_initiated: false,
    });
    let preview_snap = bob
        .wait_for("bob decoded image preview", |s| {
            s.decoded_images.contains_key(&attachment.id)
        })
        .await;
    let preview = preview_snap
        .decoded_images
        .get(&attachment.id)
        .expect("preview image");
    assert_eq!((preview.w, preview.h), (16, 12));

    // 6. Call lifecycle: start DM call, ringing on peer, accept -> active, leave -> ended.
    alice.send(CoreCommand::StartCall {
        chat_id: dm_id,
        with_video: false,
    });
    let alice_call_snap = alice
        .wait_for("alice started DM call and connected media", |s| {
            s.active_call
                .as_ref()
                .is_some_and(|c| c.chat_id == dm_id && c.connected)
        })
        .await;
    let call_id = alice_call_snap
        .active_call
        .as_ref()
        .expect("alice active call")
        .call_id;
    assert!(alice.media.snapshot().active_room.is_some());

    bob.wait_for("bob sees incoming DM call", |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|ic| ic.call_id == call_id && ic.caller_id == alice_id)
    })
    .await;

    bob.send(CoreCommand::AcceptCall {
        call_id,
        with_video: false,
    });
    bob.wait_for("bob accepted and connected call", |s| {
        s.incoming_call.is_none()
            && s.active_call.as_ref().is_some_and(|c| {
                c.call_id == call_id && c.connected && c.status == CallStatus::Active
            })
    })
    .await;
    alice
        .wait_for("alice sees call active", |s| {
            s.active_call
                .as_ref()
                .is_some_and(|c| c.call_id == call_id && c.status == CallStatus::Active)
        })
        .await;

    bob.send(CoreCommand::LeaveCall);
    bob.wait_for("bob left call", |s| s.active_call.is_none())
        .await;
    alice.send(CoreCommand::LeaveCall);
    alice
        .wait_for("alice left call and DM call ended", |s| {
            s.active_call.is_none() && !s.active_calls_by_chat.contains_key(&dm_id)
        })
        .await;
    assert!(alice.media.snapshot().leave_count >= 1);
    assert!(bob.media.snapshot().leave_count >= 1);
}

// ---------------------------------------------------------------------------
// E2E Test 2: WS reconnect sync + negative cases (non-admin, non-member, bad upload)
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn e2e_ws_reconnect_sync_and_negative_access(pool: PgPool) {
    let server = E2eServer::start(pool).await;
    let proxy = ControllableProxy::start(server.addr).await;

    let mut alice = TestClient::spawn("alice-sync");
    alice.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "alice_sync".to_owned(),
        display_name: "Alice Sync".to_owned(),
        password: "AlicePassword123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    alice
        .wait_for("alice connected", |s| {
            s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
        })
        .await;

    let mut bob = TestClient::spawn("bob-sync");
    bob.send(CoreCommand::Register {
        server_url: proxy.base_url.clone(),
        username: "bob_sync".to_owned(),
        display_name: "Bob Sync".to_owned(),
        password: "BobPassword123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    let bob_snap = bob
        .wait_for("bob connected through proxy", |s| {
            s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
        })
        .await;
    let bob_id = bob_snap.me.as_ref().expect("bob me").id;

    let mut outsider = TestClient::spawn("outsider-sync");
    outsider.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "outsider_sync".to_owned(),
        display_name: "Outsider".to_owned(),
        password: "OutsiderPassword123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    outsider
        .wait_for("outsider connected", |s| {
            s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
        })
        .await;

    // Create DM between Alice and Bob and establish baseline seq.
    alice.send(CoreCommand::CreateDm {
        peer_user_id: bob_id,
    });
    let snap = alice
        .wait_for("DM created", |s| {
            s.chats.iter().any(|c| c.kind == ChatKind::Dm)
        })
        .await;
    let dm_id = snap
        .chats
        .iter()
        .find(|c| c.kind == ChatKind::Dm)
        .expect("dm")
        .id;

    bob.wait_for("bob sees DM", |s| s.chats.iter().any(|c| c.id == dm_id))
        .await;
    bob.send(CoreCommand::SelectChat {
        chat_id: Some(dm_id),
    });
    bob.wait_for("bob selected DM", |s| s.selected_chat_id == Some(dm_id))
        .await;

    alice.send(CoreCommand::SendMessage {
        chat_id: dm_id,
        body: "before-disconnect".to_owned(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    bob.wait_for("bob received baseline message", |s| {
        s.messages.iter().any(|m| m.body == "before-disconnect")
    })
    .await;

    // 5. WS reconnect sync: sever Bob's proxy, Alice sends missed messages, restore proxy.
    proxy.cut_network();
    bob.wait_for("bob detected WS disconnect", |s| {
        s.ws_state != WsConnectionState::Connected
    })
    .await;

    alice.send(CoreCommand::SendMessage {
        chat_id: dm_id,
        body: "missed-while-offline-1".to_owned(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    alice.send(CoreCommand::SendMessage {
        chat_id: dm_id,
        body: "missed-while-offline-2".to_owned(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    alice
        .wait_for("alice confirmed offline messages stored", |s| {
            s.messages
                .iter()
                .any(|m| m.body == "missed-while-offline-1")
                && s.messages
                    .iter()
                    .any(|m| m.body == "missed-while-offline-2")
        })
        .await;

    proxy.restore_network();
    bob.wait_for("bob reconnected and synced missed messages", |s| {
        s.ws_state == WsConnectionState::Connected
            && s.messages
                .iter()
                .any(|m| m.body == "missed-while-offline-1")
            && s.messages
                .iter()
                .any(|m| m.body == "missed-while-offline-2")
    })
    .await;

    // Negative case 1: non-admin cannot load admin overview.
    alice.send(CoreCommand::AdminLoadOverview);
    let non_admin_snap = alice
        .wait_for("non-admin overview rejected", |s| {
            s.status_banner
                .as_deref()
                .is_some_and(|b| b.contains("Failed to load admin overview"))
        })
        .await;
    assert!(non_admin_snap.admin_overview.is_none());

    // Negative case 2: invalid image payload rejected on upload.
    alice.send(CoreCommand::UploadAttachment {
        chat_id: dm_id,
        filename: "corrupt.png".to_owned(),
        mime_type: "image/png".to_owned(),
        bytes: b"not-a-valid-image".to_vec(),
        mode: AttachmentUploadMode::Image,
    });
    let bad_upload_snap = alice
        .wait_for("corrupt image upload rejected", |s| {
            s.status_banner
                .as_deref()
                .is_some_and(|b| b.contains("Failed to upload attachment"))
        })
        .await;
    assert!(bad_upload_snap.pending_uploads.is_empty());

    // Negative case 3: non-member cannot send messages into Alice-Bob DM.
    outsider.send(CoreCommand::SendMessage {
        chat_id: dm_id,
        body: "unauthorized-intrusion".to_owned(),
        reply_to_id: None,
        attachment_ids: Vec::new(),
    });
    outsider
        .wait_for("non-member send rejected", |s| {
            s.status_banner.is_some()
                || s.outbox
                    .iter()
                    .any(|o| matches!(o.status, rudis_core::OutboxStatus::Failed { .. }))
        })
        .await;
    assert!(
        !bob.runtime
            .snapshot()
            .messages
            .iter()
            .any(|m| m.body == "unauthorized-intrusion")
    );
}

// ---------------------------------------------------------------------------
// File-backed StateStorage & UpdateInstaller test helpers for Stage 2 E2E
// ---------------------------------------------------------------------------

struct TempFileStorage {
    root: PathBuf,
}

impl TempFileStorage {
    fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("rudis-{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp storage dir");
        Self { root }
    }

    fn resolve(&self, rel_path: &str) -> Result<PathBuf, StorageError> {
        let p = Path::new(rel_path);
        if p.is_absolute()
            || p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(StorageError::InvalidPath(rel_path.to_owned()));
        }
        Ok(self.root.join(p))
    }
}

impl Drop for TempFileStorage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl StateStorage for TempFileStorage {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let path = self.resolve(rel_path)?;
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let path = self.resolve(rel_path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| StorageError::Io(e.to_string()))?;
        }
        let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
        std::fs::write(&tmp, bytes).map_err(|e| StorageError::Io(e.to_string()))?;
        std::fs::rename(&tmp, &path).map_err(|e| StorageError::Io(e.to_string()))
    }

    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError> {
        let path = self.resolve(rel_path)?;
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError> {
        let base = self.resolve(rel_dir)?;
        if !base.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut stack = vec![base];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir).map_err(|e| StorageError::Io(e.to_string()))?;
            for entry in entries {
                let entry = entry.map_err(|e| StorageError::Io(e.to_string()))?;
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.is_file() {
                    let meta = entry
                        .metadata()
                        .map_err(|e| StorageError::Io(e.to_string()))?;
                    let modified_unix_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    let rel = path
                        .strip_prefix(&self.root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push(StoredFileEntry {
                        rel_path: rel,
                        size_bytes: meta.len(),
                        modified_unix_ms,
                    });
                }
            }
        }
        Ok(out)
    }

    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError> {
        let path = self.resolve(rel_dir)?;
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }
}

#[derive(Debug)]
struct TestUpdateInstaller {
    staging_root: PathBuf,
    prepared_bytes: Mutex<Option<Vec<u8>>>,
    prepared_version: Mutex<Option<String>>,
    restart_notified: AtomicBool,
}

impl TestUpdateInstaller {
    fn new(staging_root: PathBuf) -> Self {
        std::fs::create_dir_all(&staging_root).expect("create staging root");
        Self {
            staging_root,
            prepared_bytes: Mutex::new(None),
            prepared_version: Mutex::new(None),
            restart_notified: AtomicBool::new(false),
        }
    }
}

impl UpdateInstaller for TestUpdateInstaller {
    fn check_install_target(&self) -> CoreUpdateTargetAccess {
        CoreUpdateTargetAccess::Writable
    }

    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError> {
        Ok(self.staging_root.clone())
    }

    fn prepare_update(
        &self,
        staged_archive: &Path,
        _kind: CoreStagedArtifactKind,
        version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError> {
        let bytes = std::fs::read(staged_archive)
            .map_err(|e| CoreUpdateError::new(format!("read staged archive: {e}")))?;
        *self.prepared_bytes.lock().expect("lock bytes") = Some(bytes);
        *self.prepared_version.lock().expect("lock version") = Some(version.to_owned());
        Ok(CorePreparedUpdate(Arc::new(staged_archive.to_path_buf())))
    }

    fn take_last_update_error(&self) -> Option<String> {
        None
    }

    fn cleanup_stale_staging(&self) {}

    fn notify_restart_ready(&self, _prepared: CorePreparedUpdate) {
        self.restart_notified.store(true, Ordering::SeqCst);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// E2E Test 3: Refresh token reuse revocation & WS SessionRevoked handling
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn e2e_auth_refresh_reuse_revocation_and_ws_session_revoked(pool: PgPool) {
    let server = E2eServer::start(pool).await;
    let http = Client::builder().no_proxy().build().expect("http client");

    let mut alice = TestClient::spawn("alice-reuse");
    alice.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "alice_reuse_e2e".to_owned(),
        display_name: "Alice Reuse".to_owned(),
        password: "AliceReusePassword123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    alice
        .wait_for("alice authenticated + WS connected", |s| {
            s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
        })
        .await;

    let raw_secret = alice
        .secrets
        .load_secret(SESSION_SECRET_KEY)
        .expect("load session secret")
        .expect("stored session present");
    let stored: StoredSession =
        serde_json::from_slice(&raw_secret).expect("deserialize StoredSession");
    let stolen_refresh = stored.refresh_token.clone();

    // Rotate refresh token once, then use the new access token so `new_token_used = TRUE`.
    let rotate_resp = http
        .post(format!("{}/api/v1/auth/refresh", server.base_url))
        .json(&RefreshRequest {
            refresh_token: stolen_refresh.clone(),
        })
        .send()
        .await
        .expect("rotate refresh");
    assert_eq!(rotate_resp.status(), StatusCode::OK);
    let rotated: AuthTokensDto = rotate_resp.json().await.expect("rotated tokens");

    let me_resp = http
        .get(format!("{}/api/v1/me", server.base_url))
        .bearer_auth(&rotated.access_token)
        .send()
        .await
        .expect("use rotated access token");
    assert_eq!(me_resp.status(), StatusCode::OK);

    // Replaying the old refresh token triggers reuse detection -> 401 SESSION_REVOKED + WS push.
    let reuse_resp = http
        .post(format!("{}/api/v1/auth/refresh", server.base_url))
        .json(&RefreshRequest {
            refresh_token: stolen_refresh,
        })
        .send()
        .await
        .expect("replay stolen refresh");
    assert_eq!(reuse_resp.status(), StatusCode::UNAUTHORIZED);
    let err: ApiError = reuse_resp.json().await.expect("reuse err json");
    assert_eq!(err.code, ErrorCode::SessionRevoked);

    // CoreRuntime receives `SessionRevoked`, drops stored credentials, and transitions to LoggedOut.
    let revoked_snap = alice
        .wait_for("alice logged out after SessionRevoked", |s| {
            s.auth_phase == AuthPhase::LoggedOut
                && s.ws_state == WsConnectionState::Disconnected
                && s.auth_error
                    .as_deref()
                    .is_some_and(|msg| msg.to_ascii_lowercase().contains("revoked"))
        })
        .await;
    assert!(revoked_snap.me.is_none());
    assert!(
        alice
            .secrets
            .load_secret(SESSION_SECRET_KEY)
            .expect("read secret after revoke")
            .is_none(),
        "revoked session must be cleared from SecretStore"
    );
}

// ---------------------------------------------------------------------------
// E2E Test 4: Stage 2 remote audio, avatars, reliable telemetry & diagnostics
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn e2e_stage2_remote_audio_avatars_reliable_telemetry_and_diagnostics(pool: PgPool) {
    let admin_id = seed_admin(&pool, "e2e_s2_admin", "AdminS2Pass123!").await;
    let server = E2eServer::start(pool).await;
    let http = Client::builder().no_proxy().build().expect("http client");

    let admin_storage = Arc::new(TempFileStorage::new("e2e-s2-admin"));
    let bob_storage = Arc::new(TempFileStorage::new("e2e-s2-bob"));

    // Seed a pending crash marker for THIS server AND a foreign-server crash marker on Bob's
    // file-backed StateStorage BEFORE login. Only the matching server's marker must be uploaded.
    let mut crash_marker = build_pending_crash_marker(
        "Prior crash with Bearer crash_secret_tok",
        None,
        None,
        Some("panic at call_fsm.rs:99"),
    );
    crash_marker.server_url = Some(normalize_diagnostic_server_url(&server.base_url));
    crash_marker.user_id = None;
    let crash_path = pending_crash_storage_path(Uuid::new_v4());
    let crash_bytes = encode_pending_crash_marker(&crash_marker).expect("encode crash marker");
    bob_storage
        .write_file(&crash_path, &crash_bytes)
        .expect("write pending crash marker");

    let mut foreign_marker = build_pending_crash_marker(
        "Foreign server crash must stay local",
        None,
        None,
        Some("other server"),
    );
    foreign_marker.server_url = Some("https://other-server.example".to_owned());
    foreign_marker.user_id = None;
    let foreign_crash_path = pending_crash_storage_path(Uuid::new_v4());
    let foreign_bytes = encode_pending_crash_marker(&foreign_marker).expect("encode foreign");
    bob_storage
        .write_file(&foreign_crash_path, &foreign_bytes)
        .expect("write foreign pending crash marker");

    let fast_cfg = |label: &str| CoreRuntimeConfig {
        call_fsm: CallFsmConfig::default(),
        ws_backoff: BackoffPolicy {
            base_ms: 40,
            max_ms: 150,
            jitter_ratio: 0.1,
        },
        device_label: label.to_owned(),
        ..CoreRuntimeConfig::default()
    };

    let mut admin = TestClient::spawn_with(admin_storage, fast_cfg("admin-s2"));
    admin.send(CoreCommand::Login {
        server_url: server.base_url.clone(),
        username: "e2e_s2_admin".to_owned(),
        password: "AdminS2Pass123!".to_owned(),
    });
    admin
        .wait_for("admin connected", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && s.me
                    .as_ref()
                    .is_some_and(|u| u.id == admin_id && u.is_admin)
        })
        .await;

    let mut bob = TestClient::spawn_with(
        Arc::clone(&bob_storage) as Arc<dyn StateStorage>,
        fast_cfg("bob-s2"),
    );
    bob.runtime
        .set_telemetry_retry_base_delay(Duration::from_millis(120));
    bob.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "bob_s2_e2e".to_owned(),
        display_name: "Bob S2".to_owned(),
        password: "BobS2Password123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    let bob_snap = bob
        .wait_for("bob connected", |s| {
            s.auth_phase == AuthPhase::Authenticated && s.ws_state == WsConnectionState::Connected
        })
        .await;
    let bob_id = bob_snap.me.as_ref().expect("bob me").id;

    // 1. Pending crash marker for this server is uploaded automatically after auth and removed,
    //    while the foreign-server crash marker remains untouched on disk.
    let crash_deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    loop {
        if bob_storage
            .read_file(&crash_path)
            .expect("read pending crash")
            .is_none()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < crash_deadline,
            "timed out waiting for pending crash marker upload and deletion"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        bob_storage
            .read_file(&foreign_crash_path)
            .expect("read foreign pending crash")
            .is_some(),
        "crash marker from another server must never be uploaded or deleted"
    );

    // 2. Avatar upload & decode by peer.
    let avatar_png = make_minimal_png(24, 24, false, [60, 140, 230, 255]);
    bob.send(CoreCommand::UploadMyAvatar {
        bytes: avatar_png,
        filename: "bob-avatar.png".to_owned(),
    });
    let bob_av_snap = bob
        .wait_for("bob avatar uploaded", |s| {
            !s.avatar_uploading && s.me.as_ref().and_then(|u| u.avatar_hash.as_ref()).is_some()
        })
        .await;
    let avatar_hash = bob_av_snap
        .me
        .as_ref()
        .and_then(|u| u.avatar_hash.clone())
        .expect("bob avatar hash");

    admin.send(CoreCommand::RequestUserAvatar {
        user_id: bob_id,
        avatar_hash: avatar_hash.clone(),
    });
    let admin_av_snap = admin
        .wait_for("admin decoded bob avatar", |s| {
            s.avatar_images.contains_key(&(bob_id, avatar_hash.clone()))
        })
        .await;
    let decoded_av = admin_av_snap
        .avatar_images
        .get(&(bob_id, avatar_hash))
        .expect("decoded avatar");
    assert!(decoded_av.w > 0 && decoded_av.h > 0);

    // 3. Active DM call + AdminSetRemoteMic + local ScreenShare.
    admin.send(CoreCommand::CreateDm {
        peer_user_id: bob_id,
    });
    let dm_id = admin
        .wait_for("DM created", |s| {
            s.chats.iter().any(|c| c.kind == ChatKind::Dm)
        })
        .await
        .chats
        .iter()
        .find(|c| c.kind == ChatKind::Dm)
        .expect("dm")
        .id;

    admin.send(CoreCommand::StartCall {
        chat_id: dm_id,
        with_video: false,
    });
    let call_id = admin
        .wait_for("admin call started", |s| {
            s.active_call
                .as_ref()
                .is_some_and(|c| c.chat_id == dm_id && c.connected)
        })
        .await
        .active_call
        .expect("admin active call")
        .call_id;

    bob.wait_for("bob incoming call", |s| {
        s.incoming_call
            .as_ref()
            .is_some_and(|ic| ic.call_id == call_id)
    })
    .await;
    bob.send(CoreCommand::AcceptCall {
        call_id,
        with_video: false,
    });
    bob.wait_for("bob call active", |s| {
        s.active_call
            .as_ref()
            .is_some_and(|c| c.call_id == call_id && c.connected && c.status == CallStatus::Active)
    })
    .await;
    admin
        .wait_for("admin call active", |s| {
            s.active_call
                .as_ref()
                .is_some_and(|c| c.call_id == call_id && c.status == CallStatus::Active)
        })
        .await;

    admin.send(CoreCommand::AdminSetRemoteMic {
        call_id,
        target_user_id: bob_id,
        vad_threshold_db: Some(-36.0),
        mic_gain: Some(1.4),
    });
    bob.wait_for("bob applied remote mic override", |s| {
        (s.settings.vad_threshold - (-36.0)).abs() < 0.2 && (s.settings.mic_gain - 1.4).abs() < 0.05
    })
    .await;
    assert!((bob.media.snapshot().input_gain - 1.4).abs() < 0.05);

    bob.send(CoreCommand::StartScreenShare(ScreenShareConfig {
        source_id: "monitor-1".to_owned(),
        source_kind: ScreenSourceKind::Monitor,
        resolution: ScreenResolution::P720,
        fps: ScreenFrameRate::Fps30,
        content_type: ScreenContentType::Smoothness,
        audio_mode: ScreenAudioMode::None,
    }));
    bob.media.emit_event(MediaEvent::ScreenShareStarted {
        width: 1280,
        height: 720,
        fps: 30,
        audio_active: false,
    });
    bob.wait_for("bob screen sharing active", |s| {
        s.active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
            .is_some()
    })
    .await;

    // 4. Reliable telemetry: inject 503 on `/api/v1/telemetry`, verify disk queue persistence,
    //    restore server, wait for real backoff retry / LeaveCall flush, and verify events in admin API.
    let bob_queue_path = telemetry_queue_storage_path(&server.base_url, bob_id);
    server.fail_telemetry.store(true, Ordering::SeqCst);
    bob.media
        .emit_event(MediaEvent::Error("ice_timeout".to_owned()));

    let queue_deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    let persisted_queue = loop {
        if let Some(bytes) = bob_storage
            .read_file(&bob_queue_path)
            .expect("read telemetry queue")
            && !bytes.is_empty()
        {
            let text = String::from_utf8_lossy(&bytes);
            if text.contains(&call_id.to_string()) {
                break text.into_owned();
            }
        }
        assert!(
            tokio::time::Instant::now() < queue_deadline,
            "timed out waiting for failed telemetry batch to persist to {bob_queue_path}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(persisted_queue.contains("rtc_error"));

    // Restore `/api/v1/telemetry`, wait for backoff retry to flush persisted queue, and leave call.
    server.fail_telemetry.store(false, Ordering::SeqCst);
    let retry_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let pending_rtc_error = bob_storage
            .read_file(&bob_queue_path)
            .expect("read telemetry queue during recovery")
            .is_some_and(|bytes| String::from_utf8_lossy(&bytes).contains("rtc_error"));
        if !pending_rtc_error {
            break;
        }
        assert!(
            tokio::time::Instant::now() < retry_deadline,
            "timed out waiting for telemetry backoff retry to flush {bob_queue_path}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bob.send(CoreCommand::LeaveCall);
    bob.wait_for("bob left call", |s| s.active_call.is_none())
        .await;
    admin.send(CoreCommand::LeaveCall);
    admin
        .wait_for("admin left call", |s| s.active_call.is_none())
        .await;

    // 5. Manual diagnostic report via `CoreCommand::SendDiagnosticLog`.
    bob.send(CoreCommand::SendDiagnosticLog {
        summary: Some("E2E manual diagnostic bundle".to_owned()),
        log_excerpt: Some("diagnostic line with Bearer secret_e2e_tok".to_owned()),
    });
    let diag_snap = bob
        .wait_for("manual diagnostic report sent", |s| {
            matches!(
                s.diagnostic_report_status,
                DiagnosticReportStatus::Sent { .. }
            )
        })
        .await;
    let manual_report_id = match diag_snap.diagnostic_report_status {
        DiagnosticReportStatus::Sent { report_id } => report_id,
        other => panic!("expected DiagnosticReportStatus::Sent, got {other:?}"),
    };

    // Verify telemetry events and both diagnostic reports through admin HTTP endpoints.
    let admin_auth: AuthResponse = http
        .post(format!("{}/api/v1/auth/login", server.base_url))
        .json(&LoginRequest {
            username: "e2e_s2_admin".to_owned(),
            password: "AdminS2Pass123!".to_owned(),
            device_label: "admin-verifier".to_owned(),
        })
        .send()
        .await
        .expect("admin http login")
        .json()
        .await
        .expect("admin http login json");

    let tel_deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    let tel_events = loop {
        let resp: AdminTelemetryEventsResponse = http
            .get(format!(
                "{}/api/v1/admin/telemetry/events?call_id={call_id}",
                server.base_url
            ))
            .bearer_auth(&admin_auth.tokens.access_token)
            .send()
            .await
            .expect("admin telemetry events")
            .json()
            .await
            .expect("admin telemetry events json");
        if resp.events.iter().any(|e| e.kind == "rtc_error")
            && resp.events.iter().any(|e| e.kind == "call_ended")
        {
            break resp.events;
        }
        assert!(
            tokio::time::Instant::now() < tel_deadline,
            "timed out waiting for recovered telemetry batch to reach server; got {:?}",
            resp.events.iter().map(|e| &e.kind).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(tel_events.iter().all(|e| e.call_id == Some(call_id)));

    let diag_list: AdminDiagnosticReportsResponse = http
        .get(format!("{}/api/v1/admin/diagnostics", server.base_url))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("admin diagnostics list")
        .json()
        .await
        .expect("admin diagnostics list json");
    assert!(
        diag_list
            .reports
            .iter()
            .any(|r| r.kind == DiagnosticReportKind::Crash && r.user_id == bob_id),
        "auto-uploaded crash report should appear in admin diagnostics"
    );
    assert!(
        diag_list
            .reports
            .iter()
            .any(|r| r.id == manual_report_id && r.kind == DiagnosticReportKind::ManualBundle),
        "manual diagnostic report should appear in admin diagnostics"
    );

    let detail: AdminDiagnosticReportDetailDto = http
        .get(format!(
            "{}/api/v1/admin/diagnostics/{manual_report_id}",
            server.base_url
        ))
        .bearer_auth(&admin_auth.tokens.access_token)
        .send()
        .await
        .expect("admin diagnostic detail")
        .json()
        .await
        .expect("admin diagnostic detail json");
    assert!(!detail.log_excerpt.contains("secret_e2e_tok"));
    assert!(detail.log_excerpt.contains("[REDACTED]"));
}

// ---------------------------------------------------------------------------
// E2E Test 5: Auto-update end-to-end (`CoreRuntime` -> real `rudis-server`)
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn e2e_auto_update_core_to_server(pool: PgPool) {
    let releases_dir = std::env::temp_dir().join(format!("rudis-e2e-releases-{}", Uuid::new_v4()));
    let staging_dir = std::env::temp_dir().join(format!("rudis-e2e-staging-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&releases_dir).expect("create releases_dir");

    let target_platform = current_target_platform();
    let artifact_name = format!("Rudis-9.9.9-{target_platform}.zip");
    let artifact_bytes = b"rudis-e2e-update-archive-payload-9.9.9";
    std::fs::write(releases_dir.join(&artifact_name), artifact_bytes).expect("write artifact");

    let mut targets = BTreeMap::new();
    targets.insert(
        target_platform.clone(),
        UpdateTargetDto {
            url: format!("/api/v1/updates/artifacts/{artifact_name}"),
            sha256: sha256_hex(artifact_bytes),
            size_bytes: artifact_bytes.len() as u64,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    let manifest = UpdateManifestDto {
        schema_version: 1,
        version: AppVersion::new(9, 9, 9),
        min_supported_version: Some(AppVersion::new(0, 1, 0)),
        published_at: None,
        release_notes: Some("E2E Release 9.9.9".to_owned()),
        targets,
    };
    std::fs::write(
        releases_dir.join("manifest.json"),
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest.json");

    let server = E2eServer::start_with_releases(pool, Some(releases_dir.clone())).await;
    let installer = Arc::new(TestUpdateInstaller::new(staging_dir.clone()));

    let config = CoreRuntimeConfig {
        call_fsm: CallFsmConfig::default(),
        ws_backoff: BackoffPolicy {
            base_ms: 40,
            max_ms: 150,
            jitter_ratio: 0.1,
        },
        device_label: "updater-e2e".to_owned(),
        default_server_url: Some(server.base_url.clone()),
        current_version: AppVersion::new(0, 1, 0),
        target_platform,
        update_installer: Arc::clone(&installer) as Arc<dyn UpdateInstaller>,
        ..CoreRuntimeConfig::default()
    };
    let mut client = TestClient::spawn_with(Arc::new(InMemoryStorage::new()), config);

    client
        .wait_for("update 9.9.9 offered from real server", |s| {
            matches!(
                &s.update,
                UpdateUiState::Available { info, dismissed: false } if info.latest_version == "9.9.9"
            )
        })
        .await;

    client.send(CoreCommand::StartUpdateDownload);
    client
        .wait_for(
            "update 9.9.9 downloaded, verified, and ready to restart",
            |s| {
                matches!(
                    &s.update,
                    UpdateUiState::ReadyToRestart { info } if info.latest_version == "9.9.9"
                )
            },
        )
        .await;

    let notify_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !installer.restart_notified.load(Ordering::SeqCst)
        && tokio::time::Instant::now() < notify_deadline
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(installer.restart_notified.load(Ordering::SeqCst));
    assert_eq!(
        installer
            .prepared_version
            .lock()
            .expect("lock version")
            .as_deref(),
        Some("9.9.9")
    );
    assert_eq!(
        installer
            .prepared_bytes
            .lock()
            .expect("lock bytes")
            .as_deref(),
        Some(artifact_bytes.as_slice())
    );

    let _ = std::fs::remove_dir_all(&releases_dir);
    let _ = std::fs::remove_dir_all(&staging_dir);
}

// ---------------------------------------------------------------------------
// E2E Test 6: Android background suspend, streaming upload, and fast logout
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn test_android_background_suspend_streaming_and_logout(pool: PgPool) {
    let server = E2eServer::start(pool).await;
    let mut cfg = CoreRuntimeConfig::for_android(
        "android-e2e-pixel".to_owned(),
        Some(server.base_url.clone()),
        "Android 15 (API 35)".to_owned(),
    );
    cfg.call_fsm = CallFsmConfig::default();
    cfg.ws_backoff = BackoffPolicy {
        base_ms: 40,
        max_ms: 150,
        jitter_ratio: 0.1,
    };

    let mut android = TestClient::spawn_with(Arc::new(InMemoryStorage::new()), cfg);
    android.send(CoreCommand::Register {
        server_url: server.base_url.clone(),
        username: "android_e2e".to_owned(),
        display_name: "Android E2E".to_owned(),
        password: "AndroidPassword123!".to_owned(),
        invite_code: Some(server.static_invite.clone()),
    });
    android
        .wait_for("android registered + WS connected", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && !s.is_suspended
        })
        .await;

    // Create a group chat so we can stream-upload an attachment into it.
    android.send(CoreCommand::CreateGroup {
        title: "Android Stage 3".to_owned(),
        member_ids: Vec::new(),
    });
    let chat_snap = android
        .wait_for("android group chat created", |s| {
            s.chats.iter().any(|c| c.title == "Android Stage 3")
        })
        .await;
    let chat_id = chat_snap
        .chats
        .iter()
        .find(|c| c.title == "Android Stage 3")
        .expect("group chat")
        .id;
    android.send(CoreCommand::SelectChat {
        chat_id: Some(chat_id),
    });

    // 1. Backgrounding outside a call suspends WS and sets `is_suspended == true`.
    android.send(CoreCommand::SetAppForeground(false));
    android
        .wait_for("android suspended in background", |s| {
            s.is_suspended && s.ws_state == WsConnectionState::Disconnected
        })
        .await;

    // 2. Returning to foreground clears `is_suspended` and reconnects WS cleanly.
    android.send(CoreCommand::SetAppForeground(true));
    android
        .wait_for("android resumed in foreground", |s| {
            !s.is_suspended && s.ws_state == WsConnectionState::Connected
        })
        .await;

    // 3. Streaming attachment upload from disk (`UploadAttachmentFromPath` + `delete_source`).
    let tmp_path =
        std::env::temp_dir().join(format!("rudis-android-stream-{}.png", Uuid::new_v4()));
    let png_bytes = make_minimal_png(32, 24, false, [64, 168, 224, 255]);
    std::fs::write(&tmp_path, &png_bytes).expect("write temp attachment file");

    android.send(CoreCommand::UploadAttachmentFromPath {
        chat_id,
        path: tmp_path.clone(),
        filename: "android-stream.png".to_owned(),
        mime_type: "image/png".to_owned(),
        mode: AttachmentUploadMode::Image,
        delete_source: true,
    });
    let upload_snap = android
        .wait_for("streaming attachment uploaded", |s| {
            !s.pending_uploads.is_empty()
        })
        .await;
    let attachment = upload_snap.pending_uploads[0].clone();
    assert_eq!(attachment.mime_type, "image/webp");
    assert!(
        !tmp_path.exists(),
        "delete_source=true should remove staged file after streaming upload"
    );

    android.send(CoreCommand::SendMessage {
        chat_id,
        body: "streamed from android".to_owned(),
        reply_to_id: None,
        attachment_ids: vec![attachment.id],
    });
    android
        .wait_for("streamed attachment message echoed", |s| {
            s.messages
                .iter()
                .any(|m| m.attachments.iter().any(|a| a.id == attachment.id))
        })
        .await;

    // 4. Fast logout clears auth state and stored session secret promptly.
    let logout_started = tokio::time::Instant::now();
    android.send(CoreCommand::Logout);
    android
        .wait_for("android fast logout", |s| {
            s.auth_phase == AuthPhase::LoggedOut && s.me.is_none()
        })
        .await;
    assert!(
        logout_started.elapsed() < Duration::from_secs(3),
        "fast logout exceeded 3s budget: {:?}",
        logout_started.elapsed()
    );
    assert!(
        android
            .secrets
            .load_secret(SESSION_SECRET_KEY)
            .expect("read android secret")
            .is_none(),
        "session secret must be cleared on logout"
    );
}
