//! Deep integration tests for server-side feature workflows and security boundaries:
//! member removal & immediate access revocation, role escalation guards, concurrent reactions
//! & validation, message search (Cyrillic, SQL LIKE metacharacters, isolation), one-time
//! invite races / expiry / revocation, link-preview SSRF fail-closed guarantees, and GIF
//! search/proxy validation, upstream error handling, and SSRF protection.
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test evo_server_features_and_security -- --ignored --test-threads=4`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::{Query, State};
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AddChatMemberRequest, ApiError, AttachmentDto, AuthResponse, ChatDto, CreateDmRequest,
    CreateGroupRequest, CreateInviteRequest, CreateInviteResponse, ErrorCode, GifSearchResponse,
    LinkPreviewBatchRequest, LinkPreviewBatchResponse, MAX_REACTIONS_PER_MSG, MAX_SEARCH_QUERY_LEN,
    MessageDto, MessagesPageResponse, RegisterRequest, SearchMessagesResponse, SendMessageRequest,
    StartCallRequest, StartCallResponse, UpdateAdminUserRequest, UpdateChatRequest,
};
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::routes_link_previews::MAX_BATCH_URLS;
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tokio::sync::Barrier;
use url::Url;
use uuid::Uuid;

/// Valid 1x1 transparent GIF89a payload.
const MINIMAL_GIF: &[u8] = &[
    b'G', b'I', b'F', b'8', b'9', b'a', 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xFF, 0xFF, 0xFF, 0x21, 0xF9, 0x04, 0x01, 0x0A, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3B,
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
    async fn start(pool: PgPool) -> Self {
        let mut cfg = ServerConfig::for_test([0x73u8; 32], Vec::new());
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "evo-feat-lk-key".to_owned();
        cfg.livekit_api_secret = "evo-feat-lk-secret-32-bytes-min!".to_owned();
        Self::start_with_config(pool, cfg).await
    }

    async fn start_with_config(pool: PgPool, mut cfg: ServerConfig) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-evo-feat-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");
        cfg.storage_dir = storage_dir.clone();

        let state = AppState::new(
            pool.clone(),
            cfg,
            Arc::new(NoopLiveKitClient::healthy()),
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
        .expect("load static invite");
        let ct: Vec<u8> = row.try_get("static_invite_code_encrypted").expect("ct");
        let nonce: Vec<u8> = row.try_get("static_invite_nonce").expect("nonce");
        let static_invite = state
            .keys
            .decrypt_invite(&ct, &nonce)
            .expect("decrypt static invite");

        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind public");
        let addr = listener.local_addr().expect("public addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        Self {
            base_url: format!("http://{addr}"),
            client: Client::builder().no_proxy().build().expect("http client"),
            static_invite,
            storage_dir,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn reaction_url(&self, chat_id: Uuid, msg_id: Uuid, emoji: &str) -> Url {
        let mut url = Url::parse(&self.url(&format!(
            "/api/v1/chats/{chat_id}/messages/{msg_id}/reactions"
        )))
        .expect("valid reaction base url");
        url.path_segments_mut()
            .expect("reaction url cannot be base")
            .push(emoji);
        url
    }

    async fn register_with_invite(&self, username: &str, invite_code: Option<String>) -> Response {
        self.client
            .post(self.url("/api/v1/auth/register"))
            .json(&RegisterRequest {
                username: username.to_owned(),
                display_name: username.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: "evo-feat-device".to_owned(),
                invite_code,
            })
            .send()
            .await
            .expect("register request")
    }

    async fn register(&self, username: &str) -> AuthResponse {
        let resp = self
            .register_with_invite(username, Some(self.static_invite.clone()))
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("register json")
    }

    async fn get(&self, token: &str, path: &str) -> Response {
        self.client
            .get(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("GET")
    }

    async fn get_query<Q: Serialize + ?Sized>(
        &self,
        token: &str,
        path: &str,
        query: &Q,
    ) -> Response {
        self.client
            .get(self.url(path))
            .bearer_auth(token)
            .query(query)
            .send()
            .await
            .expect("GET query")
    }

    async fn post_json<T: Serialize>(&self, token: &str, path: &str, body: &T) -> Response {
        self.client
            .post(self.url(path))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("POST json")
    }

    async fn post_empty(&self, token: &str, path: &str) -> Response {
        self.client
            .post(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("POST empty")
    }

    async fn patch_json<T: Serialize>(&self, token: &str, path: &str, body: &T) -> Response {
        self.client
            .patch(self.url(path))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("PATCH json")
    }

    async fn delete(&self, token: &str, path: &str) -> Response {
        self.client
            .delete(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("DELETE")
    }

    async fn put_reaction(
        &self,
        token: &str,
        chat_id: Uuid,
        msg_id: Uuid,
        emoji: &str,
    ) -> Response {
        let url = self.reaction_url(chat_id, msg_id, emoji);
        self.client
            .put(url)
            .bearer_auth(token)
            .send()
            .await
            .expect("PUT reaction")
    }

    async fn delete_reaction(
        &self,
        token: &str,
        chat_id: Uuid,
        msg_id: Uuid,
        emoji: &str,
    ) -> Response {
        let url = self.reaction_url(chat_id, msg_id, emoji);
        self.client
            .delete(url)
            .bearer_auth(token)
            .send()
            .await
            .expect("DELETE reaction")
    }

    async fn create_dm(&self, token: &str, peer_user_id: Uuid) -> ChatDto {
        let resp = self
            .post_json(token, "/api/v1/chats/dm", &CreateDmRequest { peer_user_id })
            .await;
        assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK);
        resp.json().await.expect("dm json")
    }

    async fn create_group(&self, token: &str, title: &str, member_ids: Vec<Uuid>) -> ChatDto {
        let resp = self
            .post_json(
                token,
                "/api/v1/chats/group",
                &CreateGroupRequest {
                    title: title.to_owned(),
                    member_ids,
                },
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("group json")
    }

    async fn send_msg(
        &self,
        token: &str,
        chat_id: Uuid,
        body: &str,
        attachment_ids: Vec<Uuid>,
    ) -> Response {
        self.post_json(
            token,
            &format!("/api/v1/chats/{chat_id}/messages"),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: body.to_owned(),
                reply_to_id: None,
                attachment_ids,
            },
        )
        .await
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
            .expect("valid mime");
        let form = Form::new().part("file", part);
        self.client
            .post(self.url(&format!("/api/v1/chats/{chat_id}/attachments?mode={mode}")))
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await
            .expect("multipart upload")
    }
}

async fn assert_api_error(resp: Response, expected_status: StatusCode, expected_code: ErrorCode) {
    assert_eq!(resp.status(), expected_status);
    let err: ApiError = resp.json().await.expect("ApiError json");
    assert_eq!(err.code, expected_code);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn kicked_member_loses_all_access_and_cannot_escalate_or_kick_owner(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let owner = srv.register("kick_owner").await;
    let bob = srv.register("kick_bob").await;
    let charlie = srv.register("kick_charlie").await;
    let dave = srv.register("kick_dave").await;

    let group = srv
        .create_group(
            &owner.tokens.access_token,
            "Security Team",
            vec![bob.user.id, charlie.user.id],
        )
        .await;

    // While Bob is a member, he uploads an attachment, sends a message, and reacts.
    let att_resp = srv
        .upload(
            &bob.tokens.access_token,
            group.id,
            "file",
            "notes.txt",
            "text/plain",
            b"team secret notes".to_vec(),
        )
        .await;
    assert_eq!(att_resp.status(), StatusCode::CREATED);
    let att: AttachmentDto = att_resp.json().await.expect("attachment dto");

    let msg_resp = srv
        .send_msg(
            &bob.tokens.access_token,
            group.id,
            "Hello team",
            vec![att.id],
        )
        .await;
    assert_eq!(msg_resp.status(), StatusCode::CREATED);
    let msg: MessageDto = msg_resp.json().await.expect("message dto");

    let react_resp = srv
        .put_reaction(&bob.tokens.access_token, group.id, msg.id, "👍")
        .await;
    assert_eq!(react_resp.status(), StatusCode::NO_CONTENT);

    // Owner starts an active group call.
    let call_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(call_resp.status(), StatusCode::CREATED);
    let call: StartCallResponse = call_resp.json().await.expect("start call json");

    // Privilege boundary checks while Bob is a regular member:
    // 1. Bob cannot kick the group owner.
    let kick_owner_resp = srv
        .delete(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, owner.user.id),
        )
        .await;
    assert_api_error(kick_owner_resp, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    // 2. Bob cannot kick another member (Charlie).
    let kick_peer_resp = srv
        .delete(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, charlie.user.id),
        )
        .await;
    assert_api_error(kick_peer_resp, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    // 3. Bob cannot rename the group or add new members.
    let rename_resp = srv
        .patch_json(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}", group.id),
            &UpdateChatRequest {
                title: "Hijacked".to_owned(),
            },
        )
        .await;
    assert_api_error(rename_resp, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    let add_member_resp = srv
        .post_json(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group.id),
            &AddChatMemberRequest {
                user_id: dave.user.id,
            },
        )
        .await;
    assert_api_error(add_member_resp, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    // 4. Bob cannot escalate himself to server admin.
    let escalate_resp = srv
        .patch_json(
            &bob.tokens.access_token,
            &format!("/api/v1/admin/users/{}", bob.user.id),
            &UpdateAdminUserRequest {
                is_admin: Some(true),
                disabled: None,
            },
        )
        .await;
    assert_api_error(escalate_resp, StatusCode::FORBIDDEN, ErrorCode::Forbidden).await;

    // Owner kicks Bob from the group.
    let kick_bob_resp = srv
        .delete(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, bob.user.id),
        )
        .await;
    assert_eq!(kick_bob_resp.status(), StatusCode::NO_CONTENT);

    // Immediate revocation across every chat, message, reaction, attachment, and call endpoint:
    let hist_resp = srv
        .get(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", group.id),
        )
        .await;
    assert_api_error(hist_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let search_resp = srv
        .get_query(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/search", group.id),
            &[("q", "Hello")],
        )
        .await;
    assert_api_error(search_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let send_resp = srv
        .send_msg(&bob.tokens.access_token, group.id, "Still here?", vec![])
        .await;
    assert_api_error(send_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let add_react_resp = srv
        .put_reaction(&bob.tokens.access_token, group.id, msg.id, "🔥")
        .await;
    assert_api_error(add_react_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let del_react_resp = srv
        .delete_reaction(&bob.tokens.access_token, group.id, msg.id, "👍")
        .await;
    assert_api_error(del_react_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let upload_resp = srv
        .upload(
            &bob.tokens.access_token,
            group.id,
            "file",
            "after_kick.txt",
            "text/plain",
            b"blocked".to_vec(),
        )
        .await;
    assert_api_error(upload_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    // Even attachments uploaded by Bob himself must no longer be downloadable after removal.
    let download_resp = srv
        .get(
            &bob.tokens.access_token,
            &format!("/api/v1/attachments/{}", att.id),
        )
        .await;
    assert_api_error(download_resp, StatusCode::NOT_FOUND, ErrorCode::NotFound).await;

    let join_call_resp = srv
        .post_json(
            &bob.tokens.access_token,
            &format!("/api/v1/calls/{}/join", call.call.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_api_error(join_call_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let accept_call_resp = srv
        .post_json(
            &bob.tokens.access_token,
            &format!("/api/v1/calls/{}/accept", call.call.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_api_error(
        accept_call_resp,
        StatusCode::FORBIDDEN,
        ErrorCode::NotMember,
    )
    .await;

    let token_call_resp = srv
        .post_empty(
            &bob.tokens.access_token,
            &format!("/api/v1/calls/{}/token", call.call.id),
        )
        .await;
    assert_api_error(token_call_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let start_call_resp = srv
        .post_json(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_api_error(start_call_resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    // Active member Charlie retains full access to history, attachments, and the call.
    let charlie_dl = srv
        .get(
            &charlie.tokens.access_token,
            &format!("/api/v1/attachments/{}", att.id),
        )
        .await;
    assert_eq!(charlie_dl.status(), StatusCode::OK);
    assert_eq!(
        charlie_dl.bytes().await.expect("bytes").as_ref(),
        b"team secret notes"
    );

    let charlie_join = srv
        .post_json(
            &charlie.tokens.access_token,
            &format!("/api/v1/calls/{}/join", call.call.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(charlie_join.status(), StatusCode::OK);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn reactions_concurrent_add_idempotent_remove_and_validation(pool: PgPool) {
    let srv = Arc::new(TestServer::start(pool.clone()).await);
    let alice = srv.register("react_alice").await;
    let bob = srv.register("react_bob").await;
    let outsider = srv.register("react_outsider").await;

    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;
    let msg_resp = srv
        .send_msg(&alice.tokens.access_token, dm.id, "React to this", vec![])
        .await;
    assert_eq!(msg_resp.status(), StatusCode::CREATED);
    let msg: MessageDto = msg_resp.json().await.expect("msg json");

    // Two concurrent identical reaction PUTs from the same user must not 500 or duplicate rows.
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let srv_c = Arc::clone(&srv);
        let tok = alice.tokens.access_token.clone();
        let b = Arc::clone(&barrier);
        let chat_id = dm.id;
        let msg_id = msg.id;
        handles.push(tokio::spawn(async move {
            b.wait().await;
            srv_c
                .put_reaction(&tok, chat_id, msg_id, "👍")
                .await
                .status()
        }));
    }
    for h in handles {
        assert_eq!(h.await.expect("join"), StatusCode::NO_CONTENT);
    }

    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM message_reactions \
         WHERE message_id = $1 AND user_id = $2 AND emoji = $3",
    )
    .bind(msg.id)
    .bind(alice.user.id)
    .bind("👍")
    .fetch_one(&pool)
    .await
    .expect("count reactions");
    assert_eq!(count, 1, "concurrent duplicate reaction must store 1 row");

    let page_resp = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
        )
        .await;
    assert_eq!(page_resp.status(), StatusCode::OK);
    let page: MessagesPageResponse = page_resp.json().await.expect("page json");
    let hydrated = page
        .messages
        .iter()
        .find(|m| m.id == msg.id)
        .expect("message present");
    assert_eq!(hydrated.reactions.len(), 1);
    assert_eq!(hydrated.reactions[0].emoji, "👍");
    assert_eq!(hydrated.reactions[0].user_ids, vec![alice.user.id]);

    // Removing a reaction that Bob never added is idempotent (204) and preserves Alice's reaction.
    let bob_rm = srv
        .delete_reaction(&bob.tokens.access_token, dm.id, msg.id, "👍")
        .await;
    assert_eq!(bob_rm.status(), StatusCode::NO_CONTENT);

    let after_bob_rm: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM message_reactions WHERE message_id = $1 AND emoji = $2",
    )
    .bind(msg.id)
    .bind("👍")
    .fetch_one(&pool)
    .await
    .expect("count after bob rm");
    assert_eq!(after_bob_rm, 1);

    // Alice removing her own reaction twice is idempotent.
    assert_eq!(
        srv.delete_reaction(&alice.tokens.access_token, dm.id, msg.id, "👍")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        srv.delete_reaction(&alice.tokens.access_token, dm.id, msg.id, "👍")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    // Validation: whitespace-only, multi-emoji, ASCII text, and overlong strings are rejected.
    let overlong = "a".repeat(64);
    for invalid in [" ", "👍🔥", "not-an-emoji", overlong.as_str()] {
        let resp = srv
            .put_reaction(&alice.tokens.access_token, dm.id, msg.id, invalid)
            .await;
        assert_api_error(resp, StatusCode::BAD_REQUEST, ErrorCode::ValidationError).await;
    }

    // Outsider cannot add or remove reactions in someone else's chat.
    let outsider_put = srv
        .put_reaction(&outsider.tokens.access_token, dm.id, msg.id, "🔥")
        .await;
    assert_api_error(outsider_put, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    let outsider_del = srv
        .delete_reaction(&outsider.tokens.access_token, dm.id, msg.id, "🔥")
        .await;
    assert_api_error(outsider_del, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;

    // Distinct emoji cap: up to MAX_REACTIONS_PER_MSG unique emojis allowed; 21st rejected;
    // adding a second user to an already-present emoji still succeeds.
    let unique_emojis = [
        "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂", "🙂", "😉", "😊", "😇", "🥰", "😍", "🤩",
        "😘", "😗", "😚", "😙", "😋",
    ];
    assert_eq!(unique_emojis.len(), MAX_REACTIONS_PER_MSG);
    for emoji in unique_emojis {
        let r = srv
            .put_reaction(&alice.tokens.access_token, dm.id, msg.id, emoji)
            .await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
    let overflow_resp = srv
        .put_reaction(&alice.tokens.access_token, dm.id, msg.id, "🔥")
        .await;
    assert_api_error(
        overflow_resp,
        StatusCode::BAD_REQUEST,
        ErrorCode::ValidationError,
    )
    .await;

    let existing_emoji_bob = srv
        .put_reaction(&bob.tokens.access_token, dm.id, msg.id, unique_emojis[0])
        .await;
    assert_eq!(existing_emoji_bob.status(), StatusCode::NO_CONTENT);

    // Soft-deleted message rejects new and removed reactions with 409 MESSAGE_DELETED.
    let del_msg = srv
        .delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, msg.id),
        )
        .await;
    assert_eq!(del_msg.status(), StatusCode::NO_CONTENT);

    let react_deleted = srv
        .put_reaction(&alice.tokens.access_token, dm.id, msg.id, "👍")
        .await;
    assert_api_error(
        react_deleted,
        StatusCode::CONFLICT,
        ErrorCode::MessageDeleted,
    )
    .await;
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn message_search_cyrillic_like_metacharacters_and_isolation(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let alice = srv.register("search_alice").await;
    let bob = srv.register("search_bob").await;
    let charlie = srv.register("search_charlie").await;
    let dave = srv.register("search_dave").await;

    let chat_ab = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;
    let chat_ac = srv
        .create_dm(&alice.tokens.access_token, charlie.user.id)
        .await;

    let m_cyrillic: MessageDto = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ab.id,
            "Привет, мир! Проверка кириллицы",
            vec![],
        )
        .await
        .json()
        .await
        .expect("cyrillic msg");

    let m_percent: MessageDto = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ab.id,
            "Скидка 100% сегодня",
            vec![],
        )
        .await
        .json()
        .await
        .expect("percent msg");

    let _m_percent_decoy = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ab.id,
            "Скидка 1000 сегодня",
            vec![],
        )
        .await;

    let m_underscore: MessageDto = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ab.id,
            "переменная foo_bar_baz",
            vec![],
        )
        .await
        .json()
        .await
        .expect("underscore msg");

    let _m_underscore_decoy = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ab.id,
            "переменная fooxbarxbaz",
            vec![],
        )
        .await;

    let m_backslash: MessageDto = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ab.id,
            r"путь C:\temp\report.txt",
            vec![],
        )
        .await
        .json()
        .await
        .expect("backslash msg");

    let m_deleted: MessageDto = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ab.id,
            "Секретный маркер удалено_999",
            vec![],
        )
        .await
        .json()
        .await
        .expect("deleted msg");

    let del_resp = srv
        .delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", chat_ab.id, m_deleted.id),
        )
        .await;
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    // Same Cyrillic phrase in a separate chat must never leak into chat_ab search results.
    let other_chat_resp = srv
        .send_msg(
            &alice.tokens.access_token,
            chat_ac.id,
            "Привет, мир! Из другого чата",
            vec![],
        )
        .await;
    assert_eq!(other_chat_resp.status(), StatusCode::CREATED);

    // 1. Cyrillic case-insensitive search scoped strictly to chat_ab.
    let r_cyr: SearchMessagesResponse = srv
        .get_query(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", "привет")],
        )
        .await
        .json()
        .await
        .expect("cyrillic search");
    let cyr_ids: Vec<Uuid> = r_cyr.messages.iter().map(|m| m.id).collect();
    assert_eq!(cyr_ids, vec![m_cyrillic.id]);

    // 2. Literal `%` does not act as a SQL LIKE wildcard matching "1000" or all messages.
    let r_pct: SearchMessagesResponse = srv
        .get_query(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", "100%")],
        )
        .await
        .json()
        .await
        .expect("percent search");
    let pct_ids: Vec<Uuid> = r_pct.messages.iter().map(|m| m.id).collect();
    assert_eq!(pct_ids, vec![m_percent.id]);

    // 3. Literal `_` does not act as a single-char wildcard matching "fooxbar".
    let r_und: SearchMessagesResponse = srv
        .get_query(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", "foo_bar")],
        )
        .await
        .json()
        .await
        .expect("underscore search");
    let und_ids: Vec<Uuid> = r_und.messages.iter().map(|m| m.id).collect();
    assert_eq!(und_ids, vec![m_underscore.id]);

    // 4. Literal `\` matches the stored backslash path without SQL escape errors.
    let r_bs: SearchMessagesResponse = srv
        .get_query(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", r"C:\temp\")],
        )
        .await
        .json()
        .await
        .expect("backslash search");
    let bs_ids: Vec<Uuid> = r_bs.messages.iter().map(|m| m.id).collect();
    assert_eq!(bs_ids, vec![m_backslash.id]);

    // 5. Soft-deleted message is excluded from search results.
    let r_del: SearchMessagesResponse = srv
        .get_query(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", "удалено_999")],
        )
        .await
        .json()
        .await
        .expect("deleted search");
    assert!(r_del.messages.is_empty());

    // 6. Non-members (Charlie and Dave) cannot search chat_ab.
    for tok in [&charlie.tokens.access_token, &dave.tokens.access_token] {
        let resp = srv
            .get_query(
                tok,
                &format!("/api/v1/chats/{}/search", chat_ab.id),
                &[("q", "Привет")],
            )
            .await;
        assert_api_error(resp, StatusCode::FORBIDDEN, ErrorCode::NotMember).await;
    }

    // 7. Validation: empty query, overlong query, and out-of-range limits fail with 400.
    let empty_q = srv
        .get_query(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", "   ")],
        )
        .await;
    assert_api_error(empty_q, StatusCode::BAD_REQUEST, ErrorCode::ValidationError).await;

    let long_q = "я".repeat(MAX_SEARCH_QUERY_LEN + 1);
    let overlong_q = srv
        .get_query(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", long_q.as_str())],
        )
        .await;
    assert_api_error(
        overlong_q,
        StatusCode::BAD_REQUEST,
        ErrorCode::ValidationError,
    )
    .await;

    let zero_limit = srv
        .get_query(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/search", chat_ab.id),
            &[("q", "Привет"), ("limit", "0")],
        )
        .await;
    assert_api_error(
        zero_limit,
        StatusCode::BAD_REQUEST,
        ErrorCode::ValidationError,
    )
    .await;
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn invites_one_time_concurrent_race_expiry_and_revocation(pool: PgPool) {
    let srv = Arc::new(TestServer::start(pool.clone()).await);
    let admin = srv.register("inv_admin").await;
    let regular = srv.register("inv_regular").await;

    sqlx::query("UPDATE users SET is_admin = TRUE WHERE id = $1")
        .bind(admin.user.id)
        .execute(&pool)
        .await
        .expect("promote admin");

    // Non-admin cannot create or list invites.
    let non_admin_create = srv
        .post_json(
            &regular.tokens.access_token,
            "/api/v1/admin/invites",
            &CreateInviteRequest {
                max_uses: Some(1),
                expires_in_hours: None,
            },
        )
        .await;
    assert_api_error(
        non_admin_create,
        StatusCode::FORBIDDEN,
        ErrorCode::Forbidden,
    )
    .await;

    // Invalid invite limits fail validation.
    let zero_uses = srv
        .post_json(
            &admin.tokens.access_token,
            "/api/v1/admin/invites",
            &CreateInviteRequest {
                max_uses: Some(0),
                expires_in_hours: None,
            },
        )
        .await;
    assert_api_error(
        zero_uses,
        StatusCode::BAD_REQUEST,
        ErrorCode::ValidationError,
    )
    .await;

    let zero_hours = srv
        .post_json(
            &admin.tokens.access_token,
            "/api/v1/admin/invites",
            &CreateInviteRequest {
                max_uses: Some(1),
                expires_in_hours: Some(0),
            },
        )
        .await;
    assert_api_error(
        zero_hours,
        StatusCode::BAD_REQUEST,
        ErrorCode::ValidationError,
    )
    .await;

    // 1. One-time invite under concurrent registration race: exactly 1 succeeds, 1 is rejected.
    let one_time_resp = srv
        .post_json(
            &admin.tokens.access_token,
            "/api/v1/admin/invites",
            &CreateInviteRequest {
                max_uses: Some(1),
                expires_in_hours: Some(24),
            },
        )
        .await;
    assert_eq!(one_time_resp.status(), StatusCode::CREATED);
    let one_time: CreateInviteResponse = one_time_resp.json().await.expect("one-time invite");

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for idx in 0..2 {
        let srv_c = Arc::clone(&srv);
        let code = one_time.plaintext_code.clone();
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            let resp = srv_c
                .register_with_invite(&format!("inv_racer_{idx}"), Some(code))
                .await;
            let status = resp.status();
            let err_code = if status == StatusCode::CREATED {
                None
            } else {
                let err: ApiError = resp.json().await.expect("api error");
                Some(err.code)
            };
            (status, err_code)
        }));
    }

    let mut created_count = 0usize;
    let mut rejected_count = 0usize;
    for h in handles {
        let (status, err_code) = h.await.expect("join racer");
        if status == StatusCode::CREATED {
            created_count += 1;
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(err_code, Some(ErrorCode::InviteInvalid));
            rejected_count += 1;
        }
    }
    assert_eq!(
        created_count, 1,
        "one-time invite must admit exactly one user"
    );
    assert_eq!(rejected_count, 1, "second concurrent user must be rejected");

    let uses_count: i32 = sqlx::query_scalar("SELECT uses_count FROM invites WHERE id = $1")
        .bind(one_time.invite.id)
        .fetch_one(&pool)
        .await
        .expect("uses_count");
    assert_eq!(uses_count, 1);

    // Subsequent reuse is also rejected.
    let late_resp = srv
        .register_with_invite("inv_late_user", Some(one_time.plaintext_code.clone()))
        .await;
    assert_api_error(late_resp, StatusCode::FORBIDDEN, ErrorCode::InviteInvalid).await;

    // 2. Expired invite is rejected without incrementing uses_count.
    let exp_resp = srv
        .post_json(
            &admin.tokens.access_token,
            "/api/v1/admin/invites",
            &CreateInviteRequest {
                max_uses: Some(5),
                expires_in_hours: Some(1),
            },
        )
        .await;
    assert_eq!(exp_resp.status(), StatusCode::CREATED);
    let expired: CreateInviteResponse = exp_resp.json().await.expect("expired invite");

    sqlx::query("UPDATE invites SET expires_at = now() - interval '2 minutes' WHERE id = $1")
        .bind(expired.invite.id)
        .execute(&pool)
        .await
        .expect("backdate invite");

    let use_expired = srv
        .register_with_invite("inv_exp_user", Some(expired.plaintext_code))
        .await;
    assert_api_error(use_expired, StatusCode::FORBIDDEN, ErrorCode::InviteInvalid).await;

    let exp_uses: i32 = sqlx::query_scalar("SELECT uses_count FROM invites WHERE id = $1")
        .bind(expired.invite.id)
        .fetch_one(&pool)
        .await
        .expect("expired uses_count");
    assert_eq!(exp_uses, 0);

    // 3. Revoked invite is rejected without incrementing uses_count.
    let rev_resp = srv
        .post_json(
            &admin.tokens.access_token,
            "/api/v1/admin/invites",
            &CreateInviteRequest {
                max_uses: Some(5),
                expires_in_hours: None,
            },
        )
        .await;
    assert_eq!(rev_resp.status(), StatusCode::CREATED);
    let revoked: CreateInviteResponse = rev_resp.json().await.expect("revoked invite");

    let del_inv = srv
        .delete(
            &admin.tokens.access_token,
            &format!("/api/v1/admin/invites/{}", revoked.invite.id),
        )
        .await;
    assert_eq!(del_inv.status(), StatusCode::NO_CONTENT);

    let use_revoked = srv
        .register_with_invite("inv_rev_user", Some(revoked.plaintext_code))
        .await;
    assert_api_error(use_revoked, StatusCode::FORBIDDEN, ErrorCode::InviteInvalid).await;

    let rev_uses: i32 = sqlx::query_scalar("SELECT uses_count FROM invites WHERE id = $1")
        .bind(revoked.invite.id)
        .fetch_one(&pool)
        .await
        .expect("revoked uses_count");
    assert_eq!(rev_uses, 0);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn link_previews_ssrf_and_invalid_urls_fail_closed(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let alice = srv.register("ssrf_alice").await;

    // Spin up a local loopback trap server; any outbound fetch to it means SSRF defense failed.
    let trap_hits = Arc::new(AtomicUsize::new(0));
    let trap_hits_c = Arc::clone(&trap_hits);
    let trap_app = Router::new().fallback(move || {
        let hits = Arc::clone(&trap_hits_c);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (
                [(CONTENT_TYPE, "text/html; charset=utf-8")],
                "<html><head><meta property=\"og:title\" content=\"INTERNAL_SECRET\"></head></html>",
            )
        }
    });
    let trap_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind trap");
    let trap_addr = trap_listener.local_addr().expect("trap addr");
    tokio::spawn(async move {
        let _ = axum::serve(trap_listener, trap_app).await;
    });

    // Unauthenticated request is rejected.
    let unauth = srv
        .client
        .post(srv.url("/api/v1/link-previews"))
        .json(&LinkPreviewBatchRequest {
            urls: vec![format!("http://{trap_addr}/secret")],
        })
        .send()
        .await
        .expect("unauth link preview");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let ssrf_batches: Vec<Vec<String>> = vec![
        vec![
            format!("http://{trap_addr}/secret"),
            format!("http://localhost:{}/secret", trap_addr.port()),
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            "http://[::1]/secret".to_owned(),
            "http://[::ffff:127.0.0.1]/secret".to_owned(),
        ],
        vec![
            "file:///etc/passwd".to_owned(),
            "http://10.0.0.1/admin".to_owned(),
            "http://192.168.1.1/router".to_owned(),
            "http://user:pass@example.com/private".to_owned(),
            "not-a-valid-url".to_owned(),
        ],
        vec![
            "javascript:alert(1)".to_owned(),
            "http://127.0.0.1/metadata".to_owned(),
            "http://0.0.0.0/".to_owned(),
            "https://example.com:8443/nonstandard".to_owned(),
            "   ".to_owned(),
        ],
    ];

    for batch in ssrf_batches {
        assert!(batch.len() <= MAX_BATCH_URLS);
        let resp = srv
            .post_json(
                &alice.tokens.access_token,
                "/api/v1/link-previews",
                &LinkPreviewBatchRequest { urls: batch },
            )
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: LinkPreviewBatchResponse = resp.json().await.expect("preview batch json");
        assert!(
            body.previews.is_empty(),
            "rejected/SSRF URLs must yield zero previews, got {:?}",
            body.previews
        );
    }

    assert_eq!(
        trap_hits.load(Ordering::SeqCst),
        0,
        "link-previews must never connect to loopback/private targets"
    );

    let cached_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM link_previews")
        .fetch_one(&pool)
        .await
        .expect("count link_previews");
    assert_eq!(cached_rows, 0, "rejected URLs must not pollute cache table");

    // Batch exceeding MAX_BATCH_URLS fails with 400 VALIDATION_ERROR.
    let oversized: Vec<String> = (0..=MAX_BATCH_URLS)
        .map(|i| format!("http://127.0.0.1/{i}"))
        .collect();
    let over_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/link-previews",
            &LinkPreviewBatchRequest { urls: oversized },
        )
        .await;
    assert_api_error(
        over_resp,
        StatusCode::BAD_REQUEST,
        ErrorCode::ValidationError,
    )
    .await;
}

#[derive(Clone)]
struct MockKlipyState {
    base_url: String,
    trending_hits: Arc<AtomicUsize>,
    search_hits: Arc<AtomicUsize>,
    media_hits: Arc<AtomicUsize>,
}

#[derive(Deserialize)]
struct MockSearchQuery {
    q: Option<String>,
}

async fn mock_klipy_trending(State(st): State<MockKlipyState>) -> impl IntoResponse {
    st.trending_hits.fetch_add(1, Ordering::SeqCst);
    let gif_url = format!("{}/media/ok.gif", st.base_url);
    Json(json!({
        "data": {
            "current_page": 1,
            "has_next": false,
            "data": [{
                "id": "trend-1",
                "title": "Trending Cat",
                "file": {
                    "md": { "gif": { "url": gif_url, "width": 1, "height": 1 } }
                }
            }]
        }
    }))
}

async fn mock_klipy_search(
    State(st): State<MockKlipyState>,
    Query(query): Query<MockSearchQuery>,
) -> impl IntoResponse {
    st.search_hits.fetch_add(1, Ordering::SeqCst);
    match query.q.as_deref() {
        Some("upstream_500") => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(CONTENT_TYPE, "text/plain")],
            "DB_SECRET_LEAK_TOKEN=xyz987",
        )
            .into_response(),
        Some("broken_json") => (
            StatusCode::OK,
            [(CONTENT_TYPE, "application/json")],
            "{truncated invalid json",
        )
            .into_response(),
        Some("weird_shape") => (
            StatusCode::OK,
            [(CONTENT_TYPE, "application/json")],
            r#"{"unexpected": 123}"#,
        )
            .into_response(),
        _ => {
            let gif_url = format!("{}/media/ok.gif", st.base_url);
            Json(json!({
                "data": {
                    "current_page": 1,
                    "has_next": false,
                    "data": [{
                        "id": "search-1",
                        "title": "Found Gif",
                        "file": {
                            "md": { "gif": { "url": gif_url, "width": 1, "height": 1 } }
                        }
                    }]
                }
            }))
            .into_response()
        }
    }
}

async fn mock_media_ok(State(st): State<MockKlipyState>) -> impl IntoResponse {
    st.media_hits.fetch_add(1, Ordering::SeqCst);
    ([(CONTENT_TYPE, "image/gif")], MINIMAL_GIF)
}

async fn mock_media_xss(State(st): State<MockKlipyState>) -> impl IntoResponse {
    st.media_hits.fetch_add(1, Ordering::SeqCst);
    ([(CONTENT_TYPE, "text/html")], "<script>alert(1)</script>")
}

async fn mock_media_redirect(State(st): State<MockKlipyState>) -> impl IntoResponse {
    st.media_hits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::FOUND, [(LOCATION, "/media/ok.gif")])
}

async fn mock_media_empty(State(st): State<MockKlipyState>) -> impl IntoResponse {
    st.media_hits.fetch_add(1, Ordering::SeqCst);
    ([(CONTENT_TYPE, "image/gif")], Vec::<u8>::new())
}

async fn mock_media_error(State(st): State<MockKlipyState>) -> impl IntoResponse {
    st.media_hits.fetch_add(1, Ordering::SeqCst);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(CONTENT_TYPE, "text/plain")],
        "INTERNAL_STACK_TRACE_SECRET",
    )
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn gif_search_and_proxy_validation_upstream_errors_and_ssrf(pool: PgPool) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock klipy");
    let addr = listener.local_addr().expect("mock klipy addr");
    let upstream_base = format!("http://{addr}");

    let mock_state = MockKlipyState {
        base_url: upstream_base.clone(),
        trending_hits: Arc::new(AtomicUsize::new(0)),
        search_hits: Arc::new(AtomicUsize::new(0)),
        media_hits: Arc::new(AtomicUsize::new(0)),
    };

    let mock_app = Router::new()
        .route("/api/v1/test-key/gifs/trending", get(mock_klipy_trending))
        .route("/api/v1/test-key/gifs/search", get(mock_klipy_search))
        .route("/media/ok.gif", get(mock_media_ok))
        .route("/media/xss.html", get(mock_media_xss))
        .route("/media/redirect.gif", get(mock_media_redirect))
        .route("/media/empty.gif", get(mock_media_empty))
        .route("/media/error.gif", get(mock_media_error))
        .with_state(mock_state.clone());

    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let mut cfg = ServerConfig::for_test([0x74u8; 32], Vec::new());
    cfg.klipy_api_key = Some("test-key".to_owned());
    cfg.klipy_base_url = upstream_base.clone();
    cfg.klipy_allowed_hosts = vec!["127.0.0.1".to_owned()];
    cfg.klipy_allow_insecure_http = true;

    let srv = TestServer::start_with_config(pool, cfg).await;
    let alice = srv.register("gif_sec_alice").await;

    // 1. Whitespace-only query falls back to trending without calling upstream /search.
    let empty_q_resp = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/search",
            &[("q", "   ")],
        )
        .await;
    assert_eq!(empty_q_resp.status(), StatusCode::OK);
    let empty_q_body: GifSearchResponse = empty_q_resp.json().await.expect("trending json");
    assert!(empty_q_body.configured);
    assert_eq!(empty_q_body.items.len(), 1);
    assert_eq!(empty_q_body.items[0].id, "trend-1");
    assert_eq!(mock_state.trending_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock_state.search_hits.load(Ordering::SeqCst), 0);

    // 2. Oversized query (> 128 chars) is rejected before hitting upstream.
    let huge_query = "a".repeat(129);
    let huge_resp = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/search",
            &[("q", huge_query.as_str())],
        )
        .await;
    assert_api_error(
        huge_resp,
        StatusCode::BAD_REQUEST,
        ErrorCode::ValidationError,
    )
    .await;
    assert_eq!(mock_state.search_hits.load(Ordering::SeqCst), 0);

    // 3. Upstream 500 returns 503 SERVICE_UNAVAILABLE without leaking upstream body/secrets.
    let err_500 = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/search",
            &[("q", "upstream_500")],
        )
        .await;
    assert_eq!(err_500.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err_500_text = err_500.text().await.expect("500 text");
    assert!(!err_500_text.contains("DB_SECRET_LEAK_TOKEN"));
    assert!(!err_500_text.contains("xyz987"));
    let parsed_500: ApiError = serde_json::from_str(&err_500_text).expect("ApiError json");
    assert_eq!(parsed_500.code, ErrorCode::ServiceUnavailable);

    // 4. Upstream broken JSON returns 503 SERVICE_UNAVAILABLE cleanly (no panic/500).
    let broken = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/search",
            &[("q", "broken_json")],
        )
        .await;
    assert_api_error(
        broken,
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::ServiceUnavailable,
    )
    .await;

    // 5. Unexpected valid JSON shape yields empty items without panicking.
    let weird = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/search",
            &[("q", "weird_shape")],
        )
        .await;
    assert_eq!(weird.status(), StatusCode::OK);
    let weird_body: GifSearchResponse = weird.json().await.expect("weird json");
    assert!(weird_body.items.is_empty());

    // 6. GIF proxy SSRF & URL validation: disallowed hosts, schemes, credentials, empty/overlong.
    let overlong_url = format!("{upstream_base}/media/{}.gif", "x".repeat(2100));
    let cred_url = format!("http://user:pass@{addr}/media/ok.gif");
    let bad_proxy_urls = [
        "",
        "file:///etc/passwd",
        "http://169.254.169.254/latest/meta-data/",
        "https://evil.example.com/payload.gif",
        cred_url.as_str(),
        overlong_url.as_str(),
    ];
    for bad_url in bad_proxy_urls {
        let resp = srv
            .get_query(
                &alice.tokens.access_token,
                "/api/v1/gifs/proxy",
                &[("url", bad_url)],
            )
            .await;
        assert_api_error(resp, StatusCode::BAD_REQUEST, ErrorCode::BadRequest).await;
    }
    assert_eq!(
        mock_state.media_hits.load(Ordering::SeqCst),
        0,
        "invalid/disallowed proxy URLs must not reach upstream"
    );

    // 7. Disallowed MIME type (text/html XSS attempt) is rejected.
    let xss_resp = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/proxy",
            &[("url", format!("{upstream_base}/media/xss.html"))],
        )
        .await;
    assert_api_error(
        xss_resp,
        StatusCode::BAD_REQUEST,
        ErrorCode::AttachmentInvalid,
    )
    .await;

    // 8. Redirects are not followed (SSRF protection).
    let redir_resp = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/proxy",
            &[("url", format!("{upstream_base}/media/redirect.gif"))],
        )
        .await;
    assert_api_error(
        redir_resp,
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::ServiceUnavailable,
    )
    .await;

    // 9. Empty upstream GIF body is rejected with 400 ATTACHMENT_INVALID.
    let empty_media = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/proxy",
            &[("url", format!("{upstream_base}/media/empty.gif"))],
        )
        .await;
    assert_api_error(
        empty_media,
        StatusCode::BAD_REQUEST,
        ErrorCode::AttachmentInvalid,
    )
    .await;

    // 10. Upstream 500 on media proxy returns 503 without leaking internal error body.
    let media_err = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/proxy",
            &[("url", format!("{upstream_base}/media/error.gif"))],
        )
        .await;
    assert_eq!(media_err.status(), StatusCode::SERVICE_UNAVAILABLE);
    let media_err_text = media_err.text().await.expect("media err text");
    assert!(!media_err_text.contains("INTERNAL_STACK_TRACE_SECRET"));

    // 11. Valid GIF media proxy returns 200 with nosniff and exact bytes.
    let ok_resp = srv
        .get_query(
            &alice.tokens.access_token,
            "/api/v1/gifs/proxy",
            &[("url", format!("{upstream_base}/media/ok.gif"))],
        )
        .await;
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(
        ok_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/gif")
    );
    assert_eq!(
        ok_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        ok_resp.bytes().await.expect("gif bytes").as_ref(),
        MINIMAL_GIF
    );
}
