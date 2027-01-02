//! Integration tests for server-side IDOR/isolation, concurrent member removal vs message/attachment
//! sends, hostile attachment uploads, pagination/edit/delete/unicode edge cases, and
//! telemetry/diagnostics boundary inputs against the real `rudis-server` router and PostgreSQL.
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test evo_server_races_and_edges -- --ignored --test-threads=4`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use reqwest::header::CONTENT_TYPE;
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    AttachmentDto, AuthResponse, ChatDto, CreateDmRequest, CreateGroupRequest,
    DiagnosticReportKind, DiagnosticReportRequest, EditMessageRequest,
    MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES, MAX_MESSAGE_LEN, MAX_TELEMETRY_BATCH_EVENTS, MessageDto,
    MessagesPageResponse, RegisterRequest, SendMessageRequest, StartCallRequest, StartCallResponse,
    TelemetryBatchRequest, TelemetryBatchResponse, TelemetryEventInput, TelemetryEventKind,
};
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tokio::sync::Barrier;
use uuid::Uuid;

/// Valid 1x1 transparent GIF89a (same minimal payload validated in `routes_attachments`).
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
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-evo-server-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let mut cfg = ServerConfig::for_test([0x71u8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.livekit_public_url = "wss://chat.example.test/livekit".to_owned();
        cfg.livekit_api_key = "evo-lk-key".to_owned();
        cfg.livekit_api_secret = "evo-lk-secret-32-bytes-minimum!!".to_owned();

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

    async fn register(&self, username: &str) -> AuthResponse {
        let resp = self
            .client
            .post(self.url("/api/v1/auth/register"))
            .json(&RegisterRequest {
                username: username.to_owned(),
                display_name: username.to_owned(),
                password: "StrongPassword123!".to_owned(),
                device_label: "evo-test-device".to_owned(),
                invite_code: Some(self.static_invite.clone()),
            })
            .send()
            .await
            .expect("register");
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

    async fn post_raw_json(&self, token: &str, path: &str, raw_body: &'static str) -> Response {
        self.client
            .post(self.url(path))
            .bearer_auth(token)
            .header(CONTENT_TYPE, "application/json")
            .body(raw_body)
            .send()
            .await
            .expect("POST raw json")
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

fn assert_forbidden_or_not_found(status: StatusCode, label: &str) {
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "{label}: expected 403 or 404, got {status}"
    );
}

fn assert_client_error_no_500(status: StatusCode, label: &str) {
    assert!(
        status.is_client_error(),
        "{label}: expected 4xx client error, got {status}"
    );
    assert!(
        !status.is_server_error(),
        "{label}: server returned 5xx ({status})"
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn idor_chat_messages_attachments_and_calls_isolation(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let alice = srv.register("idor_alice").await;
    let bob = srv.register("idor_bob").await;
    let charlie = srv.register("idor_charlie").await;

    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // Alice uploads an image attachment and a raw file attachment, then links them to a DM message.
    let img_resp = srv
        .upload(
            &alice.tokens.access_token,
            dm.id,
            "image",
            "tiny.gif",
            "image/gif",
            MINIMAL_GIF.to_vec(),
        )
        .await;
    assert_eq!(img_resp.status(), StatusCode::CREATED);
    let img_att: AttachmentDto = img_resp.json().await.expect("img attachment dto");

    let file_resp = srv
        .upload(
            &alice.tokens.access_token,
            dm.id,
            "file",
            "secret.txt",
            "text/plain",
            b"private payload".to_vec(),
        )
        .await;
    assert_eq!(file_resp.status(), StatusCode::CREATED);
    let file_att: AttachmentDto = file_resp.json().await.expect("file attachment dto");

    let msg_resp = srv
        .send_msg(
            &alice.tokens.access_token,
            dm.id,
            "private dm message",
            vec![img_att.id, file_att.id],
        )
        .await;
    assert_eq!(msg_resp.status(), StatusCode::CREATED);
    let msg: MessageDto = msg_resp.json().await.expect("msg dto");

    // Start a DM call and a private group call (Alice + Bob only).
    let dm_call_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", dm.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(dm_call_resp.status(), StatusCode::CREATED);
    let dm_call: StartCallResponse = dm_call_resp.json().await.expect("dm call dto");

    let group = srv
        .create_group(
            &alice.tokens.access_token,
            "Private Room",
            vec![bob.user.id],
        )
        .await;
    let group_call_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
            &StartCallRequest { with_video: false },
        )
        .await;
    assert_eq!(group_call_resp.status(), StatusCode::CREATED);
    let group_call: StartCallResponse = group_call_resp.json().await.expect("group call dto");

    // (a) Charlie cannot read DM or group history.
    assert_forbidden_or_not_found(
        srv.get(
            &charlie.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id),
        )
        .await
        .status(),
        "charlie read dm history",
    );
    assert_forbidden_or_not_found(
        srv.get(
            &charlie.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", group.id),
        )
        .await
        .status(),
        "charlie read group history",
    );

    // (b) Charlie cannot send a message or upload an attachment into the DM.
    assert_forbidden_or_not_found(
        srv.send_msg(&charlie.tokens.access_token, dm.id, "intrusion", Vec::new())
            .await
            .status(),
        "charlie send dm message",
    );
    assert_forbidden_or_not_found(
        srv.upload(
            &charlie.tokens.access_token,
            dm.id,
            "file",
            "intrude.bin",
            "application/octet-stream",
            b"nope".to_vec(),
        )
        .await
        .status(),
        "charlie upload dm attachment",
    );

    // (c) Charlie cannot download either attachment from the DM.
    assert_forbidden_or_not_found(
        srv.get(
            &charlie.tokens.access_token,
            &format!("/api/v1/attachments/{}", img_att.id),
        )
        .await
        .status(),
        "charlie download image attachment",
    );
    assert_forbidden_or_not_found(
        srv.get(
            &charlie.tokens.access_token,
            &format!("/api/v1/attachments/{}", file_att.id),
        )
        .await
        .status(),
        "charlie download file attachment",
    );

    // (d) Charlie cannot edit or delete Alice's message.
    assert_forbidden_or_not_found(
        srv.patch_json(
            &charlie.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, msg.id),
            &EditMessageRequest {
                body: "tampered".to_owned(),
            },
        )
        .await
        .status(),
        "charlie edit alice message",
    );
    assert_forbidden_or_not_found(
        srv.delete(
            &charlie.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, msg.id),
        )
        .await
        .status(),
        "charlie delete alice message",
    );

    // (e) Charlie cannot accept/decline the DM call, join the group call, or start a call in the group.
    assert_forbidden_or_not_found(
        srv.post_json(
            &charlie.tokens.access_token,
            &format!("/api/v1/calls/{}/accept", dm_call.call.id),
            &StartCallRequest { with_video: false },
        )
        .await
        .status(),
        "charlie accept dm call",
    );
    assert_forbidden_or_not_found(
        srv.client
            .post(srv.url(&format!("/api/v1/calls/{}/decline", dm_call.call.id)))
            .bearer_auth(&charlie.tokens.access_token)
            .send()
            .await
            .expect("decline")
            .status(),
        "charlie decline dm call",
    );
    assert_forbidden_or_not_found(
        srv.post_json(
            &charlie.tokens.access_token,
            &format!("/api/v1/calls/{}/join", group_call.call.id),
            &StartCallRequest { with_video: false },
        )
        .await
        .status(),
        "charlie join group call",
    );
    assert_forbidden_or_not_found(
        srv.post_json(
            &charlie.tokens.access_token,
            &format!("/api/v1/chats/{}/calls", group.id),
            &StartCallRequest { with_video: false },
        )
        .await
        .status(),
        "charlie start call in private group",
    );

    // Positive control: Bob (member) can read DM and download attachment, but cannot edit/delete Alice's message.
    assert_eq!(
        srv.get(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", dm.id)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        srv.get(
            &bob.tokens.access_token,
            &format!("/api/v1/attachments/{}", file_att.id)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        srv.patch_json(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, msg.id),
            &EditMessageRequest {
                body: "bob edit".to_owned(),
            },
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        srv.delete(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, msg.id),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_member_removal_vs_message_and_attachment_send(pool: PgPool) {
    let srv = Arc::new(TestServer::start(pool.clone()).await);
    let alice = srv.register("race_owner").await;
    let bob = srv.register("race_member").await;

    let group = srv
        .create_group(&alice.tokens.access_token, "Race Group", vec![bob.user.id])
        .await;

    // Pre-upload an attachment as Bob so one racing send also links an attachment.
    let pre_att_resp = srv
        .upload(
            &bob.tokens.access_token,
            group.id,
            "file",
            "pre.txt",
            "text/plain",
            b"pre-uploaded".to_vec(),
        )
        .await;
    assert_eq!(pre_att_resp.status(), StatusCode::CREATED);
    let pre_att: AttachmentDto = pre_att_resp.json().await.expect("pre attachment dto");

    let barrier = Arc::new(Barrier::new(4));

    let kick_fut = {
        let srv = Arc::clone(&srv);
        let barrier = Arc::clone(&barrier);
        let token = alice.tokens.access_token.clone();
        let group_id = group.id;
        let bob_id = bob.user.id;
        async move {
            barrier.wait().await;
            srv.delete(
                &token,
                &format!("/api/v1/chats/{group_id}/members/{bob_id}"),
            )
            .await
            .status()
        }
    };

    let send_text_fut = {
        let srv = Arc::clone(&srv);
        let barrier = Arc::clone(&barrier);
        let token = bob.tokens.access_token.clone();
        let group_id = group.id;
        async move {
            barrier.wait().await;
            srv.send_msg(&token, group_id, "racing text", Vec::new())
                .await
                .status()
        }
    };

    let send_with_att_fut = {
        let srv = Arc::clone(&srv);
        let barrier = Arc::clone(&barrier);
        let token = bob.tokens.access_token.clone();
        let group_id = group.id;
        let att_id = pre_att.id;
        async move {
            barrier.wait().await;
            srv.send_msg(&token, group_id, "racing with attachment", vec![att_id])
                .await
                .status()
        }
    };

    let upload_att_fut = {
        let srv = Arc::clone(&srv);
        let barrier = Arc::clone(&barrier);
        let token = bob.tokens.access_token.clone();
        let group_id = group.id;
        async move {
            barrier.wait().await;
            srv.upload(
                &token,
                group_id,
                "file",
                "race.bin",
                "application/octet-stream",
                b"racing bytes".to_vec(),
            )
            .await
            .status()
        }
    };

    let (kick_status, text_status, att_msg_status, upload_status) =
        tokio::join!(kick_fut, send_text_fut, send_with_att_fut, upload_att_fut);

    assert_eq!(kick_status, StatusCode::NO_CONTENT);
    for (label, status) in [
        ("racing text send", text_status),
        ("racing attachment send", att_msg_status),
        ("racing attachment upload", upload_status),
    ] {
        assert!(
            !status.is_server_error(),
            "{label} returned server error {status}"
        );
        assert!(
            status == StatusCode::CREATED
                || status == StatusCode::FORBIDDEN
                || status == StatusCode::NOT_FOUND,
            "{label}: unexpected status {status}"
        );
    }

    // After removal has committed, every subsequent action by Bob in the group must be rejected.
    assert_forbidden_or_not_found(
        srv.send_msg(&bob.tokens.access_token, group.id, "after kick", Vec::new())
            .await
            .status(),
        "post-kick send message",
    );
    assert_forbidden_or_not_found(
        srv.upload(
            &bob.tokens.access_token,
            group.id,
            "file",
            "after.bin",
            "application/octet-stream",
            b"after".to_vec(),
        )
        .await
        .status(),
        "post-kick upload attachment",
    );
    assert_forbidden_or_not_found(
        srv.get(
            &bob.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", group.id),
        )
        .await
        .status(),
        "post-kick read history",
    );

    // Verify DB sequence integrity: last_msg_seq matches stored messages with contiguous 1..=N.
    let seqs: Vec<i64> =
        sqlx::query_scalar("SELECT seq FROM messages WHERE chat_id = $1 ORDER BY seq ASC")
            .bind(group.id)
            .fetch_all(&pool)
            .await
            .expect("query message seqs");
    let expected_seqs: Vec<i64> = (1..=i64::try_from(seqs.len()).expect("len fits i64")).collect();
    assert_eq!(
        seqs, expected_seqs,
        "message sequences must remain contiguous"
    );

    let last_msg_seq: i64 =
        sqlx::query_scalar("SELECT last_msg_seq FROM chat_sequences WHERE chat_id = $1")
            .bind(group.id)
            .fetch_one(&pool)
            .await
            .expect("query last_msg_seq");
    assert_eq!(
        last_msg_seq,
        i64::try_from(seqs.len()).expect("len fits i64"),
        "chat_sequences.last_msg_seq must equal actual message count"
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn hostile_attachment_uploads_rejected_without_500(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let alice = srv.register("att_alice").await;
    let bob = srv.register("att_bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    // 1. GIF decompression bomb header claiming 65535x65535 logical screen.
    let mut gif_bomb = b"GIF89a".to_vec();
    gif_bomb.extend_from_slice(&u16::MAX.to_le_bytes());
    gif_bomb.extend_from_slice(&u16::MAX.to_le_bytes());
    gif_bomb.extend_from_slice(&[0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x3B]);
    assert_client_error_no_500(
        srv.upload(
            &alice.tokens.access_token,
            dm.id,
            "image",
            "bomb.gif",
            "image/gif",
            gif_bomb,
        )
        .await
        .status(),
        "gif 65535x65535 decompression bomb",
    );

    // 2. Truncated PNG (signature + incomplete IHDR chunk).
    let truncated_png = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00,
    ];
    assert_client_error_no_500(
        srv.upload(
            &alice.tokens.access_token,
            dm.id,
            "image",
            "broken.png",
            "image/png",
            truncated_png,
        )
        .await
        .status(),
        "truncated png",
    );

    // 3. Truncated GIF.
    assert_client_error_no_500(
        srv.upload(
            &alice.tokens.access_token,
            dm.id,
            "image",
            "broken.gif",
            "image/gif",
            b"GIF89a\x01\x00".to_vec(),
        )
        .await
        .status(),
        "truncated gif",
    );

    // 4. Wrong MIME / plain text disguised as image/png in mode=image.
    assert_client_error_no_500(
        srv.upload(
            &alice.tokens.access_token,
            dm.id,
            "image",
            "fake.png",
            "image/png",
            b"<html><script>alert(1)</script></html>".to_vec(),
        )
        .await
        .status(),
        "wrong mime disguised as png",
    );

    // 5. Empty files in both image and file modes.
    assert_client_error_no_500(
        srv.upload(
            &alice.tokens.access_token,
            dm.id,
            "image",
            "empty.png",
            "image/png",
            Vec::new(),
        )
        .await
        .status(),
        "empty image upload",
    );
    assert_client_error_no_500(
        srv.upload(
            &alice.tokens.access_token,
            dm.id,
            "file",
            "empty.bin",
            "application/octet-stream",
            Vec::new(),
        )
        .await
        .status(),
        "empty file upload",
    );

    // 6. Active HTML MIME in mode=file must never 500 and must be sanitized away from text/html.
    let html_resp = srv
        .upload(
            &alice.tokens.access_token,
            dm.id,
            "file",
            "page.html",
            "text/html",
            b"<h1>hello</h1>".to_vec(),
        )
        .await;
    assert!(
        !html_resp.status().is_server_error(),
        "html file upload returned 5xx: {}",
        html_resp.status()
    );
    if html_resp.status() == StatusCode::CREATED {
        let dto: AttachmentDto = html_resp.json().await.expect("html file dto");
        assert_eq!(
            dto.mime_type, "application/octet-stream",
            "active text/html MIME must be sanitized"
        );
    }

    // Sanity check: server still accepts valid uploads after hostile payloads.
    let ok_resp = srv
        .upload(
            &alice.tokens.access_token,
            dm.id,
            "image",
            "ok.gif",
            "image/gif",
            MINIMAL_GIF.to_vec(),
        )
        .await;
    assert_eq!(ok_resp.status(), StatusCode::CREATED);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn message_pagination_edit_delete_and_unicode_edges(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let alice = srv.register("edge_alice").await;
    let bob = srv.register("edge_bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    let mut msgs = Vec::with_capacity(5);
    for i in 1..=5 {
        let resp = srv
            .send_msg(
                &alice.tokens.access_token,
                dm.id,
                &format!("msg-{i}"),
                Vec::new(),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        msgs.push(resp.json::<MessageDto>().await.expect("msg dto"));
    }

    // Delete the middle message (seq = 3) which will be used as the pagination cursor.
    let mid = &msgs[2];
    let del_resp = srv
        .delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, mid.id),
        )
        .await;
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    // Pagination using the deleted message's seq as before_seq / after_seq / around_seq.
    let before_resp = srv
        .get(
            &alice.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/messages?before_seq={}&limit=10",
                dm.id, mid.seq
            ),
        )
        .await;
    assert_eq!(before_resp.status(), StatusCode::OK);
    let before_page: MessagesPageResponse = before_resp.json().await.expect("before page");
    let before_seqs: Vec<i64> = before_page.messages.iter().map(|m| m.seq).collect();
    assert_eq!(before_seqs, vec![1, 2]);
    assert!(before_page.has_more_after);

    let after_resp = srv
        .get(
            &alice.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/messages?after_seq={}&limit=10",
                dm.id, mid.seq
            ),
        )
        .await;
    assert_eq!(after_resp.status(), StatusCode::OK);
    let after_page: MessagesPageResponse = after_resp.json().await.expect("after page");
    let after_seqs: Vec<i64> = after_page.messages.iter().map(|m| m.seq).collect();
    assert_eq!(after_seqs, vec![4, 5]);
    assert!(after_page.has_more_before);

    let around_resp = srv
        .get(
            &alice.tokens.access_token,
            &format!(
                "/api/v1/chats/{}/messages?around_seq={}&limit=5",
                dm.id, mid.seq
            ),
        )
        .await;
    assert_eq!(around_resp.status(), StatusCode::OK);
    let around_page: MessagesPageResponse = around_resp.json().await.expect("around page");
    let tombstoned = around_page
        .messages
        .iter()
        .find(|m| m.id == mid.id)
        .expect("deleted tombstone present in around_seq page");
    assert!(tombstoned.deleted_at.is_some());
    assert!(tombstoned.body.is_empty());

    // Invalid pagination cursors must return 4xx, never 5xx.
    for query in [
        "before_seq=0",
        "before_seq=3&after_seq=1",
        "limit=0",
        "limit=999",
    ] {
        assert_client_error_no_500(
            srv.get(
                &alice.tokens.access_token,
                &format!("/api/v1/chats/{}/messages?{query}", dm.id),
            )
            .await
            .status(),
            query,
        );
    }

    // Editing an already-deleted message must fail with 4xx, never 200 or 5xx.
    assert_client_error_no_500(
        srv.patch_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, mid.id),
            &EditMessageRequest {
                body: "revive attempt".to_owned(),
            },
        )
        .await
        .status(),
        "edit deleted message",
    );

    // Double delete must fail consistently with 4xx, never 5xx.
    assert_client_error_no_500(
        srv.delete(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages/{}", dm.id, mid.id),
        )
        .await
        .status(),
        "double delete message",
    );

    // NUL byte in message body must be rejected with 4xx (never Postgres 500).
    assert_client_error_no_500(
        srv.send_msg(
            &alice.tokens.access_token,
            dm.id,
            "hello\0world",
            Vec::new(),
        )
        .await
        .status(),
        "nul byte in message body",
    );

    // Max-length multibyte emoji message succeeds; MAX_MESSAGE_LEN + 1 fails with 4xx.
    let max_emoji = "🦀".repeat(MAX_MESSAGE_LEN);
    let max_resp = srv
        .send_msg(&alice.tokens.access_token, dm.id, &max_emoji, Vec::new())
        .await;
    assert_eq!(max_resp.status(), StatusCode::CREATED);
    let max_dto: MessageDto = max_resp.json().await.expect("max emoji dto");
    assert_eq!(max_dto.body, max_emoji);

    let over_max_emoji = "🦀".repeat(MAX_MESSAGE_LEN + 1);
    assert_client_error_no_500(
        srv.send_msg(
            &alice.tokens.access_token,
            dm.id,
            &over_max_emoji,
            Vec::new(),
        )
        .await
        .status(),
        "over max length emoji message",
    );

    // Complex ZWJ emoji + combining accents + RTL override round-trips cleanly.
    let complex_unicode = "👨‍👩‍👧‍👦 café \u{202E}rtl-test 🇺🇦";
    let uni_resp = srv
        .send_msg(
            &alice.tokens.access_token,
            dm.id,
            complex_unicode,
            Vec::new(),
        )
        .await;
    assert_eq!(uni_resp.status(), StatusCode::CREATED);
    let uni_dto: MessageDto = uni_resp.json().await.expect("unicode dto");
    assert_eq!(uni_dto.body, complex_unicode);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn telemetry_and_diagnostics_malformed_and_boundary_inputs(pool: PgPool) {
    let srv = TestServer::start(pool).await;
    let alice = srv.register("obs_alice").await;
    let now = Utc::now();

    let valid_event = TelemetryEventInput {
        kind: TelemetryEventKind::CallSample,
        occurred_at: now,
        rtt_ms: Some(32),
        jitter_ms: Some(4),
        packet_loss_pct: Some(0.5),
        message_e2e_ms: None,
        error_code: None,
        client_version: Some("0.2.1".to_owned()),
        platform: Some("linux".to_owned()),
        call_id: None,
        session_id: None,
        os_version: None,
        detail: None,
        metrics_json: None,
    };

    // Telemetry: malformed JSON -> 4xx.
    assert_client_error_no_500(
        srv.post_raw_json(
            &alice.tokens.access_token,
            "/api/v1/telemetry",
            "{broken json",
        )
        .await
        .status(),
        "telemetry malformed json",
    );

    // Telemetry: empty batch -> 4xx.
    assert_client_error_no_500(
        srv.post_json(
            &alice.tokens.access_token,
            "/api/v1/telemetry",
            &TelemetryBatchRequest { events: Vec::new() },
        )
        .await
        .status(),
        "telemetry empty batch",
    );

    // Telemetry: oversized batch (> MAX_TELEMETRY_BATCH_EVENTS) -> 4xx.
    assert_client_error_no_500(
        srv.post_json(
            &alice.tokens.access_token,
            "/api/v1/telemetry",
            &TelemetryBatchRequest {
                events: vec![valid_event.clone(); MAX_TELEMETRY_BATCH_EVENTS + 1],
            },
        )
        .await
        .status(),
        "telemetry oversized batch",
    );

    // Telemetry: NUL byte inside detail -> 4xx.
    let mut nul_event = valid_event.clone();
    nul_event.detail = Some("bad\0detail".to_owned());
    assert_client_error_no_500(
        srv.post_json(
            &alice.tokens.access_token,
            "/api/v1/telemetry",
            &TelemetryBatchRequest {
                events: vec![nul_event],
            },
        )
        .await
        .status(),
        "telemetry nul detail",
    );

    // Telemetry: valid batch -> 200 OK.
    let ok_tel = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/telemetry",
            &TelemetryBatchRequest {
                events: vec![valid_event],
            },
        )
        .await;
    assert_eq!(ok_tel.status(), StatusCode::OK);
    let tel_body: TelemetryBatchResponse = ok_tel.json().await.expect("telemetry response");
    assert_eq!(tel_body.accepted, 1);

    // Diagnostics: malformed JSON -> 4xx.
    assert_client_error_no_500(
        srv.post_raw_json(
            &alice.tokens.access_token,
            "/api/v1/diagnostics/report",
            "{\"kind\":",
        )
        .await
        .status(),
        "diagnostics malformed json",
    );

    // Diagnostics: empty summary -> 4xx.
    assert_client_error_no_500(
        srv.post_json(
            &alice.tokens.access_token,
            "/api/v1/diagnostics/report",
            &DiagnosticReportRequest {
                kind: DiagnosticReportKind::ManualBundle,
                occurred_at: now,
                client_version: Some("0.2.1".to_owned()),
                platform: Some("linux".to_owned()),
                os_version: None,
                call_id: None,
                summary: "   ".to_owned(),
                log_excerpt: "log line".to_owned(),
                metadata_json: None,
            },
        )
        .await
        .status(),
        "diagnostics empty summary",
    );

    // Diagnostics: oversized log_excerpt -> 4xx.
    assert_client_error_no_500(
        srv.post_json(
            &alice.tokens.access_token,
            "/api/v1/diagnostics/report",
            &DiagnosticReportRequest {
                kind: DiagnosticReportKind::Crash,
                occurred_at: now,
                client_version: Some("0.2.1".to_owned()),
                platform: Some("linux".to_owned()),
                os_version: None,
                call_id: None,
                summary: "oversized log".to_owned(),
                log_excerpt: "x".repeat(MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES + 1),
                metadata_json: None,
            },
        )
        .await
        .status(),
        "diagnostics oversized log_excerpt",
    );

    // Diagnostics: NUL byte in summary -> 4xx.
    assert_client_error_no_500(
        srv.post_json(
            &alice.tokens.access_token,
            "/api/v1/diagnostics/report",
            &DiagnosticReportRequest {
                kind: DiagnosticReportKind::Crash,
                occurred_at: now,
                client_version: Some("0.2.1".to_owned()),
                platform: Some("linux".to_owned()),
                os_version: None,
                call_id: None,
                summary: "crash\0summary".to_owned(),
                log_excerpt: "ok".to_owned(),
                metadata_json: None,
            },
        )
        .await
        .status(),
        "diagnostics nul summary",
    );

    // Diagnostics: valid report -> 200 OK.
    let ok_diag = srv
        .post_json(
            &alice.tokens.access_token,
            "/api/v1/diagnostics/report",
            &DiagnosticReportRequest {
                kind: DiagnosticReportKind::ManualBundle,
                occurred_at: now,
                client_version: Some("0.2.1".to_owned()),
                platform: Some("linux".to_owned()),
                os_version: Some("Linux 6.x".to_owned()),
                call_id: None,
                summary: "boundary test ok".to_owned(),
                log_excerpt: "all good".to_owned(),
                metadata_json: Some(serde_json::json!({"source": "evo_test"})),
            },
        )
        .await;
    assert_eq!(ok_diag.status(), StatusCode::OK);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_accept_vs_decline_call_no_deadlock(pool: PgPool) {
    let srv = Arc::new(TestServer::start(pool.clone()).await);
    let alice = srv.register("call_race_alice").await;
    let bob = srv.register("call_race_bob").await;
    let dm = srv.create_dm(&alice.tokens.access_token, bob.user.id).await;

    for round in 0..5 {
        let start_resp = srv
            .post_json(
                &alice.tokens.access_token,
                &format!("/api/v1/chats/{}/calls", dm.id),
                &StartCallRequest { with_video: false },
            )
            .await;
        assert_eq!(
            start_resp.status(),
            StatusCode::CREATED,
            "round {round}: start call failed"
        );
        let started: StartCallResponse = start_resp.json().await.expect("start call json");
        let call_id = started.call.id;

        let barrier = Arc::new(Barrier::new(2));

        let accept_fut = {
            let srv = Arc::clone(&srv);
            let barrier = Arc::clone(&barrier);
            let token = bob.tokens.access_token.clone();
            async move {
                barrier.wait().await;
                srv.post_json(
                    &token,
                    &format!("/api/v1/calls/{call_id}/accept"),
                    &StartCallRequest { with_video: false },
                )
                .await
                .status()
            }
        };

        let decline_fut = {
            let srv = Arc::clone(&srv);
            let barrier = Arc::clone(&barrier);
            let token = bob.tokens.access_token.clone();
            async move {
                barrier.wait().await;
                srv.client
                    .post(srv.url(&format!("/api/v1/calls/{call_id}/decline")))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .expect("decline call")
                    .status()
            }
        };

        let (accept_status, decline_status) = tokio::join!(accept_fut, decline_fut);

        assert!(
            !accept_status.is_server_error(),
            "round {round}: accept returned 5xx ({accept_status})"
        );
        assert!(
            !decline_status.is_server_error(),
            "round {round}: decline returned 5xx ({decline_status})"
        );

        let accepted = accept_status == StatusCode::OK;
        let declined = decline_status == StatusCode::NO_CONTENT;
        assert!(
            accepted ^ declined,
            "round {round}: expected exactly one winner, got accept={accept_status}, decline={decline_status}"
        );

        let db_status: String = sqlx::query_scalar("SELECT status FROM calls WHERE id = $1")
            .bind(call_id)
            .fetch_one(&pool)
            .await
            .expect("query call status");

        if accepted {
            assert!(
                decline_status.is_client_error(),
                "round {round}: losing decline must be 4xx, got {decline_status}"
            );
            assert_eq!(db_status, "active");

            // End the active DM call cleanly before starting the next round.
            let leave_resp = srv
                .client
                .post(srv.url(&format!("/api/v1/calls/{call_id}/leave")))
                .bearer_auth(&bob.tokens.access_token)
                .send()
                .await
                .expect("bob leave call");
            assert_eq!(leave_resp.status(), StatusCode::NO_CONTENT);
        } else {
            assert!(
                accept_status.is_client_error(),
                "round {round}: losing accept must be 4xx, got {accept_status}"
            );
            assert_eq!(db_status, "ended");
        }
    }
}
