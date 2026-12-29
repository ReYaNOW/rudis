//! Integration tests for `rudis-server` chats, RBAC, messages, reactions, search,
//! streaming attachments (WebP + raw file), and orphan GC / `chat_events` pruning.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test chats_media -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use futures_util::future::BoxFuture;
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AddChatMemberRequest, ApiError, AttachmentDto, AttachmentKind, AuthResponse, ChatDto, ChatKind,
    ChatMemberChangeKind, ChatMemberRole, CreateDmRequest, CreateGroupRequest, EditMessageRequest,
    ErrorCode, MarkReadRequest, MarkReadResponse, MessageDto, MessagesPageResponse,
    MuteChatRequest, RegisterRequest, SearchMessagesResponse, SendMessageRequest, ServerWsFrame,
    UpdateChatRequest,
};
use rudis_server::config::{
    EventHub, LiveKitClient, NoopLiveKitClient, ServerConfig, init_crypto_provider,
};
use rudis_server::routes_attachments::{prune_old_chat_events_once, run_orphan_gc_once};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

struct TestServer {
    base_url: String,
    client: Client,
    static_invite: String,
    storage_dir: PathBuf,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
    }
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn get(&self, token: &str, path: &str) -> Response {
        self.client
            .get(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("GET")
    }

    async fn post_json<T: Serialize>(&self, token: &str, path: &str, body: &T) -> Response {
        self.client
            .post(self.url(path))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("POST")
    }

    async fn patch_json<T: Serialize>(&self, token: &str, path: &str, body: &T) -> Response {
        self.client
            .patch(self.url(path))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("PATCH")
    }

    async fn put_empty(&self, token: &str, path: &str) -> Response {
        self.client
            .put(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("PUT")
    }

    async fn delete(&self, token: &str, path: &str) -> Response {
        self.client
            .delete(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("DELETE")
    }

    async fn dm(&self, token: &str, peer_user_id: Uuid) -> Response {
        self.post_json(token, "/api/v1/chats/dm", &CreateDmRequest { peer_user_id })
            .await
    }

    async fn create_dm_ok(&self, token: &str, peer_user_id: Uuid) -> ChatDto {
        let resp = self.dm(token, peer_user_id).await;
        assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK);
        resp.json().await.expect("dm json")
    }

    async fn create_group(&self, token: &str, title: &str, member_ids: Vec<Uuid>) -> Response {
        self.post_json(
            token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: title.to_owned(),
                member_ids,
            },
        )
        .await
    }

    async fn rename_chat(&self, token: &str, chat_id: Uuid, title: &str) -> Response {
        self.patch_json(
            token,
            &format!("/api/v1/chats/{chat_id}"),
            &UpdateChatRequest {
                title: title.to_owned(),
            },
        )
        .await
    }

    async fn add_member(&self, token: &str, chat_id: Uuid, user_id: Uuid) -> Response {
        self.post_json(
            token,
            &format!("/api/v1/chats/{chat_id}/members"),
            &AddChatMemberRequest { user_id },
        )
        .await
    }

    async fn remove_member(&self, token: &str, chat_id: Uuid, user_id: Uuid) -> Response {
        self.delete(token, &format!("/api/v1/chats/{chat_id}/members/{user_id}"))
            .await
    }

    async fn send_msg(
        &self,
        token: &str,
        chat_id: Uuid,
        body: &str,
        reply_to_id: Option<Uuid>,
        attachment_ids: Vec<Uuid>,
    ) -> Response {
        self.post_json(
            token,
            &format!("/api/v1/chats/{chat_id}/messages"),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: body.to_owned(),
                reply_to_id,
                attachment_ids,
            },
        )
        .await
    }

    async fn send_text(&self, token: &str, chat_id: Uuid, body: &str) -> MessageDto {
        let resp = self.send_msg(token, chat_id, body, None, Vec::new()).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("msg json")
    }

    async fn upload(
        &self,
        token: &str,
        chat_id: Uuid,
        mode: &str,
        filename: &str,
        mime: &str,
        bytes: Vec<u8>,
    ) -> Response {
        let part = Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str(mime)
            .expect("mime");
        let form = Form::new().part("file", part);
        self.client
            .post(self.url(&format!("/api/v1/chats/{chat_id}/attachments?mode={mode}")))
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await
            .expect("upload")
    }

    async fn react_put(&self, token: &str, chat_id: Uuid, msg_id: Uuid, emoji: &str) -> Response {
        self.put_empty(
            token,
            &format!("/api/v1/chats/{chat_id}/messages/{msg_id}/reactions/{emoji}"),
        )
        .await
    }

    async fn react_del(&self, token: &str, chat_id: Uuid, msg_id: Uuid, emoji: &str) -> Response {
        self.delete(
            token,
            &format!("/api/v1/chats/{chat_id}/messages/{msg_id}/reactions/{emoji}"),
        )
        .await
    }
}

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

