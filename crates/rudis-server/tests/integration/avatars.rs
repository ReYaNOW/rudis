//! Integration tests for user avatars (`PUT /api/v1/me/avatar`, `DELETE /api/v1/me/avatar`,
//! `GET /api/v1/users/{user_id}/avatar`, ETag/304, cleanup, and DTO propagation).
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test avatars -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::future::BoxFuture;
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use rudis_media::{AVATAR_MAX_DIM, decode_image_premul};
use rudis_proto::{
    AuthResponse, ChatDto, CreateDmRequest, RegisterRequest, ServerWsFrame, UserDto, UserSummaryDto,
};
use rudis_server::config::{EventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::routes_avatars::MAX_AVATAR_UPLOAD_BYTES;
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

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

struct CountingEventHub {
    global_events: Arc<AtomicUsize>,
}

impl EventHub for CountingEventHub {
    fn publish_chat_event(&self, _chat_id: Uuid, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn publish_user_event(&self, _user_id: Uuid, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn publish_global(&self, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        self.global_events.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn add_chat_member(&self, _chat_id: Uuid, _user_id: Uuid) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn remove_chat_member(&self, _chat_id: Uuid, _user_id: Uuid) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn revoke_sessions(&self, _user_id: Uuid, _session_ids: Vec<Uuid>) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct TestServer {
    base_url: String,
    client: Client,
    static_invite: String,
    storage_dir: PathBuf,
    global_events: Arc<AtomicUsize>,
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

    async fn put_avatar(
        &self,
        token: &str,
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
            .put(self.url("/api/v1/me/avatar"))
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await
            .expect("PUT avatar")
    }

    async fn delete(&self, token: &str, path: &str) -> Response {
        self.client
            .delete(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("DELETE")
    }

    async fn register(&self, username: &str, display_name: &str) -> AuthResponse {
        let resp = self
            .client
            .post(self.url("/api/v1/auth/register"))
            .json(&RegisterRequest {
                username: username.to_owned(),
                display_name: display_name.to_owned(),
                password: "password-123456".to_owned(),
                device_label: "test".to_owned(),
                invite_code: Some(self.static_invite.clone()),
            })
            .send()
            .await
            .expect("register");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("auth json")
    }

    async fn create_dm(&self, token: &str, peer_user_id: Uuid) -> ChatDto {
        let resp = self
            .post_json(token, "/api/v1/chats/dm", &CreateDmRequest { peer_user_id })
            .await;
        assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK);
        resp.json().await.expect("dm json")
    }
}

async fn spawn_server(pool: PgPool) -> TestServer {
    init_crypto_provider();
    let storage_dir = std::env::temp_dir().join(format!("rudis-test-avatars-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&storage_dir).expect("create storage dir");

    let mut cfg = ServerConfig::for_test([0x5Au8; 32], Vec::new());
    cfg.storage_dir = storage_dir.clone();

    let global_events = Arc::new(AtomicUsize::new(0));
    let state = AppState::new(
        pool.clone(),
        cfg,
        Arc::new(NoopLiveKitClient { healthy: true }),
        Arc::new(CountingEventHub {
            global_events: global_events.clone(),
        }),
    )
    .expect("app state");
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
        global_events,
    }
}

async fn fetch_avatar_rel_path(pool: &PgPool, user_id: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT avatar_rel_path FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("query avatar_rel_path")
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn avatar_upload_serve_etag_replace_delete_and_listings(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let alice = srv.register("alice_ava", "Alice").await;
    let bob = srv.register("bob_ava", "Bob").await;
    let at = &alice.tokens.access_token;
    let bt = &bob.tokens.access_token;

    assert!(alice.user.avatar_hash.is_none());
    let _dm = srv.create_dm(at, bob.user.id).await;

    // 1. Upload rectangular 400x300 PNG -> center-cropped & resized square WebP <= 256.
    let rect_png = make_minimal_png(400, 300, false, [200, 90, 40, 255]);
    let put_resp = srv
        .put_avatar(at, "avatar.png", "image/png", rect_png.clone())
        .await;
    assert_eq!(put_resp.status(), StatusCode::OK);
    let updated: UserDto = put_resp.json().await.expect("user json");
    let hash1 = updated
        .avatar_hash
        .clone()
        .expect("avatar_hash must be set");
    assert_eq!(hash1.len(), 64);

    let rel1 = fetch_avatar_rel_path(&pool, alice.user.id)
        .await
        .expect("avatar_rel_path must be set");
    let expected_prefix1 = format!("avatars/{}_{}_", alice.user.id, &hash1[..16]);
    assert!(
        rel1.starts_with(&expected_prefix1) && rel1.ends_with(".webp"),
        "unexpected avatar_rel_path: {rel1}"
    );
    let file1 = srv.storage_dir.join(&rel1);
    assert!(file1.exists(), "first avatar file must exist on disk");
    let events_after_put1 = srv.global_events.load(Ordering::SeqCst);
    assert_eq!(events_after_put1, 1);

    // 2. GET /api/v1/users/{id}/avatar -> 200 WebP + ETag, decoded square <= 256.
    let avatar_path = format!("/api/v1/users/{}/avatar", alice.user.id);
    let get_resp = srv.get(bt, &avatar_path).await;
    assert_eq!(get_resp.status(), StatusCode::OK);
    assert_eq!(
        get_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/webp")
    );
    let expected_etag = format!("\"{hash1}\"");
    assert_eq!(
        get_resp.headers().get(ETAG).and_then(|v| v.to_str().ok()),
        Some(expected_etag.as_str())
    );
    assert_eq!(
        get_resp
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=86400")
    );
    let webp_bytes = get_resp.bytes().await.expect("avatar bytes");
    assert_eq!(
        (&webp_bytes[0..4], &webp_bytes[8..12]),
        (&b"RIFF"[..], &b"WEBP"[..])
    );
    let decoded = decode_image_premul(&webp_bytes, 1024, 1024 * 1024).expect("decode webp");
    assert_eq!(decoded.w, decoded.h);
    assert!(decoded.w <= AVATAR_MAX_DIM);
    assert_eq!(decoded.w, AVATAR_MAX_DIM);

    // 3. Conditional GET with matching If-None-Match -> 304 Not Modified + ETag.
    let cond_resp = srv
        .client
        .get(srv.url(&avatar_path))
        .bearer_auth(bt)
        .header(IF_NONE_MATCH, &expected_etag)
        .send()
        .await
        .expect("conditional GET");
    assert_eq!(cond_resp.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        cond_resp.headers().get(ETAG).and_then(|v| v.to_str().ok()),
        Some(expected_etag.as_str())
    );

    // 4. GET /api/v1/users and GET /api/v1/chats propagate avatar_hash.
    let users: Vec<UserSummaryDto> = srv
        .get(bt, "/api/v1/users")
        .await
        .json()
        .await
        .expect("users json");
    let alice_summary = users
        .iter()
        .find(|u| u.id == alice.user.id)
        .expect("alice in users");
    assert_eq!(alice_summary.avatar_hash.as_deref(), Some(hash1.as_str()));

    let chats: Vec<ChatDto> = srv
        .get(bt, "/api/v1/chats")
        .await
        .json()
        .await
        .expect("chats json");
    let dm_member = chats
        .iter()
        .flat_map(|c| c.members.iter())
        .find(|m| m.user_id == alice.user.id)
        .expect("alice in chat members");
    assert_eq!(dm_member.avatar_hash.as_deref(), Some(hash1.as_str()));

    // 4b. Re-uploading the exact same image writes a new unique filename and deletes the old one.
    let put_same = srv
        .put_avatar(at, "avatar_same.png", "image/png", rect_png)
        .await;
    assert_eq!(put_same.status(), StatusCode::OK);
    let updated_same: UserDto = put_same.json().await.expect("same user json");
    assert_eq!(updated_same.avatar_hash.as_deref(), Some(hash1.as_str()));
    let rel_same = fetch_avatar_rel_path(&pool, alice.user.id)
        .await
        .expect("re-uploaded avatar_rel_path must be set");
    assert_ne!(
        rel_same, rel1,
        "re-upload must allocate a unique upload_id suffix"
    );
    assert!(
        rel_same.starts_with(&expected_prefix1) && rel_same.ends_with(".webp"),
        "unexpected re-upload avatar_rel_path: {rel_same}"
    );
    let file_same = srv.storage_dir.join(&rel_same);
    assert!(!file1.exists(), "previous avatar file must be removed");
    assert!(file_same.exists(), "re-uploaded avatar file must exist");
    let get_same = srv.get(bt, &avatar_path).await;
    assert_eq!(get_same.status(), StatusCode::OK);
    assert_eq!(srv.global_events.load(Ordering::SeqCst), 2);

    // 5. Second PUT replaces avatar_hash and removes old file from disk.
    let png2 = make_minimal_png(128, 128, true, [20, 160, 220, 180]);
    let put2 = srv.put_avatar(at, "avatar2.png", "image/png", png2).await;
    assert_eq!(put2.status(), StatusCode::OK);
    let updated2: UserDto = put2.json().await.expect("user2 json");
    let hash2 = updated2
        .avatar_hash
        .clone()
        .expect("second avatar_hash must be set");
    assert_ne!(hash2, hash1);

    let rel2 = fetch_avatar_rel_path(&pool, alice.user.id)
        .await
        .expect("second avatar_rel_path must be set");
    let expected_prefix2 = format!("avatars/{}_{}_", alice.user.id, &hash2[..16]);
    assert!(
        rel2.starts_with(&expected_prefix2) && rel2.ends_with(".webp"),
        "unexpected second avatar_rel_path: {rel2}"
    );
    let file2 = srv.storage_dir.join(&rel2);
    assert!(!file_same.exists(), "old avatar file must be removed");
    assert!(file2.exists(), "new avatar file must exist");
    assert_eq!(srv.global_events.load(Ordering::SeqCst), 3);

    // 6. DELETE /api/v1/me/avatar clears avatar_hash, removes file, and GET returns 404.
    let del_resp = srv.delete(at, "/api/v1/me/avatar").await;
    assert_eq!(del_resp.status(), StatusCode::OK);
    let cleared: UserDto = del_resp.json().await.expect("cleared user json");
    assert!(cleared.avatar_hash.is_none());
    assert!(!file2.exists(), "avatar file must be removed on delete");
    assert!(fetch_avatar_rel_path(&pool, alice.user.id).await.is_none());
    assert_eq!(srv.global_events.load(Ordering::SeqCst), 4);

    // 7. Repeat DELETE when avatar is already NULL is a no-op (no broadcast).
    let del_again = srv.delete(at, "/api/v1/me/avatar").await;
    assert_eq!(del_again.status(), StatusCode::OK);
    let cleared_again: UserDto = del_again.json().await.expect("repeat delete json");
    assert!(cleared_again.avatar_hash.is_none());
    assert_eq!(
        srv.global_events.load(Ordering::SeqCst),
        4,
        "repeat DELETE on NULL avatar must not broadcast user_updated"
    );

    let after_del = srv.get(bt, &avatar_path).await;
    assert_eq!(after_del.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn avatar_negative_cases(pool: PgPool) {
    let srv = spawn_server(pool).await;
    let alice = srv.register("alice_neg", "Alice").await;
    let at = &alice.tokens.access_token;

    // 1. Garbage bytes -> 4xx.
    let bad_resp = srv
        .put_avatar(at, "bad.png", "image/png", b"not a valid image".to_vec())
        .await;
    assert!(bad_resp.status().is_client_error());

    // 2. Empty file -> 4xx.
    let empty_resp = srv
        .put_avatar(at, "empty.png", "image/png", Vec::new())
        .await;
    assert!(empty_resp.status().is_client_error());

    // 3. Oversized file (> 8 MiB) -> 413 Payload Too Large.
    let oversized = vec![0x42u8; (MAX_AVATAR_UPLOAD_BYTES as usize) + 1];
    let big_resp = srv.put_avatar(at, "huge.png", "image/png", oversized).await;
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 3b. Oversized non-file multipart field (> 8 MiB + 256 KiB) -> 413 Payload Too Large.
    let oversized_junk = vec![0x41u8; (MAX_AVATAR_UPLOAD_BYTES as usize) + 300 * 1024];
    let junk_form = Form::new().part("notes", Part::bytes(oversized_junk));
    let junk_resp = srv
        .client
        .put(srv.url("/api/v1/me/avatar"))
        .bearer_auth(at)
        .multipart(junk_form)
        .send()
        .await
        .expect("oversized non-file PUT");
    assert_eq!(junk_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 4. Unauthenticated GET -> 401 Unauthorized.
    let unauth_resp = srv
        .client
        .get(srv.url(&format!("/api/v1/users/{}/avatar", alice.user.id)))
        .send()
        .await
        .expect("unauth GET");
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

    // 5. Non-existent user -> 404 Not Found.
    let missing_resp = srv
        .get(at, &format!("/api/v1/users/{}/avatar", Uuid::new_v4()))
        .await;
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

    // 6. Existing user without avatar -> 404 Not Found.
    let no_avatar_resp = srv
        .get(at, &format!("/api/v1/users/{}/avatar", alice.user.id))
        .await;
    assert_eq!(no_avatar_resp.status(), StatusCode::NOT_FOUND);
}
