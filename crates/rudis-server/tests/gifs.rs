//! Integration tests for GIF catalog (Klipy proxy), media proxy, favorites CRUD,
//! and GIF import into chat attachments.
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
    FavoriteGifDto, GifSearchResponse, ImportGifRequest, MessageDto, RegisterRequest,
    SendMessageRequest,
};
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use serde_json::json;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

/// Minimal valid 1x1 GIF89a image (35 bytes).
const MINIMAL_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0xFF, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44,
    0x01, 0x00, 0x3B,
];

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
    media_hits: Arc<AtomicUsize>,
}

async fn spawn_mock_klipy() -> MockKlipyState {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let state = MockKlipyState {
        base_url: format!("http://{addr}"),
        trending_hits: Arc::new(AtomicUsize::new(0)),
        search_hits: Arc::new(AtomicUsize::new(0)),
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

    // 5. Re-import by attachment_id into the same chat.
    let reimp_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: None,
                attachment_id: Some(att.id),
                title: None,
            },
        )
        .await;
    assert_eq!(reimp_resp.status(), StatusCode::CREATED);
    let att2: AttachmentDto = reimp_resp.json().await.expect("att2 json");
    assert_ne!(att2.id, att.id);
    assert_eq!(att2.mime_type, "image/gif");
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

    // Import a GIF into Alice+Bob DM so we have a real attachment_id.
    let media_url = format!("{}/media/cat.gif", mock.base_url);
    let imp_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/gifs/import", dm.id),
            &ImportGifRequest {
                gif_url: Some(media_url.clone()),
                attachment_id: None,
                title: Some("Cat".to_owned()),
            },
        )
        .await;
    assert_eq!(imp_resp.status(), StatusCode::CREATED);
    let att: AttachmentDto = imp_resp.json().await.expect("att json");

    // 1. Add Klipy GIF favorite.
    let fav1_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: "klipy:cat-1".to_owned(),
                title: "Cat".to_owned(),
                attachment_id: None,
                gif_url: media_url.clone(),
                preview_url: media_url.clone(),
                width: 200,
                height: 150,
            },
        )
        .await;
    assert_eq!(fav1_resp.status(), StatusCode::CREATED);
    let fav1: FavoriteGifDto = fav1_resp.json().await.expect("fav1 json");
    assert_eq!(fav1.gif_key, "klipy:cat-1");

    // 2. Add attachment-backed GIF favorite.
    let fav2_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/gifs/favorites",
            &AddFavoriteGifRequest {
                gif_key: format!("att:{}", att.id),
                title: "Saved Cat".to_owned(),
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
    assert_eq!(favs[0].attachment_id, Some(att.id));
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
    assert_eq!(list_after[0].attachment_id, Some(att.id));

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
