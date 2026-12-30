//! Regression tests for Task 9 Fix Round 1 (I1 lock-first TOCTOU prevention,
//! I2 `mark_read`/`mute_chat` `403 NotMember` on concurrent removal).
//!
//! Run with `DATABASE_URL=postgres://... cargo test -p rudis-server --test chats_media_regressions -- --ignored --test-threads=4`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::future::BoxFuture;
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AddChatMemberRequest, ApiError, AuthResponse, ChatDto, ChatMemberChangeKind,
    CreateGroupRequest, EditMessageRequest, ErrorCode, MarkReadRequest, MuteChatRequest,
    RegisterRequest, SendMessageRequest, ServerWsFrame, UpdateChatRequest,
};
use rudis_server::config::{
    EventHub, LiveKitClient, NoopLiveKitClient, ServerConfig, init_crypto_provider,
};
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
}

#[derive(Default)]
struct NoopEvents;

impl EventHub for NoopEvents {
    fn publish_chat_event(&self, _chat_id: Uuid, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn publish_user_event(&self, _user_id: Uuid, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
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

#[derive(Default)]
struct RecordingEvents {
    user_events: Mutex<Vec<(Uuid, ServerWsFrame)>>,
    chat_events: Mutex<Vec<(Uuid, ServerWsFrame)>>,
}

impl RecordingEvents {
    fn clear(&self) {
        self.user_events.lock().expect("user_events lock").clear();
        self.chat_events.lock().expect("chat_events lock").clear();
    }

    fn take_user_events(&self) -> Vec<(Uuid, ServerWsFrame)> {
        std::mem::take(&mut *self.user_events.lock().expect("user_events lock"))
    }

    fn take_chat_events(&self) -> Vec<(Uuid, ServerWsFrame)> {
        std::mem::take(&mut *self.chat_events.lock().expect("chat_events lock"))
    }
}

impl EventHub for RecordingEvents {
    fn publish_chat_event(&self, chat_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        self.chat_events
            .lock()
            .expect("chat_events lock")
            .push((chat_id, frame));
        Box::pin(async {})
    }

    fn publish_user_event(&self, user_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        self.user_events
            .lock()
            .expect("user_events lock")
            .push((user_id, frame));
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

async fn spawn_server(pool: PgPool) -> TestServer {
    spawn_server_with_events(pool, Arc::new(NoopEvents)).await
}

async fn spawn_server_with_events(pool: PgPool, events: Arc<dyn EventHub>) -> TestServer {
    init_crypto_provider();
    let storage_dir = std::env::temp_dir().join(format!("rudis-test-reg-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&storage_dir).expect("create storage dir");

    let mut cfg = ServerConfig::for_test([0x5Au8; 32], Vec::new());
    cfg.storage_dir = storage_dir.clone();

    let livekit: Arc<dyn LiveKitClient> = Arc::new(NoopLiveKitClient::healthy());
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

async fn wait_for_lock_waiter(pool: &PgPool, query_substring: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let pattern = format!("%{query_substring}%");
    while Instant::now() < deadline {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() \
                   AND pid <> pg_backend_pid() \
                   AND wait_event_type = 'Lock' \
                   AND query ILIKE $1 \
             )",
        )
        .bind(&pattern)
        .fetch_one(pool)
        .await
        .expect("pg_stat_activity");
        if waiting {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for lock waiter matching {query_substring:?}");
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn i1_add_member_blocks_on_chat_sequences_before_membership_check(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let charlie = register_user(&srv, "charlie").await;

    let group_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: "Race Group".to_owned(),
                member_ids: vec![bob.user.id],
            },
        )
        .await;
    assert_eq!(group_resp.status(), StatusCode::CREATED);
    let group: ChatDto = group_resp.json().await.expect("group dto");

    // Hold chat_sequences FOR UPDATE so add_member must block BEFORE require_active_member.
    let mut blocker_tx = pool.begin().await.expect("begin blocker_tx");
    sqlx::query("SELECT 1 FROM chat_sequences WHERE chat_id = $1 FOR UPDATE")
        .bind(group.id)
        .fetch_one(&mut *blocker_tx)
        .await
        .expect("lock chat_sequences");

    let client = srv.client.clone();
    let url = srv.url(&format!("/api/v1/chats/{}/members", group.id));
    let token = alice.tokens.access_token.clone();
    let charlie_id = charlie.user.id;
    let add_task = tokio::spawn(async move {
        client
            .post(url)
            .bearer_auth(token)
            .json(&AddChatMemberRequest {
                user_id: charlie_id,
            })
            .send()
            .await
            .expect("add_member request")
    });

    wait_for_lock_waiter(&pool, "FROM chat_sequences").await;

    // Simulate owner leaving while holding chat_sequences lock.
    sqlx::query("UPDATE chat_members SET left_at = now() WHERE chat_id = $1 AND user_id = $2")
        .bind(group.id)
        .bind(alice.user.id)
        .execute(&mut *blocker_tx)
        .await
        .expect("mark alice left");
    sqlx::query("UPDATE chat_members SET role = 'owner' WHERE chat_id = $1 AND user_id = $2")
        .bind(group.id)
        .bind(bob.user.id)
        .execute(&mut *blocker_tx)
        .await
        .expect("promote bob");
    blocker_tx.commit().await.expect("commit blocker_tx");

    let resp = add_task.await.expect("join add_task");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let err: ApiError = resp.json().await.expect("api error");
    assert_eq!(err.code, ErrorCode::NotMember);

    let charlie_present: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chat_members WHERE chat_id = $1 AND user_id = $2 AND left_at IS NULL)",
    )
    .bind(group.id)
    .bind(charlie.user.id)
    .fetch_one(&pool)
    .await
    .expect("check charlie");
    assert!(
        !charlie_present,
        "charlie must not be added after owner left"
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn i1_send_message_blocks_on_chat_sequences_before_membership_check(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;

    let group_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: "Msg Race Group".to_owned(),
                member_ids: vec![bob.user.id],
            },
        )
        .await;
    assert_eq!(group_resp.status(), StatusCode::CREATED);
    let group: ChatDto = group_resp.json().await.expect("group dto");

    let mut blocker_tx = pool.begin().await.expect("begin blocker_tx");
    sqlx::query("SELECT 1 FROM chat_sequences WHERE chat_id = $1 FOR UPDATE")
        .bind(group.id)
        .fetch_one(&mut *blocker_tx)
        .await
        .expect("lock chat_sequences");

    let client = srv.client.clone();
    let url = srv.url(&format!("/api/v1/chats/{}/messages", group.id));
    let token = bob.tokens.access_token.clone();
    let send_task = tokio::spawn(async move {
        client
            .post(url)
            .bearer_auth(token)
            .json(&SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: "should not land after kick".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            })
            .send()
            .await
            .expect("send_message request")
    });

    wait_for_lock_waiter(&pool, "FROM chat_sequences").await;

    sqlx::query("UPDATE chat_members SET left_at = now() WHERE chat_id = $1 AND user_id = $2")
        .bind(group.id)
        .bind(bob.user.id)
        .execute(&mut *blocker_tx)
        .await
        .expect("kick bob");
    blocker_tx.commit().await.expect("commit blocker_tx");

    let resp = send_task.await.expect("join send_task");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let err: ApiError = resp.json().await.expect("api error");
    assert_eq!(err.code, ErrorCode::NotMember);

    let msg_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE chat_id = $1")
        .bind(group.id)
        .fetch_one(&pool)
        .await
        .expect("count messages");
    assert_eq!(msg_count, 0);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn i1_concurrent_add_member_vs_owner_self_leave_serializes_cleanly(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;
    let charlie = register_user(&srv, "charlie").await;

    let group_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: "Concurrent Group".to_owned(),
                member_ids: vec![bob.user.id],
            },
        )
        .await;
    assert_eq!(group_resp.status(), StatusCode::CREATED);
    let group: ChatDto = group_resp.json().await.expect("group dto");

    let add_path = format!("/api/v1/chats/{}/members", group.id);
    let add_body = AddChatMemberRequest {
        user_id: charlie.user.id,
    };
    let leave_path = format!("/api/v1/chats/{}/members/{}", group.id, alice.user.id);
    let add_fut = srv.post_json(&alice.tokens.access_token, &add_path, &add_body);
    let leave_fut = srv.delete(&alice.tokens.access_token, &leave_path);
    let (add_resp, leave_resp) = tokio::join!(add_fut, leave_fut);

    assert_eq!(leave_resp.status(), StatusCode::NO_CONTENT);
    assert!(
        add_resp.status() == StatusCode::OK || add_resp.status() == StatusCode::FORBIDDEN,
        "unexpected add_member status: {}",
        add_resp.status()
    );
    if add_resp.status() == StatusCode::FORBIDDEN {
        let err: ApiError = add_resp.json().await.expect("api error");
        assert_eq!(err.code, ErrorCode::NotMember);
    }
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn i1_nonexistent_chat_returns_404_across_all_mutating_handlers(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let alice = register_user(&srv, "alice").await;
    let missing_chat = Uuid::new_v4();
    let missing_msg = Uuid::new_v4();

    let responses = [
        srv.patch_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}"),
            &UpdateChatRequest {
                title: "New Title".to_owned(),
            },
        )
        .await,
        srv.post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}/members"),
            &AddChatMemberRequest {
                user_id: alice.user.id,
            },
        )
        .await,
        srv.delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}/members/{}", alice.user.id),
        )
        .await,
        srv.post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}/messages"),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: "hello".to_owned(),
                reply_to_id: None,
                attachment_ids: Vec::new(),
            },
        )
        .await,
        srv.patch_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}/messages/{missing_msg}"),
            &EditMessageRequest {
                body: "edited".to_owned(),
            },
        )
        .await,
        srv.delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}/messages/{missing_msg}"),
        )
        .await,
        srv.put_empty(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}/messages/{missing_msg}/reactions/%F0%9F%91%8D"),
        )
        .await,
        srv.delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{missing_chat}/messages/{missing_msg}/reactions/%F0%9F%91%8D"),
        )
        .await,
    ];

    for resp in responses {
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let err: ApiError = resp.json().await.expect("api error");
        assert_eq!(err.code, ErrorCode::NotFound);
    }
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn i2_mark_read_and_mute_chat_return_403_not_member_on_concurrent_kick(pool: PgPool) {
    let srv = spawn_server(pool.clone()).await;
    let alice = register_user(&srv, "alice").await;
    let bob = register_user(&srv, "bob").await;

    let group_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: "Read/Mute Race".to_owned(),
                member_ids: vec![bob.user.id],
            },
        )
        .await;
    assert_eq!(group_resp.status(), StatusCode::CREATED);
    let group: ChatDto = group_resp.json().await.expect("group dto");

    // 1. Race mark_read against concurrent kick between require_active_member and UPDATE.
    {
        let mut blocker_tx = pool.begin().await.expect("begin blocker_tx");
        sqlx::query("SELECT 1 FROM chat_members WHERE chat_id = $1 AND user_id = $2 FOR UPDATE")
            .bind(group.id)
            .bind(bob.user.id)
            .fetch_one(&mut *blocker_tx)
            .await
            .expect("lock bob membership");

        let client = srv.client.clone();
        let url = srv.url(&format!("/api/v1/chats/{}/read", group.id));
        let token = bob.tokens.access_token.clone();
        let read_task = tokio::spawn(async move {
            client
                .post(url)
                .bearer_auth(token)
                .json(&MarkReadRequest { last_read_seq: 1 })
                .send()
                .await
                .expect("mark_read request")
        });

        wait_for_lock_waiter(&pool, "UPDATE chat_members cm").await;

        sqlx::query("UPDATE chat_members SET left_at = now() WHERE chat_id = $1 AND user_id = $2")
            .bind(group.id)
            .bind(bob.user.id)
            .execute(&mut *blocker_tx)
            .await
            .expect("kick bob");
        blocker_tx.commit().await.expect("commit blocker_tx");

        let resp = read_task.await.expect("join read_task");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let err: ApiError = resp.json().await.expect("api error");
        assert_eq!(err.code, ErrorCode::NotMember);
    }

    // Re-add bob so we can test the identical race for mute_chat.
    let readd = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group.id),
            &AddChatMemberRequest {
                user_id: bob.user.id,
            },
        )
        .await;
    assert_eq!(readd.status(), StatusCode::OK);

    // 2. Race mute_chat against concurrent kick between require_active_member and UPDATE.
    {
        let mut blocker_tx = pool.begin().await.expect("begin blocker_tx");
        sqlx::query("SELECT 1 FROM chat_members WHERE chat_id = $1 AND user_id = $2 FOR UPDATE")
            .bind(group.id)
            .bind(bob.user.id)
            .fetch_one(&mut *blocker_tx)
            .await
            .expect("lock bob membership");

        let client = srv.client.clone();
        let url = srv.url(&format!("/api/v1/chats/{}/mute", group.id));
        let token = bob.tokens.access_token.clone();
        let mute_task = tokio::spawn(async move {
            client
                .patch(url)
                .bearer_auth(token)
                .json(&MuteChatRequest {
                    muted_until: Some(Utc::now() + chrono::Duration::hours(1)),
                })
                .send()
                .await
                .expect("mute_chat request")
        });

        wait_for_lock_waiter(&pool, "SET muted_until").await;

        sqlx::query("UPDATE chat_members SET left_at = now() WHERE chat_id = $1 AND user_id = $2")
            .bind(group.id)
            .bind(bob.user.id)
            .execute(&mut *blocker_tx)
            .await
            .expect("kick bob");
        blocker_tx.commit().await.expect("commit blocker_tx");

        let resp = mute_task.await.expect("join mute_task");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let err: ApiError = resp.json().await.expect("api error");
        assert_eq!(err.code, ErrorCode::NotMember);
    }

    // 3. Subsequent calls after kick also return 403 NotMember.
    let read_after = srv
        .post_json(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/read", group.id),
            &MarkReadRequest { last_read_seq: 1 },
        )
        .await;
    assert_eq!(read_after.status(), StatusCode::FORBIDDEN);
    let err: ApiError = read_after.json().await.expect("api error");
    assert_eq!(err.code, ErrorCode::NotMember);

    let mute_after = srv
        .patch_json(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/mute", group.id),
            &MuteChatRequest { muted_until: None },
        )
        .await;
    assert_eq!(mute_after.status(), StatusCode::FORBIDDEN);
    let err: ApiError = mute_after.json().await.expect("api error");
    assert_eq!(err.code, ErrorCode::NotMember);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn add_member_emits_chat_created_user_event_for_initial_and_readd(pool: PgPool) {
    let events = Arc::new(RecordingEvents::default());
    let srv = spawn_server_with_events(pool, Arc::clone(&events) as Arc<dyn EventHub>).await;
    let alice = register_user(&srv, "alice_s1").await;
    let bob = register_user(&srv, "bob_s1").await;

    let group_resp = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/chats/group",
            &CreateGroupRequest {
                title: "S1 Group".to_owned(),
                member_ids: Vec::new(),
            },
        )
        .await;
    assert_eq!(group_resp.status(), StatusCode::CREATED);
    let group: ChatDto = group_resp.json().await.expect("group dto");

    // 1. Initial add emits personal ChatCreated to Bob plus ChatMemberChanged(Added) to the chat.
    events.clear();
    let add_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group.id),
            &AddChatMemberRequest {
                user_id: bob.user.id,
            },
        )
        .await;
    assert_eq!(add_resp.status(), StatusCode::OK);

    let user_evs = events.take_user_events();
    assert!(
        user_evs.iter().any(|(uid, frame)| {
            *uid == bob.user.id
                && matches!(
                    frame,
                    ServerWsFrame::ChatCreated { chat }
                        if chat.id == group.id && chat.title.as_deref() == Some("S1 Group")
                )
        }),
        "expected ChatCreated user event for newly added member, got {user_evs:?}"
    );
    let chat_evs = events.take_chat_events();
    assert!(
        chat_evs.iter().any(|(cid, frame)| {
            *cid == group.id
                && matches!(
                    frame,
                    ServerWsFrame::ChatMemberChanged {
                        user_id,
                        change: ChatMemberChangeKind::Added,
                        ..
                    } if *user_id == bob.user.id
                )
        }),
        "expected ChatMemberChanged(Added) chat event, got {chat_evs:?}"
    );

    // 2. Kick Bob, then re-add Bob -> must emit personal ChatCreated again.
    let kick_resp = srv
        .delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/members/{}", group.id, bob.user.id),
        )
        .await;
    assert_eq!(kick_resp.status(), StatusCode::NO_CONTENT);

    events.clear();
    let readd_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/members", group.id),
            &AddChatMemberRequest {
                user_id: bob.user.id,
            },
        )
        .await;
    assert_eq!(readd_resp.status(), StatusCode::OK);

    let readd_user_evs = events.take_user_events();
    assert!(
        readd_user_evs.iter().any(|(uid, frame)| {
            *uid == bob.user.id
                && matches!(frame, ServerWsFrame::ChatCreated { chat } if chat.id == group.id)
        }),
        "expected ChatCreated user event for re-added member, got {readd_user_evs:?}"
    );
}
