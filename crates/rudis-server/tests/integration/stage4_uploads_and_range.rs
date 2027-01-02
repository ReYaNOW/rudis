//! DB-backed integration tests for Stage 4A: HTTP Range downloads (`206`/`416`/`If-Range`/RBAC),
//! `CompressionLayer` exclusion for binary/range/updater/probe endpoints, and resumable chunked
//! attachment uploads (`init`/`chunk`/`complete`/`delete` + GC + `.resumable/*.part` sweep).
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test integration stage4_uploads_and_range -- --ignored --test-threads=4`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
    IF_RANGE, RANGE,
};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use rudis_proto::{
    ApiError, AttachmentDto, AttachmentUploadMode, AuthResponse, ChatDto, CreateGroupRequest,
    ErrorCode, RegisterRequest, ResumableUploadChunkResponse, ResumableUploadConflict,
    ResumableUploadInitRequest, ResumableUploadInitResponse, ResumableUploadStatus,
    SendMessageRequest,
};
use rudis_server::auth::ATTACHMENT_UPLOAD_RPM;
use rudis_server::config::{NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::routes_attachments::{run_orphan_gc_once, sweep_stale_tmp_uploads};
use rudis_server::routes_uploads::{
    DEFAULT_RESUMABLE_CHUNK_SIZE, MAX_ACTIVE_UPLOADS_PER_USER, RESUMABLE_DIR_NAME,
    resumable_part_path, run_resumable_upload_gc_once, sweep_orphan_resumable_parts,
};
use rudis_server::{AppState, bootstrap_db, build_router};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use uuid::Uuid;

struct Stage4Server {
    base_url: String,
    client: Client,
    static_invite: String,
    storage_dir: PathBuf,
    releases_dir: Option<PathBuf>,
}

impl Drop for Stage4Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
        if let Some(ref dir) = self.releases_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Stage4Server {
    async fn start(pool: PgPool, with_releases: bool) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-stage4-storage-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let releases_dir = if with_releases {
            let dir =
                std::env::temp_dir().join(format!("rudis-stage4-releases-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create releases dir");
            Some(dir)
        } else {
            None
        };

        let mut cfg = ServerConfig::for_test([0x5Au8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.releases_dir = releases_dir.clone();

        let state = AppState::new(
            pool.clone(),
            cfg,
            Arc::new(NoopLiveKitClient { healthy: true }),
            Arc::new(NoopEventHub),
        )
        .expect("build AppState");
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
            .expect("bind test listener");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = Client::builder()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .expect("build reqwest client");

        Self {
            base_url: format!("http://{addr}"),
            client,
            static_invite,
            storage_dir,
            releases_dir,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn register_user(&self, prefix: &str) -> AuthResponse {
        let suffix = Uuid::new_v4().simple().to_string();
        let username = format!("{prefix}_{}", &suffix[..8]);
        let req = RegisterRequest {
            username: username.clone(),
            password: "strong-password-123".to_owned(),
            display_name: format!("{prefix} User"),
            invite_code: Some(self.static_invite.clone()),
            device_label: "stage4-test".to_owned(),
        };
        let resp = self
            .client
            .post(self.url("/api/v1/auth/register"))
            .json(&req)
            .send()
            .await
            .expect("register request");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json::<AuthResponse>().await.expect("auth json")
    }

    async fn create_group(&self, token: &str, title: &str, member_ids: Vec<Uuid>) -> ChatDto {
        let req = CreateGroupRequest {
            title: title.to_owned(),
            member_ids,
        };
        let resp = self.post_json(token, "/api/v1/chats/group", &req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json::<ChatDto>().await.expect("chat dto")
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

    async fn upload_file_multipart(
        &self,
        token: &str,
        chat_id: Uuid,
        filename: &str,
        bytes: Vec<u8>,
    ) -> AttachmentDto {
        let part = Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str("application/octet-stream")
            .expect("mime");
        let form = Form::new().part("file", part);
        let resp = self
            .client
            .post(self.url(&format!("/api/v1/chats/{chat_id}/attachments?mode=file")))
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await
            .expect("multipart upload");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json::<AttachmentDto>().await.expect("attachment dto")
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn download_attachment_range_206_416_and_404_rbac_uncompressed(pool: PgPool) {
    let srv = Stage4Server::start(pool.clone(), true).await;

    let alice = srv.register_user("rng_a").await;
    let bob = srv.register_user("rng_b").await;
    let outsider = srv.register_user("rng_o").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "Range Chat", vec![bob.user.id])
        .await;

    let payload: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    let att = srv
        .upload_file_multipart(
            &alice.tokens.access_token,
            chat.id,
            "sample.bin",
            payload.clone(),
        )
        .await;

    // Attach to a message so bob (chat member) can download it too.
    let send_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/messages", chat.id),
            &SendMessageRequest {
                client_msg_id: Uuid::new_v4(),
                body: String::new(),
                attachment_ids: vec![att.id],
                reply_to_id: None,
            },
        )
        .await;
    assert_eq!(send_resp.status(), StatusCode::CREATED);

    // 1. Range: bytes=0-99 with Accept-Encoding: zstd, gzip -> 206, Content-Length: 100, NO Content-Encoding
    let resp = srv
        .client
        .get(srv.url(&format!("/api/v1/attachments/{}", att.id)))
        .bearer_auth(&bob.tokens.access_token)
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .header(RANGE, "bytes=0-99")
        .send()
        .await
        .expect("range request");
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some("bytes 0-99/1000")
    );
    assert_eq!(
        resp.headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("100")
    );
    assert_eq!(
        resp.headers()
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert!(
        resp.headers().get(CONTENT_ENCODING).is_none(),
        "attachment range response must never be compressed"
    );
    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("ETag present")
        .to_owned();
    let body = resp.bytes().await.expect("partial body");
    assert_eq!(&body[..], &payload[0..100]);

    // 2. If-Range strong match -> 206; weak ETag W/"..." -> 200 OK full body
    let strong_resp = srv
        .client
        .get(srv.url(&format!("/api/v1/attachments/{}", att.id)))
        .bearer_auth(&bob.tokens.access_token)
        .header(RANGE, "bytes=100-199")
        .header(IF_RANGE, &etag)
        .send()
        .await
        .expect("strong if-range");
    assert_eq!(strong_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        &strong_resp.bytes().await.expect("b")[..],
        &payload[100..200]
    );

    let weak_resp = srv
        .client
        .get(srv.url(&format!("/api/v1/attachments/{}", att.id)))
        .bearer_auth(&bob.tokens.access_token)
        .header(RANGE, "bytes=100-199")
        .header(IF_RANGE, format!("W/{etag}"))
        .send()
        .await
        .expect("weak if-range");
    assert_eq!(weak_resp.status(), StatusCode::OK);
    assert_eq!(weak_resp.bytes().await.expect("full").len(), 1000);

    // 3. Multi-range -> 200 OK
    let multi_resp = srv
        .client
        .get(srv.url(&format!("/api/v1/attachments/{}", att.id)))
        .bearer_auth(&bob.tokens.access_token)
        .header(RANGE, "bytes=0-9, 20-29")
        .send()
        .await
        .expect("multi-range");
    assert_eq!(multi_resp.status(), StatusCode::OK);
    assert_eq!(multi_resp.bytes().await.expect("full").len(), 1000);

    // 4. Unsatisfiable range -> 416 + Content-Range: bytes */1000
    let unsat = srv
        .client
        .get(srv.url(&format!("/api/v1/attachments/{}", att.id)))
        .bearer_auth(&bob.tokens.access_token)
        .header(RANGE, "bytes=5000-6000")
        .send()
        .await
        .expect("unsat range");
    assert_eq!(unsat.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        unsat
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some("bytes */1000")
    );

    // 5. Zero-byte attachment with Range: bytes=0-0 -> 416 + Content-Range: bytes */0
    let zero_att_id = Uuid::new_v4();
    let rel = format!("00/00/{zero_att_id}.bin");
    let full_zero_path = srv.storage_dir.join(&rel);
    std::fs::create_dir_all(full_zero_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&full_zero_path, b"").expect("write empty");
    let empty_sha = Sha256::digest(b"").to_vec();
    sqlx::query(
        "INSERT INTO attachments \
            (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
             size_bytes, storage_rel_path, sha256, orphan_since) \
         VALUES ($1, $2, $3, NULL, 'file', 'empty.bin', 'application/octet-stream', 1, $4, $5, now())",
    )
    .bind(zero_att_id)
    .bind(chat.id)
    .bind(alice.user.id)
    .bind(&rel)
    .bind(&empty_sha)
    .execute(&pool)
    .await
    .expect("insert 0-byte attachment");

    let zero_resp = srv
        .client
        .get(srv.url(&format!("/api/v1/attachments/{zero_att_id}")))
        .bearer_auth(&alice.tokens.access_token)
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .expect("zero byte range");
    assert_eq!(zero_resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        zero_resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some("bytes */0")
    );

    // 6. RBAC: non-member receives 404 Not Found even with Range header
    let outsider_resp = srv
        .client
        .get(srv.url(&format!("/api/v1/attachments/{}", att.id)))
        .bearer_auth(&outsider.tokens.access_token)
        .header(RANGE, "bytes=0-99")
        .send()
        .await
        .expect("outsider range");
    assert_eq!(outsider_resp.status(), StatusCode::NOT_FOUND);

    // 7. Review Focus #2: /api/v1/network/probe and /api/v1/updates/artifacts/{filename} stay uncompressed
    let probe_resp = srv
        .client
        .get(srv.url("/api/v1/network/probe"))
        .bearer_auth(&alice.tokens.access_token)
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .send()
        .await
        .expect("network probe");
    assert_eq!(probe_resp.status(), StatusCode::OK);
    assert!(probe_resp.headers().get(CONTENT_ENCODING).is_none());

    let releases_dir = srv.releases_dir.as_ref().expect("releases_dir");
    let artifact_bytes = vec![0x42u8; 4096];
    let artifact_name = "rudis-0.9.9-windows-x64.zip";
    std::fs::write(releases_dir.join(artifact_name), &artifact_bytes).expect("write artifact");
    let manifest_json = serde_json::json!({
        "schema_version": 1,
        "version": "0.9.9",
        "min_supported_version": "0.1.0",
        "published_at": "2027-01-01T00:00:00Z",
        "release_notes": "stage4 test",
        "targets": {
            "windows-x86_64": {
                "url": format!("/api/v1/updates/artifacts/{artifact_name}"),
                "size_bytes": artifact_bytes.len(),
                "sha256": sha256_hex(&artifact_bytes)
            }
        }
    });
    std::fs::write(
        releases_dir.join("manifest.json"),
        serde_json::to_vec(&manifest_json).expect("manifest bytes"),
    )
    .expect("write manifest");

    let art_resp = srv
        .client
        .get(srv.url(&format!("/api/v1/updates/artifacts/{artifact_name}")))
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .send()
        .await
        .expect("artifact download");
    assert_eq!(art_resp.status(), StatusCode::OK);
    assert!(
        art_resp.headers().get(CONTENT_ENCODING).is_none(),
        "updater artifact must not be compressed"
    );
    assert_eq!(
        art_resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("4096")
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_init_idempotent_conflict_409_quota_429_and_aborted_410(pool: PgPool) {
    let srv = Stage4Server::start(pool, false).await;

    let alice = srv.register_user("init_a").await;
    let other = srv.register_user("init_o").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "Init Chat", vec![])
        .await;

    let client_id = Uuid::new_v4();
    let init_req = ResumableUploadInitRequest {
        client_upload_id: client_id,
        mode: AttachmentUploadMode::File,
        filename: "report.bin".to_owned(),
        mime_type: "application/octet-stream".to_owned(),
        total_bytes: 512,
        sha256_expected: None,
    };

    // First init -> 201 Created
    let r1 = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &init_req,
        )
        .await;
    assert_eq!(r1.status(), StatusCode::CREATED);
    let body1: ResumableUploadInitResponse = r1.json().await.expect("init1");
    assert_eq!(body1.chunk_size, DEFAULT_RESUMABLE_CHUNK_SIZE);
    assert_eq!(body1.received_bytes, 0);
    assert_eq!(body1.status, ResumableUploadStatus::Uploading);
    assert!(resumable_part_path(&srv.storage_dir, body1.upload_id).exists());

    // Idempotent repeat -> 200 OK, same upload_id
    let r2 = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &init_req,
        )
        .await;
    assert_eq!(r2.status(), StatusCode::OK);
    let body2: ResumableUploadInitResponse = r2.json().await.expect("init2");
    assert_eq!(body2.upload_id, body1.upload_id);

    // Same client_upload_id with different total_bytes -> 409 Conflict
    let mut diff_bytes = init_req.clone();
    diff_bytes.total_bytes = 1024;
    let r_conflict_len = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &diff_bytes,
        )
        .await;
    assert_eq!(r_conflict_len.status(), StatusCode::CONFLICT);

    // Same client_upload_id with different mode -> 409 Conflict
    let mut diff_mode = init_req.clone();
    diff_mode.mode = AttachmentUploadMode::Image;
    let r_conflict_mode = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &diff_mode,
        )
        .await;
    assert_eq!(r_conflict_mode.status(), StatusCode::CONFLICT);

    // Quota: create 3 more (total 4 active) -> succeed; 5th -> 429 Too Many Requests
    for _ in 0..3 {
        let mut req = init_req.clone();
        req.client_upload_id = Uuid::new_v4();
        let resp = srv
            .post_json(
                &alice.tokens.access_token,
                &format!("/api/v1/chats/{}/uploads/init", chat.id),
                &req,
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    let mut fifth = init_req.clone();
    fifth.client_upload_id = Uuid::new_v4();
    let r_quota = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &fifth,
        )
        .await;
    assert_eq!(r_quota.status(), StatusCode::TOO_MANY_REQUESTS);

    // Non-owner DELETE -> 404 Not Found
    let r_other_del = srv
        .client
        .delete(srv.url(&format!("/api/v1/uploads/{}", body1.upload_id)))
        .bearer_auth(&other.tokens.access_token)
        .send()
        .await
        .expect("other delete");
    assert_eq!(r_other_del.status(), StatusCode::NOT_FOUND);

    // Owner DELETE -> 204 No Content, removes .part; re-init with same client_upload_id -> 410 Gone
    let r_del = srv
        .client
        .delete(srv.url(&format!("/api/v1/uploads/{}", body1.upload_id)))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("owner delete");
    assert_eq!(r_del.status(), StatusCode::NO_CONTENT);
    assert!(!resumable_part_path(&srv.storage_dir, body1.upload_id).exists());

    let r_aborted = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &init_req,
        )
        .await;
    assert_eq!(r_aborted.status(), StatusCode::GONE);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_chunk_positional_retry_checked_add_overflow_and_409_offset(pool: PgPool) {
    let srv = Stage4Server::start(pool, false).await;

    let alice = srv.register_user("chk_a").await;
    let other = srv.register_user("chk_o").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "Chunk Chat", vec![])
        .await;

    let payload: Vec<u8> = (0..200u8).collect();
    let init_resp: ResumableUploadInitResponse = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &ResumableUploadInitRequest {
                client_upload_id: Uuid::new_v4(),
                mode: AttachmentUploadMode::File,
                filename: "chunked.bin".to_owned(),
                mime_type: "application/octet-stream".to_owned(),
                total_bytes: 200,
                sha256_expected: Some(sha256_hex(&payload)),
            },
        )
        .await
        .json()
        .await
        .expect("init json");

    // Chunk 1: offset 0, 50 bytes -> 200
    let c1 = srv
        .client
        .put(srv.url(&format!(
            "/api/v1/uploads/{}/chunk?offset=0",
            init_resp.upload_id
        )))
        .bearer_auth(&alice.tokens.access_token)
        .body(payload[0..50].to_vec())
        .send()
        .await
        .expect("chunk 1");
    assert_eq!(c1.status(), StatusCode::OK);
    let c1_body: ResumableUploadChunkResponse = c1.json().await.expect("c1 json");
    assert_eq!(c1_body.received_bytes, 50);

    // Wrong offset (100 when received_bytes == 50) -> 409 Conflict with {"received_bytes": 50}
    let c_wrong = srv
        .client
        .put(srv.url(&format!(
            "/api/v1/uploads/{}/chunk?offset=100",
            init_resp.upload_id
        )))
        .bearer_auth(&alice.tokens.access_token)
        .body(payload[100..150].to_vec())
        .send()
        .await
        .expect("wrong offset");
    assert_eq!(c_wrong.status(), StatusCode::CONFLICT);
    let conflict: ResumableUploadConflict = c_wrong.json().await.expect("conflict json");
    assert_eq!(conflict.received_bytes, 50);

    // Review Focus #1: u64 checked_add overflow -> 400 Bad Request
    let c_overflow = srv
        .client
        .put(srv.url(&format!(
            "/api/v1/uploads/{}/chunk?offset={}",
            init_resp.upload_id,
            u64::MAX - 5
        )))
        .bearer_auth(&alice.tokens.access_token)
        .body(vec![1u8; 16])
        .send()
        .await
        .expect("overflow chunk");
    assert_eq!(c_overflow.status(), StatusCode::BAD_REQUEST);

    // Empty chunk -> 400 Bad Request
    let c_empty = srv
        .client
        .put(srv.url(&format!(
            "/api/v1/uploads/{}/chunk?offset=50",
            init_resp.upload_id
        )))
        .bearer_auth(&alice.tokens.access_token)
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("empty chunk");
    assert_eq!(c_empty.status(), StatusCode::BAD_REQUEST);

    // Non-owner -> 404 Not Found
    let c_other = srv
        .client
        .put(srv.url(&format!(
            "/api/v1/uploads/{}/chunk?offset=50",
            init_resp.upload_id
        )))
        .bearer_auth(&other.tokens.access_token)
        .body(payload[50..100].to_vec())
        .send()
        .await
        .expect("other chunk");
    assert_eq!(c_other.status(), StatusCode::NOT_FOUND);

    // Positional retry: simulate a stale tail left on disk from an earlier DB failure
    let part_path = resumable_part_path(&srv.storage_dir, init_resp.upload_id);
    let mut polluted = std::fs::read(&part_path).expect("read part");
    polluted.extend_from_slice(&[0xFFu8; 80]);
    std::fs::write(&part_path, &polluted).expect("write polluted part");

    // Re-send remaining 150 bytes at offset 50 -> positional write + set_len produces exact 200 bytes
    let c2 = srv
        .client
        .put(srv.url(&format!(
            "/api/v1/uploads/{}/chunk?offset=50",
            init_resp.upload_id
        )))
        .bearer_auth(&alice.tokens.access_token)
        .body(payload[50..200].to_vec())
        .send()
        .await
        .expect("chunk 2");
    assert_eq!(c2.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read(&part_path).expect("part after retry"),
        payload
    );

    // Complete verifies sha256 matches exact payload
    let done = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", init_resp.upload_id)))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("complete");
    assert_eq!(done.status(), StatusCode::CREATED);
    let att: AttachmentDto = done.json().await.expect("att dto");
    assert_eq!(att.size_bytes, 200);
    assert_eq!(att.sha256.as_deref(), Some(sha256_hex(&payload).as_str()));
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_complete_rejects_aborted_410_before_validation_and_handles_kick_403(
    pool: PgPool,
) {
    let srv = Stage4Server::start(pool.clone(), false).await;

    let owner = srv.register_user("cmp_owner").await;
    let member = srv.register_user("cmp_mem").await;
    let outsider = srv.register_user("cmp_out").await;
    let chat = srv
        .create_group(
            &owner.tokens.access_token,
            "Complete Chat",
            vec![member.user.id],
        )
        .await;

    // 1. Incomplete upload -> 400 Bad Request
    let u1: ResumableUploadInitResponse = srv
        .post_json(
            &member.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &ResumableUploadInitRequest {
                client_upload_id: Uuid::new_v4(),
                mode: AttachmentUploadMode::Image,
                filename: "pic.png".to_owned(),
                mime_type: "image/png".to_owned(),
                total_bytes: 100,
                sha256_expected: None,
            },
        )
        .await
        .json()
        .await
        .expect("u1");

    let incomplete_resp = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", u1.upload_id)))
        .bearer_auth(&member.tokens.access_token)
        .send()
        .await
        .expect("incomplete complete");
    assert_eq!(incomplete_resp.status(), StatusCode::BAD_REQUEST);

    // 2. Review Focus #1: abort upload, corrupt/remove .part, complete -> 410 Gone BEFORE validation
    let del_resp = srv
        .client
        .delete(srv.url(&format!("/api/v1/uploads/{}", u1.upload_id)))
        .bearer_auth(&member.tokens.access_token)
        .send()
        .await
        .expect("delete u1");
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    let aborted_complete = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", u1.upload_id)))
        .bearer_auth(&member.tokens.access_token)
        .send()
        .await
        .expect("complete aborted");
    assert_eq!(aborted_complete.status(), StatusCode::GONE);

    // 3. Kick between init/chunk and complete -> 403 Forbidden
    let u2: ResumableUploadInitResponse = srv
        .post_json(
            &member.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &ResumableUploadInitRequest {
                client_upload_id: Uuid::new_v4(),
                mode: AttachmentUploadMode::File,
                filename: "doc.bin".to_owned(),
                mime_type: "application/octet-stream".to_owned(),
                total_bytes: 64,
                sha256_expected: None,
            },
        )
        .await
        .json()
        .await
        .expect("u2");

    let put_u2 = srv
        .client
        .put(srv.url(&format!("/api/v1/uploads/{}/chunk?offset=0", u2.upload_id)))
        .bearer_auth(&member.tokens.access_token)
        .body(vec![0x11u8; 64])
        .send()
        .await
        .expect("chunk u2");
    assert_eq!(put_u2.status(), StatusCode::OK);

    // Outsider cannot complete -> 404 Not Found
    let out_complete = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", u2.upload_id)))
        .bearer_auth(&outsider.tokens.access_token)
        .send()
        .await
        .expect("outsider complete");
    assert_eq!(out_complete.status(), StatusCode::NOT_FOUND);

    // Owner kicks member from group chat
    let kick = srv
        .client
        .delete(srv.url(&format!(
            "/api/v1/chats/{}/members/{}",
            chat.id, member.user.id
        )))
        .bearer_auth(&owner.tokens.access_token)
        .send()
        .await
        .expect("kick member");
    assert_eq!(kick.status(), StatusCode::NO_CONTENT);

    // Member attempts complete after kick -> 403 Forbidden
    let kicked_complete = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", u2.upload_id)))
        .bearer_auth(&member.tokens.access_token)
        .send()
        .await
        .expect("kicked complete");
    assert_eq!(kicked_complete.status(), StatusCode::FORBIDDEN);

    let att_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attachments WHERE chat_id = $1")
        .bind(chat.id)
        .fetch_one(&pool)
        .await
        .expect("count attachments");
    assert_eq!(att_count, 0);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_complete_idempotent_and_410_after_orphan_gc(pool: PgPool) {
    let srv = Stage4Server::start(pool.clone(), false).await;

    let alice = srv.register_user("idem_a").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "Idem Chat", vec![])
        .await;

    let payload = b"hello resumable world!".to_vec();
    let client_id = Uuid::new_v4();
    let init_req = ResumableUploadInitRequest {
        client_upload_id: client_id,
        mode: AttachmentUploadMode::File,
        filename: "hello.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        total_bytes: payload.len() as i64,
        sha256_expected: Some(sha256_hex(&payload)),
    };

    let init_resp: ResumableUploadInitResponse = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &init_req,
        )
        .await
        .json()
        .await
        .expect("init");

    let chunk_resp = srv
        .client
        .put(srv.url(&format!(
            "/api/v1/uploads/{}/chunk?offset=0",
            init_resp.upload_id
        )))
        .bearer_auth(&alice.tokens.access_token)
        .body(payload.clone())
        .send()
        .await
        .expect("chunk");
    assert_eq!(chunk_resp.status(), StatusCode::OK);

    // First complete -> 201 Created
    let c1 = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", init_resp.upload_id)))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("complete 1");
    assert_eq!(c1.status(), StatusCode::CREATED);
    let att1: AttachmentDto = c1.json().await.expect("att1");
    assert!(!resumable_part_path(&srv.storage_dir, init_resp.upload_id).exists());

    // Idempotent second complete -> 200 OK with identical AttachmentDto
    let c2 = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", init_resp.upload_id)))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("complete 2");
    assert_eq!(c2.status(), StatusCode::OK);
    let att2: AttachmentDto = c2.json().await.expect("att2");
    assert_eq!(att1, att2);

    // Re-init with same client_upload_id returns Completed + AttachmentDto
    let reinit = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &init_req,
        )
        .await;
    assert_eq!(reinit.status(), StatusCode::OK);
    let reinit_body: ResumableUploadInitResponse = reinit.json().await.expect("reinit");
    assert_eq!(reinit_body.status, ResumableUploadStatus::Completed);
    assert_eq!(reinit_body.attachment.as_ref(), Some(&att1));

    // Age attachment orphan_since and run orphan GC -> ON DELETE SET NULL clears attachment_id
    sqlx::query("UPDATE attachments SET orphan_since = now() - interval '2 hours' WHERE id = $1")
        .bind(att1.id)
        .execute(&pool)
        .await
        .expect("age orphan_since");
    let deleted = run_orphan_gc_once(&pool, &srv.storage_dir)
        .await
        .expect("orphan gc");
    assert!(deleted >= 1);

    // After orphan GC, both complete and init must return 410 Gone
    let c3 = srv
        .client
        .post(srv.url(&format!("/api/v1/uploads/{}/complete", init_resp.upload_id)))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("complete after gc");
    assert_eq!(c3.status(), StatusCode::GONE);

    let reinit_after_gc = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &init_req,
        )
        .await;
    assert_eq!(reinit_after_gc.status(), StatusCode::GONE);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_gc_sweeps_expired_aborted_and_orphan_part_files(pool: PgPool) {
    let srv = Stage4Server::start(pool.clone(), false).await;

    let alice = srv.register_user("gc_a").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "GC Chat", vec![])
        .await;

    let mut ids = Vec::new();
    for i in 0..3 {
        let resp: ResumableUploadInitResponse = srv
            .post_json(
                &alice.tokens.access_token,
                &format!("/api/v1/chats/{}/uploads/init", chat.id),
                &ResumableUploadInitRequest {
                    client_upload_id: Uuid::new_v4(),
                    mode: AttachmentUploadMode::File,
                    filename: format!("f{i}.bin"),
                    mime_type: "application/octet-stream".to_owned(),
                    total_bytes: 128,
                    sha256_expected: None,
                },
            )
            .await
            .json()
            .await
            .expect("init");
        ids.push(resp.upload_id);
    }

    let active_id = ids[0];
    let aborted_id = ids[1];
    let expired_id = ids[2];

    // Mark aborted_id aborted directly in DB while leaving .part on disk to verify GC cleans both
    sqlx::query("UPDATE resumable_uploads SET status = 'aborted' WHERE id = $1")
        .bind(aborted_id)
        .execute(&pool)
        .await
        .expect("mark aborted");

    // Expire expired_id
    sqlx::query(
        "UPDATE resumable_uploads SET expires_at = now() - interval '1 hour' WHERE id = $1",
    )
    .bind(expired_id)
    .execute(&pool)
    .await
    .expect("mark expired");

    // Create an orphan .part file (no DB row, e.g. after ON DELETE CASCADE)
    let orphan_id = Uuid::new_v4();
    let orphan_path = resumable_part_path(&srv.storage_dir, orphan_id);
    std::fs::write(&orphan_path, b"orphan data").expect("write orphan part");

    // Verify `.tmp` sweep does NOT touch `.resumable/` files
    assert_eq!(sweep_stale_tmp_uploads(&srv.storage_dir, Duration::ZERO), 0);
    assert!(resumable_part_path(&srv.storage_dir, active_id).exists());

    // Run DB GC pass (deletes aborted + expired rows and their .part files)
    let (deleted_rows, _) = run_resumable_upload_gc_once(&pool, &srv.storage_dir)
        .await
        .expect("run gc");
    assert!(deleted_rows >= 2);
    assert!(!resumable_part_path(&srv.storage_dir, aborted_id).exists());
    assert!(!resumable_part_path(&srv.storage_dir, expired_id).exists());
    assert!(resumable_part_path(&srv.storage_dir, active_id).exists());

    // Run orphan part sweep with Duration::ZERO -> sweeps orphan_path, keeps active_id
    let swept = sweep_orphan_resumable_parts(&pool, &srv.storage_dir, Duration::ZERO)
        .await
        .expect("sweep orphans");
    assert_eq!(swept, 1);
    assert!(!orphan_path.exists());
    assert!(resumable_part_path(&srv.storage_dir, active_id).exists());
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_init_concurrent_quota_serializes_and_cleans_unused_parts(pool: PgPool) {
    let srv = Stage4Server::start(pool.clone(), false).await;

    let alice = srv.register_user("conc_a").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "Concurrent Init Chat", vec![])
        .await;

    let make_req = |i: usize| ResumableUploadInitRequest {
        client_upload_id: Uuid::new_v4(),
        mode: AttachmentUploadMode::File,
        filename: format!("concurrent_{i}.bin"),
        mime_type: "application/octet-stream".to_owned(),
        total_bytes: 256,
        sha256_expected: None,
    };

    let init_path = format!("/api/v1/chats/{}/uploads/init", chat.id);
    let reqs: Vec<ResumableUploadInitRequest> = (0..8).map(make_req).collect();

    let (r0, r1, r2, r3, r4, r5, r6, r7) = tokio::join!(
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[0]),
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[1]),
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[2]),
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[3]),
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[4]),
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[5]),
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[6]),
        srv.post_json(&alice.tokens.access_token, &init_path, &reqs[7]),
    );

    let mut created_ids = Vec::new();
    let mut created_reqs = Vec::new();
    let mut rate_limited = 0usize;

    for (resp, req) in [r0, r1, r2, r3, r4, r5, r6, r7].into_iter().zip(reqs) {
        match resp.status() {
            StatusCode::CREATED => {
                let body: ResumableUploadInitResponse = resp.json().await.expect("created json");
                created_ids.push(body.upload_id);
                created_reqs.push(req);
            }
            StatusCode::TOO_MANY_REQUESTS => {
                rate_limited += 1;
            }
            other => panic!("unexpected status from concurrent init: {other}"),
        }
    }

    let expected_max = usize::try_from(MAX_ACTIVE_UPLOADS_PER_USER).expect("positive quota");
    assert_eq!(created_ids.len(), expected_max);
    assert_eq!(rate_limited, 8 - expected_max);

    let db_active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM resumable_uploads \
         WHERE owner_id = $1 AND status = 'uploading' AND expires_at > now()",
    )
    .bind(alice.user.id)
    .fetch_one(&pool)
    .await
    .expect("count active uploads");
    assert_eq!(db_active, MAX_ACTIVE_UPLOADS_PER_USER);

    // Idempotent retry at full quota must return 200 OK with the existing upload_id, not 429.
    let retry_resp = srv
        .post_json(&alice.tokens.access_token, &init_path, &created_reqs[0])
        .await;
    assert_eq!(retry_resp.status(), StatusCode::OK);
    let retry_body: ResumableUploadInitResponse = retry_resp.json().await.expect("retry json");
    assert_eq!(retry_body.upload_id, created_ids[0]);

    // Exactly 4 `.part` files must remain on disk, matching the 4 committed upload IDs.
    let resumable_dir = srv.storage_dir.join(RESUMABLE_DIR_NAME);
    let mut part_files: Vec<String> = std::fs::read_dir(&resumable_dir)
        .expect("read .resumable dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    part_files.sort();

    let mut expected_files: Vec<String> =
        created_ids.iter().map(|id| format!("{id}.part")).collect();
    expected_files.sort();
    assert_eq!(part_files, expected_files);
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_complete_enforces_attachment_upload_rate_limit_429(pool: PgPool) {
    let srv = Stage4Server::start(pool, false).await;

    let alice = srv.register_user("rl_cmp").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "Rate Limit Chat", vec![])
        .await;

    // `init_upload` consumes 1 token from `UserRateScope::AttachmentUpload`.
    let init_resp = srv
        .post_json(
            &alice.tokens.access_token,
            &format!("/api/v1/chats/{}/uploads/init", chat.id),
            &ResumableUploadInitRequest {
                client_upload_id: Uuid::new_v4(),
                mode: AttachmentUploadMode::File,
                filename: "rate_limit.bin".to_owned(),
                mime_type: "application/octet-stream".to_owned(),
                total_bytes: 64,
                sha256_expected: None,
            },
        )
        .await;
    assert_eq!(init_resp.status(), StatusCode::CREATED);
    let init_body: ResumableUploadInitResponse = init_resp.json().await.expect("init json");

    let complete_url = srv.url(&format!("/api/v1/uploads/{}/complete", init_body.upload_id));

    // Exhaust the remaining `ATTACHMENT_UPLOAD_RPM - 1` tokens with incomplete `complete` calls.
    // A small extra budget tolerates a single-token refill on a slow runner.
    let mut hit_rate_limit = false;
    for i in 0..(ATTACHMENT_UPLOAD_RPM + 2) {
        let resp = srv
            .client
            .post(&complete_url)
            .bearer_auth(&alice.tokens.access_token)
            .send()
            .await
            .expect("complete request");
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            assert!(
                i >= ATTACHMENT_UPLOAD_RPM - 1,
                "429 triggered too early at iteration {i}"
            );
            hit_rate_limit = true;
            break;
        }
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 Bad Request before hitting rate limit at iteration {i}"
        );
    }
    assert!(
        hit_rate_limit,
        "expected 429 Too Many Requests after exhausting ATTACHMENT_UPLOAD_RPM"
    );
}

#[sqlx::test(migrations = "./migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resumable_upload_terminal_complete_errors_abort_and_do_not_leak_quota(pool: PgPool) {
    let srv = Stage4Server::start(pool.clone(), false).await;

    let alice = srv.register_user("term_err").await;
    let chat = srv
        .create_group(&alice.tokens.access_token, "Terminal Err Chat", vec![])
        .await;
    let init_path = format!("/api/v1/chats/{}/uploads/init", chat.id);

    for i in 0..MAX_ACTIVE_UPLOADS_PER_USER {
        let (mode, filename, mime_type, payload, sha256_expected) = if i % 2 == 0 {
            (
                AttachmentUploadMode::File,
                format!("bad_sha_{i}.bin"),
                "application/octet-stream".to_owned(),
                b"mismatched-sha-payload".to_vec(),
                Some("0".repeat(64)),
            )
        } else {
            (
                AttachmentUploadMode::Image,
                format!("bad_img_{i}.png"),
                "image/png".to_owned(),
                b"not-a-valid-image-payload".to_vec(),
                None,
            )
        };

        let init_resp = srv
            .post_json(
                &alice.tokens.access_token,
                &init_path,
                &ResumableUploadInitRequest {
                    client_upload_id: Uuid::new_v4(),
                    mode,
                    filename,
                    mime_type,
                    total_bytes: payload.len() as i64,
                    sha256_expected,
                },
            )
            .await;
        assert_eq!(
            init_resp.status(),
            StatusCode::CREATED,
            "init {i} must succeed"
        );
        let init_body: ResumableUploadInitResponse = init_resp.json().await.expect("init json");

        let chunk_resp = srv
            .client
            .put(srv.url(&format!(
                "/api/v1/uploads/{}/chunk?offset=0",
                init_body.upload_id
            )))
            .bearer_auth(&alice.tokens.access_token)
            .body(payload)
            .send()
            .await
            .expect("chunk request");
        assert_eq!(chunk_resp.status(), StatusCode::OK);

        let part_path = resumable_part_path(&srv.storage_dir, init_body.upload_id);
        assert!(part_path.exists(), ".part file must exist before complete");

        let complete_resp = srv
            .client
            .post(srv.url(&format!("/api/v1/uploads/{}/complete", init_body.upload_id)))
            .bearer_auth(&alice.tokens.access_token)
            .send()
            .await
            .expect("complete request");
        assert_eq!(
            complete_resp.status(),
            StatusCode::BAD_REQUEST,
            "terminal validation error {i} must return 400"
        );
        let err_body: ApiError = complete_resp.json().await.expect("error json");
        assert_eq!(
            err_body.code,
            ErrorCode::AttachmentInvalid,
            "terminal validation error {i} must return AttachmentInvalid"
        );

        let db_status: String =
            sqlx::query_scalar("SELECT status FROM resumable_uploads WHERE id = $1")
                .bind(init_body.upload_id)
                .fetch_one(&pool)
                .await
                .expect("load status");
        assert_eq!(db_status, "aborted");
        assert!(
            !part_path.exists(),
            ".part file must be removed after terminal complete error"
        );
    }

    // 5th init after 4 terminal complete errors must succeed (not 429 RateLimited).
    let fifth_init = srv
        .post_json(
            &alice.tokens.access_token,
            &init_path,
            &ResumableUploadInitRequest {
                client_upload_id: Uuid::new_v4(),
                mode: AttachmentUploadMode::File,
                filename: "fifth_ok.bin".to_owned(),
                mime_type: "application/octet-stream".to_owned(),
                total_bytes: 32,
                sha256_expected: None,
            },
        )
        .await;
    assert_eq!(
        fifth_init.status(),
        StatusCode::CREATED,
        "5th upload init must not be blocked by 429 quota leak"
    );
}
