//! End-to-end acceptance tests exercising real `rudis-core` (`CoreRuntime`) against
//! a real `rudis-server` + Postgres database + `WsHub` + mock `LiveKitClient`.
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test e2e_core_server -- --ignored --test-threads=4`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use rudis_core::{
    AppStateSnapshot, AttachmentLoadState, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand,
    CoreRuntime, CoreRuntimeConfig, CountingUiWaker, InMemorySecretStore, InMemoryStorage,
    MockMediaEngine, NoopNotificationSink, SESSION_SECRET_KEY, SecretStore, StateStorage,
    WsConnectionState,
};
use rudis_media::{ImageFormat, decode_image_premul, detect_image_format};
use rudis_proto::{AttachmentUploadMode, CallStatus, ChatKind, CreateInviteRequest, UserKind};
use rudis_server::auth::hash_password;
use rudis_server::config::{LiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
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
}

impl Drop for E2eServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
    }
}

impl E2eServer {
    async fn start(pool: PgPool) -> Self {
        init_crypto_provider();
        let storage_dir = std::env::temp_dir().join(format!("rudis-e2e-server-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x4Du8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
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

        let app = build_router(state);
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
    snapshots: watch::Receiver<AppStateSnapshot>,
    storage: Arc<InMemoryStorage>,
    secrets: Arc<InMemorySecretStore>,
    media: Arc<MockMediaEngine>,
    waker: Arc<CountingUiWaker>,
}

impl TestClient {
    fn spawn(label: &str) -> Self {
        let storage = Arc::new(InMemoryStorage::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let media = Arc::new(MockMediaEngine::new());
        let notifications = Arc::new(NoopNotificationSink);
        let waker = Arc::new(CountingUiWaker::new());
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
        let runtime = CoreRuntime::with_config(
            storage.clone(),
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
            let current = self.snapshots.borrow().clone();
            if predicate(&current) {
                return current;
            }
        }

        let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let latest = self.snapshots.borrow().clone();
                panic!(
                    "timed out waiting for {description}; auth={:?} ws={:?} banner={:?} auth_err={:?}",
                    latest.auth_phase, latest.ws_state, latest.status_banner, latest.auth_error
                );
            }
            match tokio::time::timeout(remaining, self.snapshots.changed()).await {
                Ok(Ok(())) => {
                    let current = self.snapshots.borrow().clone();
                    if predicate(&current) {
                        return current;
                    }
                }
                Ok(Err(_)) => panic!("snapshot channel closed while waiting for {description}"),
                Err(_) => {
                    let latest = self.snapshots.borrow().clone();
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
                    .any(|o| matches!(o.status, rudis_core::OutboxStatus::Failed(_)))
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
