//! Integration tests for GIF catalog (Klipy proxy), categories, media proxy,
//! favorites CRUD & deduplication, GIF import, and Sticker catalog/proxy/import.
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test gifs -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AddFavoriteGifRequest, AttachmentDto, AttachmentKind, AuthResponse, ChatDto, CreateDmRequest,
    FavoriteGifDto, GifCategoriesResponse, GifSearchResponse, ImportGifRequest,
    ImportStickerRequest, MessageDto, RegisterRequest, SendMessageRequest, StickerSearchResponse,
};
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use serde_json::json;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

/// Minimal valid 1x1 red GIF89a image (35 bytes).
const MINIMAL_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0xFF, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44,
    0x01, 0x00, 0x3B,
];

/// Minimal valid 1x1 blue GIF89a image (distinct SHA-256 from `MINIMAL_GIF`).
const MINIMAL_GIF_BLUE: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0xFF,
    0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44,
    0x01, 0x00, 0x3B,
];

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

async fn spawn_server(
    pool: PgPool,
    klipy_api_key: Option<String>,
    klipy_base_url: Option<String>,
    klipy_allowed_hosts: Vec<String>,
    klipy_allow_insecure_http: bool,
) -> TestServer {
    init_crypto_provider();
    let storage_dir = std::env::temp_dir().join(format!("rudis-test-gifs-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&storage_dir).expect("create storage dir");

    let mut cfg = ServerConfig::for_test([0x4Bu8; 32], Vec::new());
    cfg.storage_dir = storage_dir.clone();
    cfg.klipy_api_key = klipy_api_key;
    if let Some(base) = klipy_base_url {
        cfg.klipy_base_url = base;
    }
    cfg.klipy_allowed_hosts = klipy_allowed_hosts;
    cfg.klipy_allow_insecure_http = klipy_allow_insecure_http;

    let state = AppState::new(
        pool.clone(),
        cfg,
        Arc::new(NoopLiveKitClient { healthy: true }),
        Arc::new(NoopEventHub),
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
    }
}

#[derive(Clone)]
struct MockKlipyState {
    base_url: String,
    trending_hits: Arc<AtomicUsize>,
    search_hits: Arc<AtomicUsize>,
    categories_hits: Arc<AtomicUsize>,
    stickers_trending_hits: Arc<AtomicUsize>,
    stickers_search_hits: Arc<AtomicUsize>,
    media_hits: Arc<AtomicUsize>,
}

async fn spawn_mock_klipy() -> MockKlipyState {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let state = MockKlipyState {
        base_url: format!("http://{addr}"),
        trending_hits: Arc::new(AtomicUsize::new(0)),
        search_hits: Arc::new(AtomicUsize::new(0)),
        categories_hits: Arc::new(AtomicUsize::new(0)),
        stickers_trending_hits: Arc::new(AtomicUsize::new(0)),
        stickers_search_hits: Arc::new(AtomicUsize::new(0)),
        media_hits: Arc::new(AtomicUsize::new(0)),
    };

    let app = Router::new()
        .route(
            "/api/v1/test-key/gifs/trending",
            get(|State(st): State<MockKlipyState>| async move {
                st.trending_hits.fetch_add(1, Ordering::SeqCst);
                let media_url = format!("{}/media/cat.gif", st.base_url);
                Json(json!({
                    "result": true,
                    "data": {
                        "current_page": 1,
                        "has_next": true,
                        "data": [
                            {
                                "id": "cat-1",
                                "title": "Trending Cat",
                                "file": {
                                    "sm": { "gif": { "url": media_url, "width": 1, "height": 1 } },
                                    "md": { "gif": { "url": media_url, "width": 1, "height": 1 } }
                                }
                            }
                        ]
                    }
                }))
            }),
        )
        .route(
            "/api/v1/test-key/gifs/search",
            get(|State(st): State<MockKlipyState>| async move {
                st.search_hits.fetch_add(1, Ordering::SeqCst);
                let media_url = format!("{}/media/dog.gif", st.base_url);
                Json(json!({
                    "result": true,
                    "data": {
                        "current_page": 1,
                        "has_next": false,
                        "data": [
                            {
                                "id": "dog-1",
                                "title": "Happy Dog",
                                "file": {
                                    "gif": media_url
                                },
                                "file_meta": {
                                    "gif": { "width": 1, "height": 1 }
                                }
                            }
                        ]
                    }
                }))
            }),
        )
        .route(
            "/api/v1/test-key/gifs/categories",
            get(|State(st): State<MockKlipyState>| async move {
                st.categories_hits.fetch_add(1, Ordering::SeqCst);
                let preview = format!("{}/media/cat.gif", st.base_url);
                Json(json!({
                    "result": true,
                    "data": {
                        "locale": "ru_RU",
                        "categories": [
                            {
                                "category": "Реакции",
                                "query": "reactions",
                                "preview_url": preview
                            },
                            {
                                "category": "Котики",
                                "query": "cats",
                                "preview_url": preview
                            }
                        ]
                    }
                }))
            }),
        )
        .route(
            "/api/v1/test-key/stickers/trending",
            get(|State(st): State<MockKlipyState>| async move {
                st.stickers_trending_hits.fetch_add(1, Ordering::SeqCst);
                let gif_url = format!("{}/media/sticker.gif", st.base_url);
                let png_url = format!("{}/media/sticker.png", st.base_url);
                Json(json!({
                    "result": true,
                    "data": {
                        "current_page": 1,
                        "has_next": true,
                        "data": [
                            {
                                "id": "stk-gif-1",
                                "title": "Animated Wave",
                                "file": {
                                    "sm": { "gif": { "url": gif_url, "width": 1, "height": 1 } },
                                    "md": { "gif": { "url": gif_url, "width": 1, "height": 1 } }
                                }
                            },
                            {
                                "id": "stk-png-1",
                                "title": "Alpha Star",
                                "file": {
                                    "sm": { "png": { "url": png_url, "width": 16, "height": 16 } },
                                    "md": { "png": { "url": png_url, "width": 16, "height": 16 } }
                                }
                            },
                            {
                                "id": "ad-stk",
                                "type": "ad",
                                "title": "Ad",
                                "file": {
                                    "md": { "png": { "url": png_url, "width": 16, "height": 16 } }
                                }
                            }
                        ]
                    }
                }))
            }),
        )
        .route(
            "/api/v1/test-key/stickers/search",
            get(|State(st): State<MockKlipyState>| async move {
                st.stickers_search_hits.fetch_add(1, Ordering::SeqCst);
                let png_url = format!("{}/media/sticker.png", st.base_url);
                Json(json!({
                    "result": true,
                    "data": {
                        "current_page": 1,
                        "has_next": false,
                        "data": [
                            {
                                "id": "stk-search-1",
                                "title": "Star Sticker",
                                "file": {
                                    "md": { "png": { "url": png_url, "width": 16, "height": 16 } }
                                }
                            }
                        ]
                    }
                }))
            }),
        )
        .route(
            "/media/evil.svg",
            get(|| async move {
                (
                    [(CONTENT_TYPE, "image/svg+xml")],
                    b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
                )
                    .into_response()
            }),
        )
        .route(
            "/media/blue.gif",
            get(|State(st): State<MockKlipyState>| async move {
                st.media_hits.fetch_add(1, Ordering::SeqCst);
                ([(CONTENT_TYPE, "image/gif")], MINIMAL_GIF_BLUE.to_vec()).into_response()
            }),
        )
        .route(
            "/media/sticker.png",
            get(|State(st): State<MockKlipyState>| async move {
                st.media_hits.fetch_add(1, Ordering::SeqCst);
                let png = make_minimal_png(16, 16, true, [40, 180, 240, 128]);
                ([(CONTENT_TYPE, "image/png")], png).into_response()
            }),
        )
        .route(
            "/media/{name}",
            get(|State(st): State<MockKlipyState>| async move {
                st.media_hits.fetch_add(1, Ordering::SeqCst);
                ([(CONTENT_TYPE, "image/gif")], MINIMAL_GIF.to_vec()).into_response()
            }),
        )
        .with_state(state.clone());

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    state
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn gifs_unconfigured_returns_configured_false(pool: PgPool) {
    let srv = spawn_server(pool, None, None, vec!["klipy.com".to_owned()], false).await;
    let alice = srv.register("alice_unconf", "Alice").await;

    let resp = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/trending")
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: GifSearchResponse = resp.json().await.expect("trending json");
    assert!(!body.configured);
    assert!(body.items.is_empty());

    let resp = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/search?q=cat")
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: GifSearchResponse = resp.json().await.expect("search json");
    assert!(!body.configured);
    assert!(body.items.is_empty());

    let resp = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/categories")
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: GifCategoriesResponse = resp.json().await.expect("categories json");
    assert!(!body.configured);
    assert!(body.categories.is_empty());

    let resp = srv
        .get(&alice.tokens.access_token, "/api/v1/stickers/trending")
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: StickerSearchResponse = resp.json().await.expect("stickers trending json");
    assert!(!body.configured);
    assert!(body.items.is_empty());

    let resp = srv
        .get(&alice.tokens.access_token, "/api/v1/stickers/search?q=star")
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: StickerSearchResponse = resp.json().await.expect("stickers search json");
    assert!(!body.configured);
    assert!(body.items.is_empty());
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn gifs_klipy_catalog_cache_proxy_import_and_send(pool: PgPool) {
    let mock = spawn_mock_klipy().await;
    let srv = spawn_server(
        pool,
        Some("test-key".to_owned()),
        Some(mock.base_url.clone()),
        vec!["127.0.0.1".to_owned(), "klipy.com".to_owned()],
        true,
    )
    .await;

    let alice = srv.register("alice_gif", "Alice").await;
    let bob = srv.register("bob_gif", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // 1. Trending + cache hit on second call.
    let resp1 = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/gifs/trending?page=1&per_page=24&locale=ru_RU",
        )
        .await;
    assert_eq!(resp1.status(), StatusCode::OK);
    let trending: GifSearchResponse = resp1.json().await.expect("trending json");
    assert!(trending.configured);
    assert!(trending.has_next);
    assert_eq!(trending.next_page, 2);
    assert_eq!(trending.items.len(), 1);
    assert_eq!(trending.items[0].id, "cat-1");

    let resp2 = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/gifs/trending?page=1&per_page=24&locale=ru_RU",
        )
        .await;
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(mock.trending_hits.load(Ordering::SeqCst), 1);

    // 2. Search + cache hit.
    let s1 = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/search?q=dog")
        .await;
    assert_eq!(s1.status(), StatusCode::OK);
    let search: GifSearchResponse = s1.json().await.expect("search json");
    assert!(search.configured);
    assert_eq!(search.items.len(), 1);
    assert_eq!(search.items[0].id, "dog-1");
    assert_eq!(mock.search_hits.load(Ordering::SeqCst), 1);

    // 3. Proxy + byte cache hit.
    let media_url = &trending.items[0].gif_url;
    let encoded = url::form_urlencoded::byte_serialize(media_url.as_bytes()).collect::<String>();
    let p1 = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/gifs/proxy?url={encoded}"),
        )
        .await;
    assert_eq!(p1.status(), StatusCode::OK);
    assert_eq!(
        p1.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some("image/gif")
    );
    let bytes = p1.bytes().await.expect("proxy bytes");
    assert_eq!(bytes.as_ref(), MINIMAL_GIF);
    assert_eq!(mock.media_hits.load(Ordering::SeqCst), 1);

    let p2 = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/gifs/proxy?url={encoded}"),
        )
        .await;
    assert_eq!(p2.status(), StatusCode::OK);
    assert_eq!(mock.media_hits.load(Ordering::SeqCst), 1);

    // 4. Import GIF by URL into DM chat and send message with the attachment.
    let imp_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(media_url.clone()),
                attachment_id: None,
                title: Some("Trending Cat".to_owned()),
                gif_key: Some("klipy:cat-1".to_owned()),
            },
        )
        .await;
    assert_eq!(imp_resp.status(), StatusCode::CREATED);
    let att: AttachmentDto = imp_resp.json().await.expect("att json");
    assert_eq!(att.chat_id, dm.id);
    assert_eq!(att.kind, AttachmentKind::Image);
    assert_eq!(att.mime_type, "image/gif");
    assert_eq!(att.width, Some(1));
    assert_eq!(att.height, Some(1));
    assert!(att.sha256.as_ref().is_some_and(|s| s.len() == 64));
    assert_eq!(att.source_gif_key.as_deref(), Some("klipy:cat-1"));

    let msg_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: String::new(),
                reply_to_id: None,
                attachment_ids: vec![att.id],
            },
        )
        .await;
    assert_eq!(msg_resp.status(), StatusCode::CREATED);
    let msg: MessageDto = msg_resp.json().await.expect("msg json");
    assert_eq!(msg.attachments.len(), 1);
    assert_eq!(msg.attachments[0].id, att.id);
    assert_eq!(msg.attachments[0].sha256, att.sha256);
    assert_eq!(
        msg.attachments[0].source_gif_key.as_deref(),
        Some("klipy:cat-1")
    );

    // 5. Re-import by attachment_id into the same chat inherits source_gif_key.
    let reimp_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: None,
                attachment_id: Some(att.id),
                title: None,
                gif_key: None,
            },
        )
        .await;
    assert_eq!(reimp_resp.status(), StatusCode::CREATED);
    let att2: AttachmentDto = reimp_resp.json().await.expect("att2 json");
    assert_ne!(att2.id, att.id);
    assert_eq!(att2.mime_type, "image/gif");
    assert_eq!(att2.sha256, att.sha256);
    assert_eq!(att2.source_gif_key.as_deref(), Some("klipy:cat-1"));
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn gifs_categories_configured_and_cached(pool: PgPool) {
    let mock = spawn_mock_klipy().await;
    let srv = spawn_server(
        pool,
        Some("test-key".to_owned()),
        Some(mock.base_url.clone()),
        vec!["127.0.0.1".to_owned(), "klipy.com".to_owned()],
        true,
    )
    .await;

    let alice = srv.register("alice_cats", "Alice").await;

    let r1 = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/gifs/categories?locale=ru_RU",
        )
        .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let cats: GifCategoriesResponse = r1.json().await.expect("categories json");
    assert!(cats.configured);
    assert_eq!(cats.categories.len(), 2);
    assert_eq!(cats.categories[0].name, "Реакции");
    assert_eq!(cats.categories[0].query, "reactions");

    let r2 = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/gifs/categories?locale=ru_RU",
        )
        .await;
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(mock.categories_hits.load(Ordering::SeqCst), 1);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn gifs_favorites_crud_and_security(pool: PgPool) {
    let mock = spawn_mock_klipy().await;
    let srv = spawn_server(
        pool.clone(),
        Some("test-key".to_owned()),
        Some(mock.base_url.clone()),
        vec!["127.0.0.1".to_owned(), "klipy.com".to_owned()],
        true,
    )
    .await;

    let alice = srv.register("alice_fav", "Alice").await;
    let bob = srv.register("bob_fav", "Bob").await;
    let charlie = srv.register("charlie_fav", "Charlie").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // Import a distinct blue GIF into Alice+Bob DM so we have a separate attachment_id.
    let cat_url = format!("{}/media/cat.gif", mock.base_url);
    let blue_url = format!("{}/media/blue.gif", mock.base_url);
    let imp_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(blue_url.clone()),
                attachment_id: None,
                title: Some("Blue".to_owned()),
                gif_key: None,
            },
        )
        .await;
    assert_eq!(imp_resp.status(), StatusCode::CREATED);
    let att: AttachmentDto = imp_resp.json().await.expect("att json");

    // 1. Add Klipy GIF favorite (cat.gif).
    let fav1_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:cat-1".to_owned(),
                title: "Cat".to_owned(),
                attachment_id: None,
                gif_url: cat_url.clone(),
                preview_url: cat_url,
                width: 200,
                height: 150,
            },
        )
        .await;
    assert_eq!(fav1_resp.status(), StatusCode::CREATED);
    let fav1: FavoriteGifDto = fav1_resp.json().await.expect("fav1 json");
    assert_eq!(fav1.gif_key, "klipy:cat-1");

    // 2. Add attachment-backed GIF favorite (distinct blue.gif).
    let fav2_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: format!("att:{}", att.id),
                title: "Saved Blue".to_owned(),
                attachment_id: Some(att.id),
                gif_url: String::new(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(fav2_resp.status(), StatusCode::CREATED);

    // 3. List favorites returns both, newest first.
    let list_resp = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/favorites")
        .await;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let favs: Vec<FavoriteGifDto> = list_resp.json().await.expect("favs json");
    assert_eq!(favs.len(), 2);
    assert_eq!(favs[0].gif_key, format!("att:{}", att.id));
    assert_eq!(favs[0].gif_url, blue_url);
    assert!(favs[0].attachment_id.is_none());
    assert_eq!(favs[1].gif_key, "klipy:cat-1");

    // 4. Delete first favorite.
    let del_resp = srv
        .delete(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites/klipy:cat-1",
        )
        .await;
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    let list_after: Vec<FavoriteGifDto> = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/favorites")
        .await
        .json()
        .await
        .expect("favs after delete");
    assert_eq!(list_after.len(), 1);
    assert_eq!(list_after[0].gif_key, format!("att:{}", att.id));
    assert_eq!(list_after[0].gif_url, blue_url);
    assert!(list_after[0].attachment_id.is_none());

    // 5. Negative: disallowed URL rejected with 400.
    let bad_url_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "bad-url".to_owned(),
                title: "Evil".to_owned(),
                attachment_id: None,
                gif_url: "https://evil.com/x.gif".to_owned(),
                preview_url: String::new(),
                width: 100,
                height: 100,
            },
        )
        .await;
    assert_eq!(bad_url_resp.status(), StatusCode::BAD_REQUEST);

    // 6. Negative: Charlie (not in Alice+Bob DM) cannot favorite Alice's attachment.
    let forbidden_resp = srv
        .post_json(
            &charlie.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "stolen-att".to_owned(),
                title: "Stolen".to_owned(),
                attachment_id: Some(att.id),
                gif_url: String::new(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(forbidden_resp.status(), StatusCode::FORBIDDEN);

    // 7. Negative: proxy rejects image/svg+xml even from an allowlisted host.
    let svg_url = format!("{}/media/evil.svg", mock.base_url);
    let encoded_svg = url::form_urlencoded::byte_serialize(svg_url.as_bytes()).collect::<String>();
    let svg_resp = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/gifs/proxy?url={encoded_svg}"),
        )
        .await;
    assert_eq!(svg_resp.status(), StatusCode::BAD_REQUEST);

    // 8. Negative: non-GIF attachment_id is rejected in both import_gif and add_favorite_gif.
    let png_att_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO attachments \
            (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
             size_bytes, storage_rel_path, sha256, orphan_since) \
         VALUES ($1, $2, $3, NULL, 'image', 'photo.png', 'image/png', 16, 'dummy/photo.png', $4, now())",
    )
    .bind(png_att_id)
    .bind(dm.id)
    .bind(alice.user.id)
    .bind([0u8; 32].as_slice())
    .execute(&pool)
    .await
    .expect("insert non-gif attachment");

    let imp_non_gif = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: None,
                attachment_id: Some(png_att_id),
                title: None,
                gif_key: None,
            },
        )
        .await;
    assert_eq!(imp_non_gif.status(), StatusCode::BAD_REQUEST);

    let fav_non_gif = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: format!("att:{png_att_id}"),
                title: "Not a GIF".to_owned(),
                attachment_id: Some(png_att_id),
                gif_url: String::new(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(fav_non_gif.status(), StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn gifs_favorites_deduplication(pool: PgPool) {
    let mock = spawn_mock_klipy().await;
    let srv = spawn_server(
        pool.clone(),
        Some("test-key".to_owned()),
        Some(mock.base_url.clone()),
        vec!["127.0.0.1".to_owned(), "klipy.com".to_owned()],
        true,
    )
    .await;

    let alice = srv.register("alice_dedup", "Alice").await;
    let bob = srv.register("bob_dedup", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let cat_url = format!("{}/media/cat.gif", mock.base_url);

    // 1. Add from catalog -> import into chat -> star from chat => still 1 favorite.
    let fav_cat_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:cat-1".to_owned(),
                title: "Cat".to_owned(),
                attachment_id: None,
                gif_url: cat_url.clone(),
                preview_url: cat_url.clone(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(fav_cat_resp.status(), StatusCode::CREATED);

    let imp_cat: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(cat_url.clone()),
                attachment_id: None,
                title: Some("Cat".to_owned()),
                gif_key: Some("klipy:cat-1".to_owned()),
            },
        )
        .await
        .json()
        .await
        .expect("import cat");

    let star_chat_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: format!("att:{}", imp_cat.id),
                title: "Cat.gif".to_owned(),
                attachment_id: Some(imp_cat.id),
                gif_url: String::new(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(star_chat_resp.status(), StatusCode::CREATED);
    let merged: FavoriteGifDto = star_chat_resp.json().await.expect("merged fav");
    assert_eq!(merged.gif_key, "klipy:cat-1");
    assert!(
        merged.attachment_id.is_none(),
        "catalog-backed favorite must not bind an attachment_id FK"
    );
    assert_eq!(merged.content_sha256, imp_cat.sha256);
    assert_eq!(merged.gif_url, cat_url);

    // Deleting/GC-ing the orphan imported attachment must NOT cascade-delete the catalog favorite.
    sqlx::query("DELETE FROM attachments WHERE id = $1")
        .bind(imp_cat.id)
        .execute(&pool)
        .await
        .expect("delete orphan cat attachment");

    let favs1: Vec<FavoriteGifDto> = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/favorites")
        .await
        .json()
        .await
        .expect("favs1");
    assert_eq!(favs1.len(), 1);
    assert_eq!(favs1[0].gif_key, "klipy:cat-1");
    assert!(favs1[0].attachment_id.is_none());

    // 2. Re-adding the same GIF via an equivalent unnormalized URL -> still 1 favorite.
    let equiv_url = format!("{}/media/sub/../cat.gif", mock.base_url);
    let fav_equiv = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:cat-dup-url".to_owned(),
                title: "Cat Dup".to_owned(),
                attachment_id: None,
                gif_url: equiv_url,
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(fav_equiv.status(), StatusCode::CREATED);
    let favs2: Vec<FavoriteGifDto> = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/favorites")
        .await
        .json()
        .await
        .expect("favs2");
    assert_eq!(favs2.len(), 1);
    assert_eq!(favs2[0].gif_key, "klipy:cat-1");

    // 3. Two distinct attachment_ids with identical GIF bytes (blue.gif) -> 1 favorite for blue.
    let blue_url = format!("{}/media/blue.gif", mock.base_url);
    let att_b1: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(blue_url.clone()),
                attachment_id: None,
                title: Some("Blue 1".to_owned()),
                gif_key: None,
            },
        )
        .await
        .json()
        .await
        .expect("att b1");
    let att_b2: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(blue_url),
                attachment_id: None,
                title: Some("Blue 2".to_owned()),
                gif_key: None,
            },
        )
        .await
        .json()
        .await
        .expect("att b2");
    assert_ne!(att_b1.id, att_b2.id);
    assert_eq!(att_b1.sha256, att_b2.sha256);

    let r_b1 = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: format!("att:{}", att_b1.id),
                title: "Blue 1".to_owned(),
                attachment_id: Some(att_b1.id),
                gif_url: String::new(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(r_b1.status(), StatusCode::CREATED);

    let r_b2 = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: format!("att:{}", att_b2.id),
                title: "Blue 2".to_owned(),
                attachment_id: Some(att_b2.id),
                gif_url: String::new(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(r_b2.status(), StatusCode::CREATED);

    let favs3: Vec<FavoriteGifDto> = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/favorites")
        .await
        .json()
        .await
        .expect("favs3");
    assert_eq!(favs3.len(), 2);
    assert!(
        favs3.iter().all(|f| f.attachment_id.is_none()),
        "catalog-backed favorites inserted from imported attachments must not bind attachment_id"
    );

    // Deleting/GC-ing both orphan blue attachments must leave both catalog favorites intact.
    sqlx::query("DELETE FROM attachments WHERE id = ANY($1)")
        .bind(vec![att_b1.id, att_b2.id])
        .execute(&pool)
        .await
        .expect("delete orphan blue attachments");

    let favs_after_gc: Vec<FavoriteGifDto> = srv
        .get(&alice.tokens.access_token, "/api/v1/gifs/favorites")
        .await
        .json()
        .await
        .expect("favs after gc");
    assert_eq!(favs_after_gc.len(), 2);

    // 4. Pure local GIF attachment (no source_gif_url, empty gif_url) still binds attachment_id.
    let local_att_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO attachments \
            (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
             size_bytes, storage_rel_path, sha256, orphan_since) \
         VALUES ($1, $2, $3, NULL, 'image', 'local.gif', 'image/gif', 35, 'dummy/local.gif', $4, now())",
    )
    .bind(local_att_id)
    .bind(dm.id)
    .bind(alice.user.id)
    .bind([0xABu8; 32].as_slice())
    .execute(&pool)
    .await
    .expect("insert local gif attachment");

    let r_local = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: format!("att:{local_att_id}"),
                title: "Local GIF".to_owned(),
                attachment_id: Some(local_att_id),
                gif_url: String::new(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await;
    assert_eq!(r_local.status(), StatusCode::CREATED);
    let local_fav: FavoriteGifDto = r_local.json().await.expect("local fav");
    assert_eq!(local_fav.attachment_id, Some(local_att_id));
    assert!(local_fav.gif_url.is_empty());
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn stickers_trending_search_proxy_and_import(pool: PgPool) {
    let mock = spawn_mock_klipy().await;
    let srv = spawn_server(
        pool,
        Some("test-key".to_owned()),
        Some(mock.base_url.clone()),
        vec!["127.0.0.1".to_owned(), "klipy.com".to_owned()],
        true,
    )
    .await;

    let alice = srv.register("alice_stk", "Alice").await;
    let bob = srv.register("bob_stk", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // 1. Trending stickers (ad filtered out) + cache hit.
    let tr1 = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/stickers/trending?page=1&per_page=24&locale=ru_RU",
        )
        .await;
    assert_eq!(tr1.status(), StatusCode::OK);
    let trending: StickerSearchResponse = tr1.json().await.expect("stickers trending");
    assert!(trending.configured);
    assert!(trending.has_next);
    assert_eq!(trending.next_page, 2);
    assert_eq!(trending.items.len(), 2);
    assert_eq!(trending.items[0].id, "stk-gif-1");
    assert_eq!(trending.items[1].id, "stk-png-1");

    let tr2 = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/stickers/trending?page=1&per_page=24&locale=ru_RU",
        )
        .await;
    assert_eq!(tr2.status(), StatusCode::OK);
    assert_eq!(mock.stickers_trending_hits.load(Ordering::SeqCst), 1);

    // 2. Search stickers + cache hit.
    let sr1 = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/stickers/search?q=star&per_page=4",
        )
        .await;
    assert_eq!(sr1.status(), StatusCode::OK);
    let search: StickerSearchResponse = sr1.json().await.expect("stickers search");
    assert!(search.configured);
    assert_eq!(search.items.len(), 1);
    assert_eq!(search.items[0].id, "stk-search-1");
    assert_eq!(mock.stickers_search_hits.load(Ordering::SeqCst), 1);

    // 3. Proxy PNG sticker.
    let png_url = &trending.items[1].sticker_url;
    let encoded_png = url::form_urlencoded::byte_serialize(png_url.as_bytes()).collect::<String>();
    let px = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/stickers/proxy?url={encoded_png}"),
        )
        .await;
    assert_eq!(px.status(), StatusCode::OK);
    assert_eq!(
        px.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some("image/png")
    );

    // 4. Import GIF sticker -> stored as image/gif with sha256.
    let gif_url = &trending.items[0].sticker_url;
    let imp_gif_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/stickers/import", dm.id),
            &ImportStickerRequest {
                sticker_url: gif_url.clone(),
                title: Some("Animated Wave".to_owned()),
            },
        )
        .await;
    assert_eq!(imp_gif_resp.status(), StatusCode::CREATED);
    let gif_att: AttachmentDto = imp_gif_resp.json().await.expect("gif sticker att");
    assert_eq!(gif_att.kind, AttachmentKind::Image);
    assert_eq!(gif_att.mime_type, "image/gif");
    assert!(gif_att.sha256.as_ref().is_some_and(|s| s.len() == 64));

    // 5. Import transparent PNG sticker -> transcoded to lossless WebP (VP8L) with alpha.
    let imp_png_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/stickers/import", dm.id),
            &ImportStickerRequest {
                sticker_url: png_url.clone(),
                title: Some("Alpha Star".to_owned()),
            },
        )
        .await;
    assert_eq!(imp_png_resp.status(), StatusCode::CREATED);
    let png_att: AttachmentDto = imp_png_resp.json().await.expect("png sticker att");
    assert_eq!(png_att.kind, AttachmentKind::Image);
    assert_eq!(png_att.mime_type, "image/webp");
    assert_eq!((png_att.width, png_att.height), (Some(16), Some(16)));
    assert!(png_att.sha256.as_ref().is_some_and(|s| s.len() == 64));

    let dl = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/attachments/{}", png_att.id),
        )
        .await;
    assert_eq!(dl.status(), StatusCode::OK);
    let webp_bytes = dl.bytes().await.expect("sticker webp bytes");
    assert_eq!(
        (&webp_bytes[0..4], &webp_bytes[8..12], &webp_bytes[12..16]),
        (&b"RIFF"[..], &b"WEBP"[..], &b"VP8L"[..])
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn migration_0005_preserves_distinct_gifs_with_same_title_and_dimensions(pool: PgPool) {
    let srv = spawn_server(
        pool.clone(),
        None,
        None,
        vec!["klipy.com".to_owned()],
        false,
    )
    .await;
    let alice = srv.register("alice_mig0005", "Alice").await;
    let bob = srv.register("bob_mig0005", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let att1 = Uuid::new_v4();
    let att2 = Uuid::new_v4();
    let att_dup = Uuid::new_v4();
    let sha1 = [0x11u8; 32];
    let sha2 = [0x22u8; 32];
    let sha_dup = [0x33u8; 32];
    let sha1_hex = "11".repeat(32);
    let sha2_hex = "22".repeat(32);
    let sha_dup_hex = "33".repeat(32);

    for (att_id, filename, sha) in [
        (att1, "dance1.gif", sha1.as_slice()),
        (att2, "dance2.gif", sha2.as_slice()),
        (att_dup, "dup.gif", sha_dup.as_slice()),
    ] {
        sqlx::query(
            "INSERT INTO attachments \
                (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
                 size_bytes, storage_rel_path, sha256, orphan_since) \
             VALUES ($1, $2, $3, NULL, 'image', $4, 'image/gif', 35, $5, $6, now())",
        )
        .bind(att_id)
        .bind(dm.id)
        .bind(alice.user.id)
        .bind(filename)
        .bind(format!("dummy/{filename}"))
        .bind(sha)
        .execute(&pool)
        .await
        .expect("insert test attachment");
    }

    // Two distinct attachment-backed favorites + one catalog favorite all sharing the same
    // title/width/height must NOT be merged or deleted by migration 0005.
    let att1_key = format!("att:{att1}");
    let att2_key = format!("att:{att2}");
    let att_dup_key = format!("att:{att_dup}");

    sqlx::query(
        "INSERT INTO user_favorite_gifs \
            (user_id, gif_key, title, attachment_id, gif_url, preview_url, width, height, content_sha256) \
         VALUES \
            ($1, 'klipy:same-meta', 'Dance', NULL, 'https://klipy.com/dance.gif', 'https://klipy.com/dance.gif', 200, 200, NULL), \
            ($1, $2, 'Dance.gif', $3, '', '', 200, 200, NULL), \
            ($1, $4, 'Dance.gif', $5, '', '', 200, 200, NULL), \
            ($1, 'klipy:true-dup', 'Dup', NULL, 'https://klipy.com/dup.gif', 'https://klipy.com/dup.gif', 100, 100, $8), \
            ($1, $6, 'Dup.gif', $7, '', '', 100, 100, NULL)",
    )
    .bind(alice.user.id)
    .bind(&att1_key)
    .bind(att1)
    .bind(&att2_key)
    .bind(att2)
    .bind(&att_dup_key)
    .bind(att_dup)
    .bind(&sha_dup_hex)
    .execute(&pool)
    .await
    .expect("seed user_favorite_gifs");

    sqlx::raw_sql(include_str!(
        "../../migrations/0005_avatars_and_gif_dedup.sql"
    ))
    .execute(&pool)
    .await
    .expect("re-run migration 0005");

    let rows = sqlx::query(
        "SELECT gif_key, content_sha256 \
         FROM user_favorite_gifs \
         WHERE user_id = $1 \
         ORDER BY gif_key ASC",
    )
    .bind(alice.user.id)
    .fetch_all(&pool)
    .await
    .expect("fetch remaining favorites");

    let by_key: std::collections::HashMap<String, Option<String>> = rows
        .into_iter()
        .map(|row| {
            (
                row.get::<String, _>("gif_key"),
                row.get::<Option<String>, _>("content_sha256"),
            )
        })
        .collect();

    assert_eq!(by_key.len(), 4);
    assert_eq!(by_key.get("klipy:same-meta"), Some(&None));
    assert_eq!(by_key.get(&att1_key), Some(&Some(sha1_hex)));
    assert_eq!(by_key.get(&att2_key), Some(&Some(sha2_hex)));
    // Exact (user_id, content_sha256) duplicate is collapsed, preferring the non-empty gif_url row.
    assert_eq!(by_key.get("klipy:true-dup"), Some(&Some(sha_dup_hex)));
    assert!(!by_key.contains_key(&att_dup_key));
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn add_favorite_gif_scopes_source_gif_url_sha256_lookup_to_accessible_attachments(
    pool: PgPool,
) {
    let mock = spawn_mock_klipy().await;
    let srv = spawn_server(
        pool,
        Some("test-key".to_owned()),
        Some(mock.base_url.clone()),
        vec!["127.0.0.1".to_owned(), "klipy.com".to_owned()],
        true,
    )
    .await;

    let alice = srv.register("alice_fr9", "Alice").await;
    let bob = srv.register("bob_fr9", "Bob").await;
    let charlie = srv.register("charlie_fr9", "Charlie").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let cat_url = format!("{}/media/cat.gif", mock.base_url);
    let blue_url = format!("{}/media/blue.gif", mock.base_url);

    // Alice imports cat.gif and sends it in her private DM with Bob.
    let cat_att: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(cat_url.clone()),
                attachment_id: None,
                title: Some("Cat".to_owned()),
                gif_key: None,
            },
        )
        .await
        .json()
        .await
        .expect("import cat");
    let send_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: String::new(),
                reply_to_id: None,
                attachment_ids: vec![cat_att.id],
            },
        )
        .await;
    assert_eq!(send_resp.status(), StatusCode::CREATED);

    // Alice also imports blue.gif as an orphan attachment (not yet sent in a message).
    let blue_att: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(blue_url.clone()),
                attachment_id: None,
                title: Some("Blue".to_owned()),
                gif_key: None,
            },
        )
        .await
        .json()
        .await
        .expect("import blue");

    // Charlie is NOT a member of Alice+Bob's DM -> must NOT observe cat_att's sha256.
    let charlie_fav: FavoriteGifDto = srv
        .post_json(
            &charlie.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:charlie-cat".to_owned(),
                title: "Cat".to_owned(),
                attachment_id: None,
                gif_url: cat_url.clone(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await
        .json()
        .await
        .expect("charlie fav");
    assert_eq!(charlie_fav.content_sha256, None);

    // Bob IS an active member of the DM with a non-deleted message -> observes cat_att's sha256.
    let bob_cat_fav: FavoriteGifDto = srv
        .post_json(
            &bob.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:bob-cat".to_owned(),
                title: "Cat".to_owned(),
                attachment_id: None,
                gif_url: cat_url,
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await
        .json()
        .await
        .expect("bob cat fav");
    assert_eq!(bob_cat_fav.content_sha256, cat_att.sha256);

    // Bob must NOT observe Alice's unsent orphan blue_att sha256, whereas Alice can.
    let bob_blue_fav: FavoriteGifDto = srv
        .post_json(
            &bob.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:bob-blue".to_owned(),
                title: "Blue".to_owned(),
                attachment_id: None,
                gif_url: blue_url.clone(),
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await
        .json()
        .await
        .expect("bob blue fav");
    assert_eq!(bob_blue_fav.content_sha256, None);

    let alice_blue_fav: FavoriteGifDto = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:alice-blue".to_owned(),
                title: "Blue".to_owned(),
                attachment_id: None,
                gif_url: blue_url,
                preview_url: String::new(),
                width: 1,
                height: 1,
            },
        )
        .await
        .json()
        .await
        .expect("alice blue fav");
    assert_eq!(alice_blue_fav.content_sha256, blue_att.sha256);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn import_gif_ignores_spoofed_gif_key_on_url_and_attachment_reimport(pool: PgPool) {
    let mock = spawn_mock_klipy().await;
    let srv = spawn_server(
        pool.clone(),
        Some("test-key".to_owned()),
        Some(mock.base_url.clone()),
        vec!["127.0.0.1".to_owned(), "klipy.com".to_owned()],
        true,
    )
    .await;

    let alice = srv.register("alice_fr8", "Alice").await;
    let bob = srv.register("bob_fr8", "Bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // Populate the server's verified Klipy catalog mapping for cat.gif -> klipy:cat-1.
    let tr_resp = srv
        .get(
            &alice.tokens.access_token,
            "/api/v1/gifs/trending?page=1&per_page=24&locale=ru_RU",
        )
        .await;
    assert_eq!(tr_resp.status(), StatusCode::OK);

    let cat_url = format!("{}/media/cat.gif", mock.base_url);
    let blue_url = format!("{}/media/blue.gif", mock.base_url);

    // 1. Importing a catalog URL with a spoofed gif_key records the verified catalog key, not the spoofed one.
    let spoof_cat: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(cat_url),
                attachment_id: None,
                title: Some("Cat".to_owned()),
                gif_key: Some("klipy:victims-fav".to_owned()),
            },
        )
        .await
        .json()
        .await
        .expect("import cat with spoofed key");
    assert_eq!(spoof_cat.source_gif_key.as_deref(), Some("klipy:cat-1"));

    // 2. Importing a URL not seen in Klipy catalog with a spoofed gif_key records source_gif_key = None.
    let spoof_blue: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(blue_url),
                attachment_id: None,
                title: Some("Blue".to_owned()),
                gif_key: Some("klipy:victims-fav".to_owned()),
            },
        )
        .await
        .json()
        .await
        .expect("import blue with spoofed key");
    assert_eq!(spoof_blue.source_gif_key, None);

    // 3. Re-importing a local GIF attachment (source_gif_key = NULL) with a spoofed gif_key
    //    must keep source_gif_key = None.
    let local_att_id = Uuid::new_v4();
    let local_rel = format!("test/local-{local_att_id}.gif");
    let local_path = srv.storage_dir.join(&local_rel);
    std::fs::create_dir_all(local_path.parent().expect("parent dir")).expect("mkdir");
    std::fs::write(&local_path, MINIMAL_GIF_BLUE).expect("write local gif");
    sqlx::query(
        "INSERT INTO attachments \
            (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
             size_bytes, storage_rel_path, sha256, orphan_since) \
         VALUES ($1, $2, $3, NULL, 'image', 'local.gif', 'image/gif', $4, $5, $6, now())",
    )
    .bind(local_att_id)
    .bind(dm.id)
    .bind(alice.user.id)
    .bind(MINIMAL_GIF_BLUE.len() as i64)
    .bind(&local_rel)
    .bind([0x44u8; 32].as_slice())
    .execute(&pool)
    .await
    .expect("insert local gif attachment");

    let reimp_local: AttachmentDto = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: None,
                attachment_id: Some(local_att_id),
                title: None,
                gif_key: Some("klipy:victims-fav".to_owned()),
            },
        )
        .await
        .json()
        .await
        .expect("reimport local with spoofed key");
    assert_eq!(reimp_local.source_gif_key, None);
}