#[derive(Default)]
struct RecordingEvents {
    chat_events: Mutex<Vec<(Uuid, ServerWsFrame)>>,
    user_events: Mutex<Vec<(Uuid, ServerWsFrame)>>,
    added_members: Mutex<Vec<(Uuid, Uuid)>>,
    removed_members: Mutex<Vec<(Uuid, Uuid)>>,
}

impl EventHub for RecordingEvents {
    fn publish_chat_event(&self, chat_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        self.chat_events
            .lock()
            .expect("lock")
            .push((chat_id, frame));
        Box::pin(async {})
    }

    fn publish_user_event(&self, user_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        self.user_events
            .lock()
            .expect("lock")
            .push((user_id, frame));
        Box::pin(async {})
    }

    fn add_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> BoxFuture<'_, ()> {
        self.added_members
            .lock()
            .expect("lock")
            .push((chat_id, user_id));
        Box::pin(async {})
    }

    fn remove_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> BoxFuture<'_, ()> {
        self.removed_members
            .lock()
            .expect("lock")
            .push((chat_id, user_id));
        Box::pin(async {})
    }

    fn revoke_sessions(&self, _user_id: Uuid, _session_ids: Vec<Uuid>) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

async fn spawn_server(
    pool: PgPool,
    livekit: Arc<dyn LiveKitClient>,
    events: Arc<dyn EventHub>,
) -> TestServer {
    init_crypto_provider();
    let storage_dir = std::env::temp_dir().join(format!("rudis-test-att-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&storage_dir).expect("create storage dir");

    let mut cfg = ServerConfig::for_test([0x5Au8; 32], Vec::new());
    cfg.storage_dir = storage_dir.clone();

    let state = AppState::new(pool.clone(), cfg, livekit, events).expect("app state");
    bootstrap_db(&pool, &state.keys)
        .await
        .expect("bootstrap_db");

    let row = sqlx::query(
        "SELECT static_invite_code_encrypted, static_invite_nonce FROM server_settings WHERE id = 1",
    )
    .fetch_one(&pool)
    .await
    .expect("settings row");
    let ct: Vec<u8> = row.try_get("static_invite_code_encrypted").expect("ct");
    let nonce: Vec<u8> = row.try_get("static_invite_nonce").expect("nonce");
    let static_invite = state
        .keys
        .decrypt_invite(&ct, &nonce)
        .expect("decrypt invite");

    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    TestServer {
        base_url: format!("http://{addr}"),
        client: Client::new(),
        static_invite,
        storage_dir,
    }
}

async fn register_user(srv: &TestServer, username: &str) -> AuthResponse {
    let resp = srv
        .client
        .post(srv.url("/api/v1/auth/register"))
        .json(&RegisterRequest {
            username: username.to_owned(),
            display_name: format!("User {username}"),
            password: "strong-password-123".to_owned(),
            device_label: "test-device".to_owned(),
            invite_code: Some(srv.static_invite.clone()),
        })
        .send()
        .await
        .expect("register");
    assert_eq!(resp.status(), StatusCode::CREATED);
    resp.json::<AuthResponse>().await.expect("auth json")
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

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    out.extend_from_slice(&chunk(b"IHDR", &ihdr));
    out.extend_from_slice(&chunk(b"IDAT", &zlib));
    out.extend_from_slice(&chunk(b"IEND", &[]));
    out
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn dm_idempotent_and_rejects_self_or_disabled(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(RecordingEvents::default()),
    )
    .await;

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let charlie = register_user(&srv, "charlie").await;
    let (at, bt) = (&alice.tokens.access_token, &bob.tokens.access_token);

    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(charlie.user.id)
        .execute(&pool)
        .await
        .expect("disable charlie");

    assert_eq!(
        srv.dm(at, alice.user.id).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.dm(at, Uuid::new_v4()).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        srv.dm(at, charlie.user.id).await.status(),
        StatusCode::BAD_REQUEST
    );

    let r1 = srv.dm(at, bob.user.id).await;
    assert_eq!(r1.status(), StatusCode::CREATED);
    let dm1: ChatDto = r1.json().await.expect("dm1");
    assert_eq!((dm1.kind, dm1.members.len()), (ChatKind::Dm, 2));

    let r2 = srv.dm(at, bob.user.id).await;
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(r2.json::<ChatDto>().await.expect("dm2").id, dm1.id);

    let r3 = srv.dm(bt, alice.user.id).await;
    assert_eq!(r3.status(), StatusCode::OK);
    assert_eq!(r3.json::<ChatDto>().await.expect("dm3").id, dm1.id);

    // Group-only mutations on DM must return 400.
    assert_eq!(
        srv.rename_chat(at, dm1.id, "nope").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.add_member(at, dm1.id, charlie.user.id).await.status(),
        StatusCode::BAD_REQUEST
    );

    // Disable Bob -> Alice cannot send messages to DM -> 403.
    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(bob.user.id)
        .execute(&pool)
        .await
        .expect("disable bob");

    assert_eq!(
        srv.send_msg(at, dm1.id, "hello disabled", None, Vec::new())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn group_rbac_owner_transfer_and_readd_does_not_demote_owner(pool: PgPool) {
    let livekit = Arc::new(RecordingLiveKit::default());
    let events = Arc::new(RecordingEvents::default());
    let srv = spawn_server(pool.clone(), livekit.clone(), events.clone()).await;

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let charlie = register_user(&srv, "charlie").await;
    let dave = register_user(&srv, "dave").await;
    let (at, bt, ct, dt) = (
        &alice.tokens.access_token,
        &bob.tokens.access_token,
        &charlie.tokens.access_token,
        &dave.tokens.access_token,
    );

    let resp = srv
        .create_group(at, "Core Team", vec![bob.user.id, charlie.user.id])
        .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let group: ChatDto = resp.json().await.expect("group dto");
    assert_eq!((group.kind, group.members.len()), (ChatKind::Group, 3));

    sqlx::query(
        "UPDATE chat_members SET joined_at = now() - interval '10 minutes' \
         WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(group.id)
    .bind(bob.user.id)
    .execute(&pool)
    .await
    .expect("adjust joined_at");

    // Outsider Dave -> 403; regular member Bob cannot rename/add/kick -> 403.
    assert_eq!(
        srv.get(dt, &format!("/api/v1/chats/{}/messages", group.id))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.rename_chat(bt, group.id, "Hijacked").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.add_member(bt, group.id, dave.user.id).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.remove_member(bt, group.id, charlie.user.id)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    srv.send_text(at, group.id, "welcome").await;
    assert_eq!(
        srv.post_json(
            at,
            &format!("/api/v1/chats/{}/read", group.id),
            &MarkReadRequest { last_read_seq: 1 }
        )
        .await
        .status(),
        StatusCode::OK
    );

    // Re-adding owner Alice -> 409 ALREADY_MEMBER without demoting or resetting last_read_seq.
    let readd = srv.add_member(at, group.id, alice.user.id).await;
    assert_eq!(readd.status(), StatusCode::CONFLICT);
    assert_eq!(
        readd.json::<ApiError>().await.expect("err").code,
        ErrorCode::AlreadyMember
    );

    let owner_row = sqlx::query(
        "SELECT role, last_read_seq FROM chat_members WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(group.id)
    .bind(alice.user.id)
    .fetch_one(&pool)
    .await
    .expect("owner row");
    assert_eq!(
        owner_row.try_get::<String, _>("role").expect("role"),
        "owner"
    );
    assert_eq!(
        owner_row.try_get::<i64, _>("last_read_seq").expect("seq"),
        1
    );

    // Add Dave, place in active call, kick him -> call ends + LiveKit cleaned.
    assert_eq!(
        srv.add_member(at, group.id, dave.user.id).await.status(),
        StatusCode::OK
    );

    let call_id = Uuid::new_v4();
    let room_name = format!("call:{call_id}");
    sqlx::query(
        "INSERT INTO calls (id, chat_id, kind, status, livekit_room, started_by, activated_at) \
         VALUES ($1, $2, 'group', 'active', $3, $4, now())",
    )
    .bind(call_id)
    .bind(group.id)
    .bind(&room_name)
    .bind(dave.user.id)
    .execute(&pool)
    .await
    .expect("insert call");
    sqlx::query(
        "INSERT INTO call_participants (call_id, user_id, state, joined_at) \
         VALUES ($1, $2, 'joined', now())",
    )
    .bind(call_id)
    .bind(dave.user.id)
    .execute(&pool)
    .await
    .expect("insert participant");

    assert_eq!(
        srv.remove_member(at, group.id, dave.user.id).await.status(),
        StatusCode::NO_CONTENT
    );

    let call_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&pool)
        .await
        .expect("call status");
    assert_eq!(call_status, "ended");
    assert!(
        livekit
            .removed
            .lock()
            .expect("lock")
            .iter()
            .any(|(r, id)| r == &room_name && id == &dave.user.id.to_string())
    );
    assert!(livekit.deleted.lock().expect("lock").contains(&room_name));

    // Owner Alice leaves -> ownership transfers to Bob (earliest joined_at).
    assert_eq!(
        srv.remove_member(at, group.id, alice.user.id)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let bob_rename = srv.rename_chat(bt, group.id, "Bob's Team").await;
    assert_eq!(bob_rename.status(), StatusCode::OK);
    assert_eq!(
        bob_rename
            .json::<ChatDto>()
            .await
            .expect("dto")
            .title
            .as_deref(),
        Some("Bob's Team")
    );

    assert!(
        events
            .chat_events
            .lock()
            .expect("lock")
            .iter()
            .any(|(cid, f)| {
                *cid == group.id
                    && matches!(
                        f,
                        ServerWsFrame::ChatMemberChanged {
                            user_id,
                            change: ChatMemberChangeKind::RoleChanged,
                            role: Some(ChatMemberRole::Owner),
                            ..
                        } if *user_id == bob.user.id
                    )
            })
    );

    // Remaining members leave -> group is archived.
    assert_eq!(
        srv.remove_member(ct, group.id, charlie.user.id)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        srv.remove_member(bt, group.id, bob.user.id).await.status(),
        StatusCode::NO_CONTENT
    );
    let archived_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT archived_at FROM chats WHERE id = $1")
            .bind(group.id)
            .fetch_one(&pool)
            .await
            .expect("archived_at");
    assert!(archived_at.is_some());
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn messages_idempotent_retry_with_attachments_after_lock(pool: PgPool) {
    let events = Arc::new(RecordingEvents::default());
    let srv = spawn_server(
        pool.clone(),
        Arc::new(NoopLiveKitClient::healthy()),
        events.clone(),
    )
    .await;

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let (at, bt) = (&alice.tokens.access_token, &bob.tokens.access_token);
    let dm = srv.create_dm_ok(at, bob.user.id).await;

    let att: AttachmentDto = srv
        .upload(
            at,
            dm.id,
            "file",
            "notes.txt",
            "text/plain",
            b"hello bytes".to_vec(),
        )
        .await
        .json()
        .await
        .expect("att json");

    // Bob cannot attach Alice's unlinked attachment -> 403.
    assert_eq!(
        srv.send_msg(bt, dm.id, "stealing", None, vec![att.id])
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let payload = SendMessageRequest {
        client_msg_id: Uuid::new_v4(),
        body: "with file".to_owned(),
        reply_to_id: None,
        attachment_ids: vec![att.id],
    };

    let r1 = srv
        .post_json(at, &format!("/api/v1/chats/{}/messages", dm.id), &payload)
        .await;
    assert_eq!(r1.status(), StatusCode::CREATED);
    let msg1: MessageDto = r1.json().await.expect("msg1");
    assert_eq!((msg1.seq, msg1.attachments.len()), (1, 1));
    let events_after_first = events.chat_events.lock().expect("lock").len();

    // Idempotent retry AFTER attachment is linked -> 200 OK, no seq increment, no duplicate WS.
    let r2 = srv
        .post_json(at, &format!("/api/v1/chats/{}/messages", dm.id), &payload)
        .await;
    assert_eq!(r2.status(), StatusCode::OK);
    let msg2: MessageDto = r2.json().await.expect("msg2");
    assert_eq!((msg2.id, msg2.seq, msg2.attachments.len()), (msg1.id, 1, 1));
    assert_eq!(
        events.chat_events.lock().expect("lock").len(),
        events_after_first
    );

    let seq_row =
        sqlx::query("SELECT last_msg_seq, last_event_seq FROM chat_sequences WHERE chat_id = $1")
            .bind(dm.id)
            .fetch_one(&pool)
            .await
            .expect("seq row");
    assert_eq!(seq_row.try_get::<i64, _>("last_msg_seq").expect("msg"), 1);
    assert_eq!(seq_row.try_get::<i64, _>("last_event_seq").expect("ev"), 1);

    // Different client_msg_id reusing already-linked attachment -> 400 ATTACHMENT_INVALID.
    let r3 = srv.send_msg(at, dm.id, "reuse", None, vec![att.id]).await;
    assert_eq!(r3.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        r3.json::<ApiError>().await.expect("err").code,
        ErrorCode::AttachmentInvalid
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn message_edit_delete_hides_body_and_blocks_attachment_download(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(RecordingEvents::default()),
    )
    .await;

    let admin = register_user(&srv, "admin_u").await;
    sqlx::query("UPDATE users SET is_admin = TRUE WHERE id = $1")
        .bind(admin.user.id)
        .execute(&pool)
        .await
        .expect("promote admin");

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let charlie = register_user(&srv, "charlie").await;
    let (at, bt, ct, admt) = (
        &alice.tokens.access_token,
        &bob.tokens.access_token,
        &charlie.tokens.access_token,
        &admin.tokens.access_token,
    );

    let group: ChatDto = srv
        .create_group(
            at,
            "Moderation",
            vec![bob.user.id, charlie.user.id, admin.user.id],
        )
        .await
        .json()
        .await
        .expect("group json");

    let att: AttachmentDto = srv
        .upload(
            bt,
            group.id,
            "file",
            "secret.pdf",
            "application/pdf",
            b"confidential".to_vec(),
        )
        .await
        .json()
        .await
        .expect("att json");

    assert_eq!(
        srv.get(bt, &format!("/api/v1/attachments/{}", att.id))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        srv.get(at, &format!("/api/v1/attachments/{}", att.id))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    let msg: MessageDto = srv
        .send_msg(bt, group.id, "initial secret", None, vec![att.id])
        .await
        .json()
        .await
        .expect("msg json");

    let alice_dl = srv
        .get(at, &format!("/api/v1/attachments/{}", att.id))
        .await;
    assert_eq!(alice_dl.status(), StatusCode::OK);
    assert_eq!(
        alice_dl
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert!(
        alice_dl
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.starts_with("attachment;"))
    );
    assert!(alice_dl.headers().get("etag").is_some());
    assert_eq!(
        alice_dl
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=604800")
    );

    let msg_path = format!("/api/v1/chats/{}/messages/{}", group.id, msg.id);
    let edited: MessageDto = srv
        .patch_json(
            bt,
            &msg_path,
            &EditMessageRequest {
                body: "updated secret".to_owned(),
            },
        )
        .await
        .json()
        .await
        .expect("edited");
    assert_eq!(edited.body, "updated secret");
    assert!(edited.edited_at.is_some());

    assert_eq!(
        srv.patch_json(
            ct,
            &msg_path,
            &EditMessageRequest {
                body: "nope".to_owned()
            }
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.delete(ct, &msg_path).await.status(),
        StatusCode::FORBIDDEN
    );

    // Owner Alice deletes Bob's message -> 204; orphan_since set and download returns 404 to all.
    assert_eq!(
        srv.delete(at, &msg_path).await.status(),
        StatusCode::NO_CONTENT
    );
    let orphan_since: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT orphan_since FROM attachments WHERE id = $1")
            .bind(att.id)
            .fetch_one(&pool)
            .await
            .expect("orphan_since");
    assert!(orphan_since.is_some());

    for token in [bt, at] {
        assert_eq!(
            srv.get(token, &format!("/api/v1/attachments/{}", att.id))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    let page: MessagesPageResponse = srv
        .get(at, &format!("/api/v1/chats/{}/messages", group.id))
        .await
        .json()
        .await
        .expect("page");
    assert!(page.messages[0].deleted_at.is_some());
    assert!(page.messages[0].body.is_empty());
    assert!(page.messages[0].attachments.is_empty());
    assert!(page.messages[0].reactions.is_empty());

    let search: SearchMessagesResponse = srv
        .get(at, &format!("/api/v1/chats/{}/search?q=updated", group.id))
        .await
        .json()
        .await
        .expect("search");
    assert!(search.messages.is_empty());

    assert_eq!(
        srv.send_msg(at, group.id, "reply to gone", Some(msg.id), Vec::new())
            .await
            .status(),
        StatusCode::CONFLICT
    );

    // Admin (regular member in group) can delete Charlie's message -> 204.
    let charlie_msg = srv.send_text(ct, group.id, "charlie text").await;
    assert_eq!(
        srv.delete(
            admt,
            &format!("/api/v1/chats/{}/messages/{}", group.id, charlie_msg.id)
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn attachment_orphan_gc_deletes_row_before_unlink(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(RecordingEvents::default()),
    )
    .await;

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let at = &alice.tokens.access_token;
    let dm = srv.create_dm_ok(at, bob.user.id).await;

    let old_orphan: AttachmentDto = srv
        .upload(
            at,
            dm.id,
            "file",
            "old.bin",
            "application/octet-stream",
            b"gc".to_vec(),
        )
        .await
        .json()
        .await
        .expect("old");
    let fresh_orphan: AttachmentDto = srv
        .upload(
            at,
            dm.id,
            "file",
            "fresh.bin",
            "application/octet-stream",
            b"gc".to_vec(),
        )
        .await
        .json()
        .await
        .expect("fresh");
    let linked: AttachmentDto = srv
        .upload(
            at,
            dm.id,
            "file",
            "linked.bin",
            "application/octet-stream",
            b"gc".to_vec(),
        )
        .await
        .json()
        .await
        .expect("linked");

    assert_eq!(
        srv.send_msg(at, dm.id, "keep me", None, vec![linked.id])
            .await
            .status(),
        StatusCode::CREATED
    );

    let mut rels = Vec::new();
    for id in [old_orphan.id, fresh_orphan.id, linked.id] {
        let rel: String =
            sqlx::query_scalar("SELECT storage_rel_path FROM attachments WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("rel");
        assert!(srv.storage_dir.join(&rel).exists());
        rels.push(rel);
    }

    sqlx::query("UPDATE attachments SET orphan_since = now() - interval '2 hours' WHERE id = $1")
        .bind(old_orphan.id)
        .execute(&pool)
        .await
        .expect("age orphan");

    assert_eq!(
        run_orphan_gc_once(&pool, &srv.storage_dir)
            .await
            .expect("gc"),
        1
    );

    let old_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM attachments WHERE id = $1)")
            .bind(old_orphan.id)
            .fetch_one(&pool)
            .await
            .expect("exists");
    assert!(!old_exists);
    assert!(!srv.storage_dir.join(&rels[0]).exists());
    assert!(srv.storage_dir.join(&rels[1]).exists());
    assert!(srv.storage_dir.join(&rels[2]).exists());

    sqlx::query(
        "INSERT INTO chat_events (chat_id, event_seq, event_type, payload, created_at) \
         VALUES ($1, 9999, 'test_old', '{}'::jsonb, now() - interval '8 days')",
    )
    .bind(dm.id)
    .execute(&pool)
    .await
    .expect("insert old event");
    assert_eq!(prune_old_chat_events_once(&pool).await.expect("prune"), 1);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn read_receipt_clamped_and_pagination_before_after_around_seq(pool: PgPool) {
    let events = Arc::new(RecordingEvents::default());
    let srv = spawn_server(
        pool.clone(),
        Arc::new(NoopLiveKitClient::healthy()),
        events.clone(),
    )
    .await;

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let (at, bt) = (&alice.tokens.access_token, &bob.tokens.access_token);
    let dm = srv.create_dm_ok(at, bob.user.id).await;

    for i in 1..=7 {
        srv.send_text(at, dm.id, &format!("message-{i}")).await;
    }
    for i in 8..=10 {
        srv.send_text(bt, dm.id, &format!("message-{i}")).await;
    }

    let chats: Vec<ChatDto> = srv
        .get(at, "/api/v1/chats")
        .await
        .json()
        .await
        .expect("chats");
    assert_eq!(chats[0].unread_count, 3);

    let r1: MarkReadResponse = srv
        .post_json(
            at,
            &format!("/api/v1/chats/{}/read", dm.id),
            &MarkReadRequest { last_read_seq: 999 },
        )
        .await
        .json()
        .await
        .expect("r1");
    assert_eq!((r1.last_read_seq, r1.unread_count), (10, 0));

    let r2: MarkReadResponse = srv
        .post_json(
            at,
            &format!("/api/v1/chats/{}/read", dm.id),
            &MarkReadRequest { last_read_seq: 2 },
        )
        .await
        .json()
        .await
        .expect("r2");
    assert_eq!(r2.last_read_seq, 10);

    assert!(
        events
            .user_events
            .lock()
            .expect("lock")
            .iter()
            .any(|(uid, f)| {
                *uid == alice.user.id
                    && matches!(
                        f,
                        ServerWsFrame::ReadReceipt { chat_id, last_read_seq: 10, unread_count: 0 }
                        if *chat_id == dm.id
                    )
            })
    );

    let muted: ChatDto = srv
        .patch_json(
            at,
            &format!("/api/v1/chats/{}/mute", dm.id),
            &MuteChatRequest {
                muted_until: Some(Utc::now() + Duration::hours(2)),
            },
        )
        .await
        .json()
        .await
        .expect("muted");
    assert!(muted.muted_until.is_some());

    let seqs = |p: &MessagesPageResponse| p.messages.iter().map(|m| m.seq).collect::<Vec<_>>();

    let latest: MessagesPageResponse = srv
        .get(at, &format!("/api/v1/chats/{}/messages?limit=3", dm.id))
        .await
        .json()
        .await
        .expect("latest");
    assert_eq!(seqs(&latest), vec![8, 9, 10]);
    assert_eq!(
        (latest.has_more_before, latest.has_more_after),
        (true, false)
    );

    let before: MessagesPageResponse = srv
        .get(
            at,
            &format!("/api/v1/chats/{}/messages?before_seq=8&limit=3", dm.id),
        )
        .await
        .json()
        .await
        .expect("before");
    assert_eq!(seqs(&before), vec![5, 6, 7]);
    assert_eq!(
        (before.has_more_before, before.has_more_after),
        (true, true)
    );

    let after: MessagesPageResponse = srv
        .get(
            at,
            &format!("/api/v1/chats/{}/messages?after_seq=5&limit=3", dm.id),
        )
        .await
        .json()
        .await
        .expect("after");
    assert_eq!(seqs(&after), vec![6, 7, 8]);
    assert_eq!((after.has_more_before, after.has_more_after), (true, true));

    let around: MessagesPageResponse = srv
        .get(
            at,
            &format!("/api/v1/chats/{}/messages?around_seq=5&limit=5", dm.id),
        )
        .await
        .json()
        .await
        .expect("around");
    assert_eq!(seqs(&around), vec![3, 4, 5, 6, 7]);
    assert_eq!(
        (around.has_more_before, around.has_more_after),
        (true, true)
    );

    assert_eq!(
        srv.get(
            at,
            &format!("/api/v1/chats/{}/messages?before_seq=5&after_seq=2", dm.id)
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    let search: SearchMessagesResponse = srv
        .get(at, &format!("/api/v1/chats/{}/search?q=message-5", dm.id))
        .await
        .json()
        .await
        .expect("search");
    assert_eq!(search.messages.len(), 1);
    assert_eq!(search.messages[0].seq, 5);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn webp_lossy_and_alpha_lossless_streaming_and_dynamic_limit(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(RecordingEvents::default()),
    )
    .await;

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let at = &alice.tokens.access_token;
    let dm = srv.create_dm_ok(at, bob.user.id).await;

    // 1. Opaque PNG -> lossy WebP (VP8 ) + ThumbHash.
    let opaque_png = make_minimal_png(32, 24, false, [200, 100, 50, 255]);
    let opaque_resp = srv
        .upload(at, dm.id, "image", "photo.png", "image/png", opaque_png)
        .await;
    assert_eq!(opaque_resp.status(), StatusCode::CREATED);
    let opaque_att: AttachmentDto = opaque_resp.json().await.expect("opaque");
    assert_eq!(
        (opaque_att.kind, opaque_att.mime_type.as_str()),
        (AttachmentKind::Image, "image/webp")
    );
    assert_eq!((opaque_att.width, opaque_att.height), (Some(32), Some(24)));
    assert!(opaque_att.thumbhash.as_ref().is_some_and(|t| !t.is_empty()));

    let opaque_bytes = srv
        .get(at, &format!("/api/v1/attachments/{}", opaque_att.id))
        .await
        .bytes()
        .await
        .expect("bytes");
    assert_eq!(
        (
            &opaque_bytes[0..4],
            &opaque_bytes[8..12],
            &opaque_bytes[12..16]
        ),
        (&b"RIFF"[..], &b"WEBP"[..], &b"VP8 "[..])
    );

    // 2. Transparent RGBA PNG -> lossless WebP (VP8L) + ThumbHash.
    let alpha_png = make_minimal_png(32, 24, true, [50, 150, 220, 128]);
    let alpha_att: AttachmentDto = srv
        .upload(at, dm.id, "image", "sticker.png", "image/png", alpha_png)
        .await
        .json()
        .await
        .expect("alpha");
    let alpha_bytes = srv
        .get(at, &format!("/api/v1/attachments/{}", alpha_att.id))
        .await
        .bytes()
        .await
        .expect("bytes");
    assert_eq!(
        (
            &alpha_bytes[0..4],
            &alpha_bytes[8..12],
            &alpha_bytes[12..16]
        ),
        (&b"RIFF"[..], &b"WEBP"[..], &b"VP8L"[..])
    );

    // 3. Invalid magic bytes for mode=image -> 400.
    assert_eq!(
        srv.upload(
            at,
            dm.id,
            "image",
            "fake.png",
            "image/png",
            b"not an image".to_vec()
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // 4. Dynamic `server_settings.max_attachment_bytes` on streaming upload (>1 MiB works).
    let payload_1_5_mib = vec![0x42u8; 1_572_864];
    sqlx::query("UPDATE server_settings SET max_attachment_bytes = 1048576 WHERE id = 1")
        .execute(&pool)
        .await
        .expect("set 1 MiB");
    assert_eq!(
        srv.upload(
            at,
            dm.id,
            "file",
            "big.bin",
            "application/octet-stream",
            payload_1_5_mib.clone()
        )
        .await
        .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );

    sqlx::query("UPDATE server_settings SET max_attachment_bytes = 4194304 WHERE id = 1")
        .execute(&pool)
        .await
        .expect("set 4 MiB");
    assert_eq!(
        srv.upload(
            at,
            dm.id,
            "file",
            "big.bin",
            "application/octet-stream",
            payload_1_5_mib
        )
        .await
        .status(),
        StatusCode::CREATED
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn reactions_emoji_limit_and_negative_inputs(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        Arc::new(NoopLiveKitClient::healthy()),
        Arc::new(RecordingEvents::default()),
    )
    .await;

    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let (at, bt) = (&alice.tokens.access_token, &bob.tokens.access_token);
    let dm = srv.create_dm_ok(at, bob.user.id).await;

    assert_eq!(
        srv.send_msg(at, dm.id, "   \t\n ", None, Vec::new())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );

    let sanitized: AttachmentDto = srv
        .upload(
            at,
            dm.id,
            "file",
            "../../../etc/passwd",
            "application/octet-stream",
            b"ok".to_vec(),
        )
        .await
        .json()
        .await
        .expect("sanitized");
    assert_eq!(sanitized.original_filename, "passwd");
    assert_eq!(
        srv.upload(
            at,
            dm.id,
            "file",
            "../../..",
            "application/octet-stream",
            b"ok".to_vec()
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    let msg = srv.send_text(at, dm.id, "react here").await;

    for bad in ["not-emoji", "😀😀"] {
        assert_eq!(
            srv.react_put(at, dm.id, msg.id, bad).await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    let emojis = [
        "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂", "🙂", "🙃", "😉", "😊", "😇", "🥰", "😍",
        "🤩", "😘", "😗", "😚", "😙",
    ];
    for emoji in emojis {
        assert_eq!(
            srv.react_put(at, dm.id, msg.id, emoji).await.status(),
            StatusCode::NO_CONTENT
        );
    }

    assert_eq!(
        srv.react_put(at, dm.id, msg.id, "🔥").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.react_put(bt, dm.id, msg.id, "😀").await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        srv.react_del(at, dm.id, msg.id, "😃").await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        srv.react_put(at, dm.id, msg.id, "🔥").await.status(),
        StatusCode::NO_CONTENT
    );
}
