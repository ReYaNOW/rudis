//! Deep Postgres concurrency & edge-case integration tests:
//! - F1: concurrent bidirectional DM creation (`A -> B` and `B -> A`) returns one chat;
//! - F2: concurrent `kick` (`DELETE /members/{id}`) and `join_call` never leaves a kicked
//!   user in `call_participants` (`joined`/`ringing`) or able to refresh a call token;
//! - F6: concurrent attachment claim across two chats and within the same chat allows
//!   at most one winning message owner;
//! - F4 & F8: message pagination (`limit=1`, `limit=100`, `around_seq`, invalid cursors/limits)
//!   and validation boundaries (`MAX_MESSAGE_LEN` 4-byte emojis, `MAX+1`, NUL, whitespace,
//!   and `MAX_REACTIONS_PER_MSG + 1` unique reactions);
//! - F10: active group call + last member (owner) leaving archives the chat, ends the call
//!   in DB, and rejects subsequent `join_call` / `start_call` / token refresh on the archived chat.
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test evo_server_concurrency_and_edges -- --ignored --test-threads=4`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AddChatMemberRequest, ApiError, AttachmentDto, AuthResponse, ChatDto, CreateDmRequest,
    CreateGroupRequest, ErrorCode, MAX_MESSAGE_LEN, MAX_REACTIONS_PER_MSG, MessageDto,
    MessagesPageResponse, RegisterRequest, SendMessageRequest, StartCallRequest, StartCallResponse,
};
use rudis_server::config::{IpCidr, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tokio::sync::Barrier;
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
    async fn start(pool: PgPool) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-evo-concurrency-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let trusted_proxies = vec![IpCidr::parse("127.0.0.1/32").expect("loopback cidr")];
        let mut cfg = ServerConfig::for_test([0x7Au8; 32], trusted_proxies);
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "evo-conc-lk-key".to_owned();
        cfg.livekit_api_secret = "evo-conc-lk-secret-32-bytes-min!".to_owned();

        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), WsHubConfig::default()));
        let state = AppState::with_ws_hub(
            pool.clone(),
            cfg,
            Arc::new(NoopLiveKitClient::healthy()),
            ws_hub,
        )
        .expect("app state");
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

    async fn register(&self, username: &str, device_label: &str) -> AuthResponse {
        let resp = self
            .client
            .post(self.url("/api/v1/auth/register"))
            .json(&RegisterRequest {
                username: username.to_owned(),
                display_name: username.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: device_label.to_owned(),
                invite_code: Some(self.static_invite.clone()),
            })
            .send()
            .await
            .expect("register request");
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

    async fn put_empty(&self, token: &str, path: &str) -> Response {
        self.client
            .put(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("PUT empty")
    }

    async fn delete(&self, token: &str, path: &str) -> Response {
        self.client
            .delete(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .expect("DELETE")
    }

    async fn create_dm(&self, token: &str, peer_user_id: Uuid) -> ChatDto {
        let resp = self
            .post_json(token, "/api/v1/chats/dm", &CreateDmRequest { peer_user_id })
            .await;
        assert!(
            resp.status() == StatusCode::CREATED || resp.status() == StatusCode::OK,
            "unexpected create_dm status: {}",
            resp.status()
        );
        resp.json().await.expect("dm json")
    }

    async fn upload_file(
        &self,
        token: &str,
        chat_id: Uuid,
        filename: &str,
        mime: &str,
        bytes: Vec<u8>,
    ) -> AttachmentDto {
        let part = Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str(mime)
            .expect("valid mime");
        let form = Form::new().part("file", part);
        let resp = self
            .client
            .post(self.url(&format!("/api/v1/chats/{chat_id}/attachments?mode=file")))
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await
            .expect("upload file");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json().await.expect("attachment dto")
    }
}

// ---------------------------------------------------------------------------
// 1. F1: Concurrent bidirectional DM creation (A -> B and B -> A)
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_dm_creation_a_to_b_and_b_to_a_returns_single_chat(pool: PgPool) {
    let srv = Arc::new(TestServer::start(pool.clone()).await);
    let alice = srv.register("alice_dm_race", "alice-dev").await;
    let bob = srv.register("bob_dm_race", "bob-dev").await;

    let barrier = Arc::new(Barrier::new(2));

    let srv_a = Arc::clone(&srv);
    let bar_a = Arc::clone(&barrier);
    let tok_a = alice.tokens.access_token.clone();
    let bob_id = bob.user.id;
    let task_a = tokio::spawn(async move {
        bar_a.wait().await;
        let resp = srv_a
            .post_json(
                &tok_a,
                "/api/v1/chats/dm",
                &CreateDmRequest {
                    peer_user_id: bob_id,
                },
            )
            .await;
        let status = resp.status();
        assert!(
            status == StatusCode::CREATED || status == StatusCode::OK,
            "alice->bob DM failed with {status}"
        );
        let dto: ChatDto = resp.json().await.expect("alice dm json");
        (status, dto)
    });

    let srv_b = Arc::clone(&srv);
    let bar_b = Arc::clone(&barrier);
    let tok_b = bob.tokens.access_token.clone();
    let alice_id = alice.user.id;
    let task_b = tokio::spawn(async move {
        bar_b.wait().await;
        let resp = srv_b
            .post_json(
                &tok_b,
                "/api/v1/chats/dm",
                &CreateDmRequest {
                    peer_user_id: alice_id,
                },
            )
            .await;
        let status = resp.status();
        assert!(
            status == StatusCode::CREATED || status == StatusCode::OK,
            "bob->alice DM failed with {status}"
        );
        let dto: ChatDto = resp.json().await.expect("bob dm json");
        (status, dto)
    });

    let ((status_a, chat_a), (status_b, chat_b)) =
        tokio::try_join!(task_a, task_b).expect("join DM race tasks");

    assert_eq!(
        chat_a.id, chat_b.id,
        "concurrent A->B and B->A DM creation must converge to a single chat"
    );
    assert!(
        status_a == StatusCode::CREATED || status_b == StatusCode::CREATED,
        "at least one side must create the DM (got {status_a}, {status_b})"
    );

    let dm_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chats WHERE kind = 'dm'")
        .fetch_one(&pool)
        .await
        .expect("count dm chats");
    assert_eq!(dm_count, 1, "exactly one DM row must exist in Postgres");
}

// ---------------------------------------------------------------------------
// 2. F2: Concurrent kick and join_call never leaves kicked user in call
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_kick_and_join_call_never_leaves_kicked_user_in_call(pool: PgPool) {
    let srv = Arc::new(TestServer::start(pool.clone()).await);
    let owner = srv.register("owner_kick_call", "owner-dev").await;
    let member = srv.register("member_kick_call", "member-dev").await;

    let group_resp = srv
        .post_json(
            &owner.tokens.access_token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: "Kick Call Race Group".to_owned(),
                member_ids: vec![member.user.id],
            },
        )
        .await;
    assert_eq!(group_resp.status(), StatusCode::CREATED);
    let group: ChatDto = group_resp.json().await.expect("group json");

    let call_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(call_resp.status(), StatusCode::CREATED);
    let started: StartCallResponse = call_resp.json().await.expect("start call json");
    let call_id = started.call.id;

    for round in 0..5 {
        if round > 0 {
            let readd_resp = srv
                .post_json(
                    &owner.tokens.access_token,
                    &format!("/api/v1/chats/{}/members", group.id),
                    &AddChatMemberRequest {
                        user_id: member.user.id,
                    },
                )
                .await;
            assert_eq!(
                readd_resp.status(),
                StatusCode::OK,
                "round {round}: re-add member"
            );
        }

        let barrier = Arc::new(Barrier::new(2));

        let srv_kick = Arc::clone(&srv);
        let bar_kick = Arc::clone(&barrier);
        let owner_tok = owner.tokens.access_token.clone();
        let kick_path = format!("/api/v1/chats/{}/members/{}", group.id, member.user.id);
        let kick_task = tokio::spawn(async move {
            bar_kick.wait().await;
            srv_kick.delete(&owner_tok, &kick_path).await.status()
        });

        let srv_join = Arc::clone(&srv);
        let bar_join = Arc::clone(&barrier);
        let member_tok = member.tokens.access_token.clone();
        let join_path = format!("/api/v1/calls/{call_id}/join");
        let join_task = tokio::spawn(async move {
            bar_join.wait().await;
            srv_join
                .post_json(
                    &member_tok,
                    &join_path,
                    &StartCallRequest { with_video: false },
                )
                .await
                .status()
        });

        let (kick_status, join_status) =
            tokio::try_join!(kick_task, join_task).expect("join kick+join_call tasks");

        assert_eq!(
            kick_status,
            StatusCode::NO_CONTENT,
            "round {round}: kick must succeed"
        );
        assert!(
            join_status == StatusCode::OK || join_status == StatusCode::FORBIDDEN,
            "round {round}: join_call must either succeed before kick or be rejected with 403, got {join_status}"
        );

        let participant_state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM call_participants WHERE call_id = $1 AND user_id = $2",
        )
        .bind(call_id)
        .bind(member.user.id)
        .fetch_optional(&pool)
        .await
        .expect("query call_participants state");

        assert!(
            matches!(participant_state.as_deref(), None | Some("left")),
            "round {round}: kicked user must never remain active in call_participants, got {participant_state:?}"
        );

        let refresh_resp = srv
            .post_empty(
                &member.tokens.access_token,
                &format!("/api/v1/calls/{call_id}/token"),
            )
            .await;
        assert_eq!(
            refresh_resp.status(),
            StatusCode::FORBIDDEN,
            "round {round}: kicked user must not be able to refresh call token"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. F6: Concurrent attachment claim across two chats / same chat
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_attachment_claim_across_two_chats_allows_only_one_owner(pool: PgPool) {
    let srv = Arc::new(TestServer::start(pool.clone()).await);
    let alice = srv.register("alice_att_race", "alice-dev").await;
    let bob = srv.register("bob_att_race", "bob-dev").await;
    let carol = srv.register("carol_att_race", "carol-dev").await;

    let chat_a = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;
    let chat_b = srv
        .create_dm(&alice.tokens.access_token, carol.user.id)
        .await;

    // Part A: concurrent claim of one attachment uploaded to chat_a across chat_a and chat_b.
    let att_cross = srv
        .upload_file(
            &alice.tokens.access_token,
            chat_a.id,
            "cross.txt",
            "text/plain",
            b"cross-chat payload".to_vec(),
        )
        .await;

    let barrier = Arc::new(Barrier::new(2));

    let srv_a = Arc::clone(&srv);
    let bar_a = Arc::clone(&barrier);
    let tok_a = alice.tokens.access_token.clone();
    let att_id = att_cross.id;
    let chat_a_id = chat_a.id;
    let task_a = tokio::spawn(async move {
        bar_a.wait().await;
        let resp = srv_a
            .post_json(
                &tok_a,
                &format!("/api/v1/chats/{chat_a_id}/messages"),
                &SendMessageRequest {
                    client_msg_id: Uuid::new_v4(),
                    body: "claim in chat A".to_owned(),
                    reply_to_id: None,
                    attachment_ids: vec![att_id],
                },
            )
            .await;
        let status = resp.status();
        let msg = if status == StatusCode::CREATED {
            Some(resp.json::<MessageDto>().await.expect("msg A json"))
        } else {
            None
        };
        (status, msg)
    });

    let srv_b = Arc::clone(&srv);
    let bar_b = Arc::clone(&barrier);
    let tok_b = alice.tokens.access_token.clone();
    let chat_b_id = chat_b.id;
    let task_b = tokio::spawn(async move {
        bar_b.wait().await;
        let resp = srv_b
            .post_json(
                &tok_b,
                &format!("/api/v1/chats/{chat_b_id}/messages"),
                &SendMessageRequest {
                    client_msg_id: Uuid::new_v4(),
                    body: "steal in chat B".to_owned(),
                    reply_to_id: None,
                    attachment_ids: vec![att_id],
                },
            )
            .await;
        resp.status()
    });

    let ((status_a, msg_a), status_b) =
        tokio::try_join!(task_a, task_b).expect("join cross-chat claim tasks");

    assert_eq!(status_a, StatusCode::CREATED, "chat A owner must succeed");
    assert_eq!(
        status_b,
        StatusCode::FORBIDDEN,
        "chat B cross-chat claim must be rejected with 403"
    );
    let msg_a = msg_a.expect("chat A message");

    let linked_msg_id: Option<Uuid> =
        sqlx::query_scalar("SELECT message_id FROM attachments WHERE id = $1")
            .bind(att_cross.id)
            .fetch_one(&pool)
            .await
            .expect("query attachment message_id");
    assert_eq!(linked_msg_id, Some(msg_a.id));

    let chat_b_msg_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE chat_id = $1")
            .bind(chat_b.id)
            .fetch_one(&pool)
            .await
            .expect("count chat B messages");
    assert_eq!(chat_b_msg_count, 0);

    // Part B: two concurrent sends claiming the same attachment within chat_a
    // with distinct client_msg_ids -> exactly 1 succeeds (201) and 1 fails (400).
    let att_same = srv
        .upload_file(
            &alice.tokens.access_token,
            chat_a.id,
            "same.txt",
            "text/plain",
            b"same-chat payload".to_vec(),
        )
        .await;

    let barrier2 = Arc::new(Barrier::new(2));
    let mut handles = Vec::with_capacity(2);
    for idx in 0..2 {
        let srv_i = Arc::clone(&srv);
        let bar_i = Arc::clone(&barrier2);
        let tok_i = alice.tokens.access_token.clone();
        let att_same_id = att_same.id;
        let chat_id = chat_a.id;
        handles.push(tokio::spawn(async move {
            bar_i.wait().await;
            let resp = srv_i
                .post_json(
                    &tok_i,
                    &format!("/api/v1/chats/{chat_id}/messages"),
                    &SendMessageRequest {
                        client_msg_id: Uuid::new_v4(),
                        body: format!("same-chat claim {idx}"),
                        reply_to_id: None,
                        attachment_ids: vec![att_same_id],
                    },
                )
                .await;
            let status = resp.status();
            if status == StatusCode::CREATED {
                let msg: MessageDto = resp.json().await.expect("winning msg json");
                (status, Some(msg.id), None)
            } else {
                let err: ApiError = resp.json().await.expect("loser err json");
                (status, None, Some(err.code))
            }
        }));
    }

    let mut winners = Vec::new();
    let mut losers = Vec::new();
    for handle in handles {
        let (status, msg_id, err_code) = handle.await.expect("same-chat claim task");
        if status == StatusCode::CREATED {
            winners.push(msg_id.expect("winner msg id"));
        } else {
            losers.push((status, err_code));
        }
    }

    assert_eq!(winners.len(), 1, "exactly one same-chat claim must succeed");
    assert_eq!(losers.len(), 1, "exactly one same-chat claim must fail");
    assert_eq!(losers[0].0, StatusCode::BAD_REQUEST);
    assert_eq!(losers[0].1, Some(ErrorCode::AttachmentInvalid));

    let same_linked_msg_id: Option<Uuid> =
        sqlx::query_scalar("SELECT message_id FROM attachments WHERE id = $1")
            .bind(att_same.id)
            .fetch_one(&pool)
            .await
            .expect("query same-chat attachment message_id");
    assert_eq!(same_linked_msg_id, Some(winners[0]));
}

// ---------------------------------------------------------------------------
// 4. F4 & F8: Message pagination and validation boundaries
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn message_pagination_and_validation_boundaries(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let alice = srv.register("alice_bounds", "alice-dev").await;
    let bob = srv.register("bob_bounds", "bob-dev").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // Seed 105 messages so limit=100 still has `has_more_before = true`.
    let mut last_msg_id = Uuid::nil();
    for idx in 1..=105 {
        let resp = srv
            .post_json(
                &alice.tokens.access_token,
                &format!("/api/v1/chats/{}/messages", dm.id),
                &SendMessageRequest {
                    client_msg_id: Uuid::new_v4(),
                    body: format!("seed-{idx:03}"),
                    reply_to_id: None,
                    attachment_ids: Vec::new(),
                },
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let msg: MessageDto = resp.json().await.expect("seed msg json");
        assert_eq!(msg.seq, idx);
        last_msg_id = msg.id;
    }

    // F4: limit=1 returns only the newest message (seq=105).
    let page_1: MessagesPageResponse = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages?limit=1", dm.id),
        )
        .await
        .json()
        .await
        .expect("limit=1 json");
    assert_eq!(page_1.messages.len(), 1);
    assert_eq!(page_1.messages[0].seq, 105);
    assert!(page_1.has_more_before);
    assert!(!page_1.has_more_after);

    // F4: limit=100 returns seq 6..=105 in ascending order.
    let page_100: MessagesPageResponse = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages?limit=100", dm.id),
        )
        .await
        .json()
        .await
        .expect("limit=100 json");
    assert_eq!(page_100.messages.len(), 100);
    assert_eq!(page_100.messages[0].seq, 6);
    assert_eq!(page_100.messages[99].seq, 105);
    assert!(page_100.has_more_before);
    assert!(!page_100.has_more_after);

    // F4: around_seq=50&limit=5 returns [48, 49, 50, 51, 52] with both has_more flags true.
    let page_around: MessagesPageResponse = srv
        .get(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages?around_seq=50&limit=5", dm.id),
        )
        .await
        .json()
        .await
        .expect("around_seq json");
    let around_seqs: Vec<i64> = page_around.messages.iter().map(|m| m.seq).collect();
    assert_eq!(around_seqs, vec![48, 49, 50, 51, 52]);
    assert!(page_around.has_more_before);
    assert!(page_around.has_more_after);

    // F4: invalid pagination parameters -> 400 Bad Request.
    for invalid_query in [
        "limit=0",
        "limit=101",
        "before_seq=10&after_seq=5",
        "before_seq=0",
        "around_seq=-1",
    ] {
        let resp = srv
            .get(
                &alice.tokens.access_token,
                &format!("/api/v1/chats/{}/messages?{invalid_query}", dm.id),
            )
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "query `{invalid_query}` must be rejected with 400"
        );
    }

    // F8: MAX_MESSAGE_LEN 4-byte emojis -> 201 Created.
    let max_emoji_body = "🚀".repeat(MAX_MESSAGE_LEN);
    assert_eq!(max_emoji_body.chars().count(), MAX_MESSAGE_LEN);
    assert_eq!(max_emoji_body.len(), MAX_MESSAGE_LEN * 4);
    let ok_max_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: max_emoji_body.clone(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            },
        )
        .await;
    assert_eq!(ok_max_resp.status(), StatusCode::CREATED);
    let ok_max_msg: MessageDto = ok_max_resp.json().await.expect("max emoji msg json");
    assert_eq!(ok_max_msg.body, max_emoji_body);

    // F8: MAX_MESSAGE_LEN + 1 4-byte emojis -> 400 Bad Request.
    let over_max_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: "🚀".repeat(MAX_MESSAGE_LEN + 1),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            },
        )
        .await;
    assert_eq!(over_max_resp.status(), StatusCode::BAD_REQUEST);

    // F8: NUL byte in body -> 400 Bad Request.
    let nul_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: "hello\0world".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            },
        )
        .await;
    assert_eq!(nul_resp.status(), StatusCode::BAD_REQUEST);

    // F8: whitespace-only body with no attachments -> 400 Bad Request.
    let ws_only_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: "   \t\n  ".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            },
        )
        .await;
    assert_eq!(ws_only_resp.status(), StatusCode::BAD_REQUEST);

    // F8: 20 unique reactions succeed, 21st unique reaction fails with 400.
    let emojis = [
        "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂", "🙂", "🙃", "😉", "😊", "😇", "🥰", "😍",
        "🤩", "😘", "😗", "😚", "😙", "🔥",
    ];
    assert_eq!(emojis.len(), MAX_REACTIONS_PER_MSG + 1);

    for (idx, emoji) in emojis.iter().take(MAX_REACTIONS_PER_MSG).enumerate() {
        let resp = srv
            .put_empty(
                &alice.tokens.access_token,
                &format!(
                    "/api/v1/chats/{}/messages/{last_msg_id}/reactions/{emoji}",
                    dm.id
                ),
            )
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::NO_CONTENT,
            "reaction #{idx} ({emoji}) must succeed"
        );
    }

    let overflow_emoji = emojis[MAX_REACTIONS_PER_MSG];
    let overflow_resp = srv
        .put_empty(
            &alice.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/messages/{last_msg_id}/reactions/{overflow_emoji}",
                dm.id
            ),
        )
        .await;
    assert_eq!(
        overflow_resp.status(),
        StatusCode::BAD_REQUEST,
        "21st unique reaction must be rejected with 400"
    );
}

// ---------------------------------------------------------------------------
// 5. F10: Last owner leaving group with active call archives chat & ends call
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn evo_leave_last_owner_archives_chat_and_ends_active_call(pool: PgPool) {
    let srv = TestServer::start(pool.clone()).await;
    let owner = srv.register("owner_last_leave", "owner-dev").await;
    let member = srv.register("member_last_leave", "member-dev").await;

    let group_resp = srv
        .post_json(
            &owner.tokens.access_token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: "Archive Active Call Group".to_owned(),
                member_ids: vec![member.user.id],
            },
        )
        .await;
    assert_eq!(group_resp.status(), StatusCode::CREATED);
    let group: ChatDto = group_resp.json().await.expect("group json");

    let start_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(start_resp.status(), StatusCode::CREATED);
    let started: StartCallResponse = start_resp.json().await.expect("start call json");
    let call_id = started.call.id;

    let join_resp = srv
        .post_json(
            &member.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/join"),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(join_resp.status(), StatusCode::OK);

    // Member leaves first: chat stays unarchived and call stays active while owner remains.
    let member_leave_resp = srv
        .delete(
            &member.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, member.user.id),
        )
        .await;
    assert_eq!(member_leave_resp.status(), StatusCode::NO_CONTENT);

    let pre_archived: bool =
        sqlx::query_scalar("SELECT archived_at IS NOT NULL FROM chats WHERE id = $1")
            .bind(group.id)
            .fetch_one(&pool)
            .await
            .expect("query pre-leave archived_at");
    assert!(
        !pre_archived,
        "chat must not be archived while owner remains"
    );

    let pre_call_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
        .bind(call_id)
        .fetch_one(&pool)
        .await
        .expect("query pre-leave call status");
    assert_eq!(
        pre_call_status, "active",
        "call must stay active while owner is still joined"
    );

    // Last remaining member (owner) leaves the group chat.
    let owner_leave_resp = srv
        .delete(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, owner.user.id),
        )
        .await;
    assert_eq!(owner_leave_resp.status(), StatusCode::NO_CONTENT);

    let chat_archived: bool =
        sqlx::query_scalar("SELECT archived_at IS NOT NULL FROM chats WHERE id = $1")
            .bind(group.id)
            .fetch_one(&pool)
            .await
            .expect("query chats.archived_at");
    assert!(
        chat_archived,
        "chats.archived_at must be NOT NULL after last owner leaves"
    );

    let call_row = sqlx::query(
        "SELECT status, ended_at IS NOT NULL AS has_ended_at, end_reason \
         FROM calls WHERE id = $1",
    )
    .bind(call_id)
    .fetch_one(&pool)
    .await
    .expect("query calls row");
    let call_status: String = call_row.try_get("status").expect("calls.status");
    let has_ended_at: bool = call_row.try_get("has_ended_at").expect("calls.ended_at");
    let end_reason: Option<String> = call_row.try_get("end_reason").expect("calls.end_reason");
    assert_eq!(call_status, "ended", "calls.status must be 'ended'");
    assert!(has_ended_at, "calls.ended_at must be NOT NULL");
    assert_eq!(end_reason.as_deref(), Some("member_removed"));

    let part_row = sqlx::query(
        "SELECT state, left_at IS NOT NULL AS has_left_at \
         FROM call_participants WHERE call_id = $1 AND user_id = $2",
    )
    .bind(call_id)
    .bind(owner.user.id)
    .fetch_one(&pool)
    .await
    .expect("query owner call_participants row");
    let part_state: String = part_row.try_get("state").expect("participant state");
    let has_left_at: bool = part_row
        .try_get("has_left_at")
        .expect("participant left_at");
    assert_eq!(part_state, "left");
    assert!(
        has_left_at,
        "owner call_participants.left_at must be NOT NULL"
    );

    // Archived chat must reject join_call, start_call, and token refresh.
    let rejoin_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/join"),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(
        rejoin_resp.status(),
        StatusCode::NOT_FOUND,
        "join_call on archived chat must be rejected with 404"
    );
    let rejoin_err: ApiError = rejoin_resp.json().await.expect("rejoin err json");
    assert_eq!(rejoin_err.code, ErrorCode::NotFound);

    let restart_resp = srv
        .post_json(
            &owner.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(
        restart_resp.status(),
        StatusCode::NOT_FOUND,
        "start_call on archived chat must be rejected with 404"
    );
    let restart_err: ApiError = restart_resp.json().await.expect("restart err json");
    assert_eq!(restart_err.code, ErrorCode::NotFound);

    let refresh_resp = srv
        .post_empty(
            &owner.tokens.access_token,
            &format!("/api/v1/calls/{call_id}/token"),
        )
        .await;
    assert_eq!(
        refresh_resp.status(),
        StatusCode::NOT_FOUND,
        "refresh_call_token on archived chat must be rejected with 404"
    );
}
