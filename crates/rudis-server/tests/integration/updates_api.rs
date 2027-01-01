//! Integration tests for `GET /api/v1/updates/manifest` and
//! `GET /api/v1/updates/artifacts/{filename}` (no live Postgres required).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reqwest::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    X_CONTENT_TYPE_OPTIONS,
};
use reqwest::{Client, StatusCode};
use rudis_proto::{
    ApiError, AppVersion, ErrorCode, MAX_MANIFEST_BYTES, UpdateManifestDto, UpdateTargetDto,
};
use rudis_server::config::{
    NoopEventHub, NoopLiveKitClient, ServerConfig, init_crypto_provider, parse_releases_dir_env,
};
use rudis_server::{AppState, build_router};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rudis-{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct TestServer {
    addr: SocketAddr,
    base_url: String,
    client: Client,
    state: AppState,
}

async fn spawn_server(releases_dir: Option<PathBuf>) -> TestServer {
    init_crypto_provider();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://127.0.0.1:1/unused")
        .expect("lazy pg pool");
    let mut cfg = ServerConfig::for_test([0x42u8; 32], Vec::new());
    cfg.releases_dir = releases_dir;
    let state = AppState::new(
        pool,
        cfg,
        Arc::new(NoopLiveKitClient { healthy: true }),
        Arc::new(NoopEventHub),
    )
    .expect("build AppState");
    let app = build_router(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("listener local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    let client = Client::builder()
        .no_proxy()
        .build()
        .expect("build reqwest client");
    TestServer {
        addr,
        base_url: format!("http://{addr}"),
        client,
        state,
    }
}

async fn raw_get(addr: SocketAddr, raw_path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect raw tcp");
    let req = format!("GET {raw_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write raw req");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read raw resp");
    let text = String::from_utf8(buf).expect("utf8 raw resp");
    let (head, body) = text.split_once("\r\n\r\n").expect("http header/body split");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("u16 status");
    (status, body.to_owned())
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

fn sample_manifest_json(version: &str, artifact_name: &str, artifact_bytes: &[u8]) -> Vec<u8> {
    let mut targets = BTreeMap::new();
    targets.insert(
        "linux-x86_64".to_owned(),
        UpdateTargetDto {
            url: format!("/api/v1/updates/artifacts/{artifact_name}"),
            sha256: sha256_hex(artifact_bytes),
            size_bytes: artifact_bytes.len() as u64,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    let dto = UpdateManifestDto {
        schema_version: 1,
        version: version.parse::<AppVersion>().expect("valid version"),
        min_supported_version: Some(AppVersion::new(0, 1, 0)),
        published_at: None,
        release_notes: Some(format!("Release {version}")),
        targets,
    };
    serde_json::to_vec(&dto).expect("serialize manifest")
}

fn write_atomic(dir: &Path, filename: &str, bytes: &[u8]) {
    let tmp = dir.join(format!(".tmp-{filename}-{}", Uuid::new_v4()));
    std::fs::write(&tmp, bytes).expect("write temp file");
    std::fs::rename(&tmp, dir.join(filename)).expect("rename temp file");
}

#[tokio::test]
async fn manifest_returns_404_when_unconfigured_or_missing() {
    let srv_none = spawn_server(None).await;
    let resp = srv_none
        .client
        .get(format!("{}/api/v1/updates/manifest", srv_none.base_url))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: ApiError = resp.json().await.expect("api error json");
    assert_eq!(err.code, ErrorCode::UpdatesNotConfigured);

    let empty_dir = TempDir::new("updates-empty");
    let srv_empty = spawn_server(Some(empty_dir.path().to_path_buf())).await;
    let resp = srv_empty
        .client
        .get(format!("{}/api/v1/updates/manifest", srv_empty.base_url))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: ApiError = resp.json().await.expect("api error json");
    assert_eq!(err.code, ErrorCode::UpdatesNotConfigured);
}

#[tokio::test]
async fn manifest_returns_200_etag_and_304_on_if_none_match() {
    let dir = TempDir::new("updates-etag");
    let artifact = b"rudis-linux-zip-payload";
    let manifest_bytes = sample_manifest_json("0.2.0", "Rudis-0.2.0-linux-x86_64.zip", artifact);
    let expected_etag = format!("\"{}\"", sha256_hex(&manifest_bytes));
    write_atomic(dir.path(), "manifest.json", &manifest_bytes);

    let srv = spawn_server(Some(dir.path().to_path_buf())).await;
    let url = format!("{}/api/v1/updates/manifest", srv.base_url);

    let resp = srv.client.get(&url).send().await.expect("200 request");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        resp.headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        resp.headers().get(ETAG).and_then(|v| v.to_str().ok()),
        Some(expected_etag.as_str())
    );
    assert_eq!(
        resp.headers()
            .get(X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let body = resp.bytes().await.expect("body bytes");
    assert_eq!(body.as_ref(), manifest_bytes.as_slice());

    // Exact match, weak match, comma-separated list, and wildcard all return 304.
    let matching_headers = [
        expected_etag.clone(),
        format!("W/{expected_etag}"),
        format!("\"other\", {expected_etag}"),
        "*".to_owned(),
    ];
    for header_val in matching_headers {
        let resp = srv
            .client
            .get(&url)
            .header(IF_NONE_MATCH, &header_val)
            .send()
            .await
            .expect("304 request");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_MODIFIED,
            "expected 304 for If-None-Match: {header_val}"
        );
        assert_eq!(
            resp.headers().get(ETAG).and_then(|v| v.to_str().ok()),
            Some(expected_etag.as_str())
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
    }

    // Non-matching If-None-Match returns 200.
    let resp = srv
        .client
        .get(&url)
        .header(IF_NONE_MATCH, "\"wrong\"")
        .send()
        .await
        .expect("non-matching request");
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn manifest_hot_reloads_and_clears_cache_on_delete() {
    let dir = TempDir::new("updates-hot-reload");
    let artifact_v1 = b"payload-v1";
    let manifest_v1 = sample_manifest_json("0.2.0", "Rudis-0.2.0-linux-x86_64.zip", artifact_v1);
    write_atomic(dir.path(), "manifest.json", &manifest_v1);

    let srv = spawn_server(Some(dir.path().to_path_buf())).await;
    let url = format!("{}/api/v1/updates/manifest", srv.base_url);

    let r1 = srv.client.get(&url).send().await.expect("v1 request");
    assert_eq!(r1.status(), StatusCode::OK);
    let etag1 = r1
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("etag1")
        .to_owned();
    let dto1: UpdateManifestDto = r1.json().await.expect("dto1");
    assert_eq!(dto1.version, AppVersion::new(0, 2, 0));

    // Hot-swap manifest.json via atomic rename.
    let artifact_v2 = b"payload-v2-longer";
    let manifest_v2 = sample_manifest_json("0.3.0", "Rudis-0.3.0-linux-x86_64.zip", artifact_v2);
    write_atomic(dir.path(), "manifest.json", &manifest_v2);

    let r2 = srv.client.get(&url).send().await.expect("v2 request");
    assert_eq!(r2.status(), StatusCode::OK);
    let etag2 = r2
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("etag2")
        .to_owned();
    assert_ne!(etag1, etag2);
    let dto2: UpdateManifestDto = r2.json().await.expect("dto2");
    assert_eq!(dto2.version, AppVersion::new(0, 3, 0));

    // Deleting manifest.json must immediately invalidate the cache and return 404.
    std::fs::remove_file(dir.path().join("manifest.json")).expect("remove manifest");
    let r3 = srv.client.get(&url).send().await.expect("deleted request");
    assert_eq!(r3.status(), StatusCode::NOT_FOUND);
    let err: ApiError = r3.json().await.expect("404 api error");
    assert_eq!(err.code, ErrorCode::UpdatesNotConfigured);
}

#[tokio::test]
async fn manifest_returns_503_and_clears_cache_on_corrupt_oversize_or_symlink() {
    let dir = TempDir::new("updates-invalid");
    let artifact = b"valid-payload";
    let valid_manifest = sample_manifest_json("0.2.0", "Rudis-0.2.0-linux-x86_64.zip", artifact);
    let srv = spawn_server(Some(dir.path().to_path_buf())).await;
    let url = format!("{}/api/v1/updates/manifest", srv.base_url);

    // 1. Warm cache, then corrupt JSON -> 503 UPDATE_MANIFEST_INVALID.
    write_atomic(dir.path(), "manifest.json", &valid_manifest);
    assert_eq!(
        srv.client.get(&url).send().await.expect("warm 1").status(),
        StatusCode::OK
    );

    write_atomic(dir.path(), "manifest.json", b"{not valid json");
    let resp = srv.client.get(&url).send().await.expect("corrupt");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err: ApiError = resp.json().await.expect("corrupt error");
    assert_eq!(err.code, ErrorCode::UpdateManifestInvalid);

    // 2. Warm cache, then oversize (> 256 KiB) -> 503 UPDATE_MANIFEST_INVALID.
    write_atomic(dir.path(), "manifest.json", &valid_manifest);
    assert_eq!(
        srv.client.get(&url).send().await.expect("warm 2").status(),
        StatusCode::OK
    );

    let oversize = vec![b' '; MAX_MANIFEST_BYTES + 1];
    write_atomic(dir.path(), "manifest.json", &oversize);
    let resp = srv.client.get(&url).send().await.expect("oversize");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err: ApiError = resp.json().await.expect("oversize error");
    assert_eq!(err.code, ErrorCode::UpdateManifestInvalid);

    // 3. On Unix: warm cache, then replace with symlink -> 503 UPDATE_MANIFEST_INVALID.
    #[cfg(unix)]
    {
        write_atomic(dir.path(), "manifest.json", &valid_manifest);
        assert_eq!(
            srv.client.get(&url).send().await.expect("warm 3").status(),
            StatusCode::OK
        );

        let target = dir.path().join("real-manifest.json");
        std::fs::write(&target, &valid_manifest).expect("write symlink target");
        std::fs::remove_file(dir.path().join("manifest.json")).expect("remove old manifest");
        std::os::unix::fs::symlink(&target, dir.path().join("manifest.json"))
            .expect("create symlink");

        let resp = srv.client.get(&url).send().await.expect("symlink");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let err: ApiError = resp.json().await.expect("symlink error");
        assert_eq!(err.code, ErrorCode::UpdateManifestInvalid);
    }
}

#[tokio::test]
async fn artifact_downloads_whitelisted_file_and_rejects_unlisted() {
    let dir = TempDir::new("updates-artifact-ok");
    let filename = "Rudis-0.2.0-linux-x86_64.zip";
    let payload = b"PK\x03\x04fake-zip-contents-for-update-test";
    let expected_sha = sha256_hex(payload);

    write_atomic(dir.path(), filename, payload);
    write_atomic(dir.path(), "secret.txt", b"do-not-serve");
    let manifest = sample_manifest_json("0.2.0", filename, payload);
    write_atomic(dir.path(), "manifest.json", &manifest);

    let srv = spawn_server(Some(dir.path().to_path_buf())).await;

    // Whitelisted artifact downloads with all expected headers and exact body.
    let resp = srv
        .client
        .get(format!(
            "{}/api/v1/updates/artifacts/{filename}",
            srv.base_url
        ))
        .send()
        .await
        .expect("download artifact");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/octet-stream")
    );
    assert_eq!(
        resp.headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(payload.len().to_string().as_str())
    );
    assert_eq!(
        resp.headers().get(ETAG).and_then(|v| v.to_str().ok()),
        Some(format!("\"{expected_sha}\"").as_str())
    );
    assert_eq!(
        resp.headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some(format!("attachment; filename=\"{filename}\"").as_str())
    );
    assert_eq!(
        resp.headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=3600")
    );
    assert_eq!(
        resp.headers()
            .get(X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let body = resp.bytes().await.expect("artifact bytes");
    assert_eq!(body.as_ref(), payload.as_slice());

    // Unlisted file present on disk must be rejected with 404.
    let resp = srv
        .client
        .get(format!(
            "{}/api/v1/updates/artifacts/secret.txt",
            srv.base_url
        ))
        .send()
        .await
        .expect("unlisted artifact");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: ApiError = resp.json().await.expect("404 api error");
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn artifact_rejects_invalid_filename_symlink_and_size_mismatch() {
    let dir = TempDir::new("updates-artifact-reject");
    let filename = "Rudis-0.2.0-linux-x86_64.zip";
    let payload = b"expected-size-payload";
    let manifest = sample_manifest_json("0.2.0", filename, payload);
    write_atomic(dir.path(), "manifest.json", &manifest);
    write_atomic(dir.path(), filename, payload);

    let srv = spawn_server(Some(dir.path().to_path_buf())).await;

    // Invalid filenames -> 400 Bad Request (raw TCP avoids client-side URL normalization of `..`).
    let invalid_segments = ["%2e%2e%2fetc", "..", "a..b", "manifest.json", ".dot"];
    for segment in invalid_segments {
        let (status, body) =
            raw_get(srv.addr, &format!("/api/v1/updates/artifacts/{segment}")).await;
        assert_eq!(
            status, 400,
            "expected 400 for segment '{segment}', got {status}: {body}"
        );
        let err: ApiError = serde_json::from_str(&body).expect("400 api error");
        assert_eq!(err.code, ErrorCode::BadRequest);
    }

    // Size mismatch on disk vs manifest size_bytes -> 503 UPDATE_MANIFEST_INVALID.
    write_atomic(dir.path(), filename, b"truncated");
    let resp = srv
        .client
        .get(format!(
            "{}/api/v1/updates/artifacts/{filename}",
            srv.base_url
        ))
        .send()
        .await
        .expect("size mismatch request");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err: ApiError = resp.json().await.expect("503 size mismatch error");
    assert_eq!(err.code, ErrorCode::UpdateManifestInvalid);

    // On Unix: symlink artifact -> 503 UPDATE_MANIFEST_INVALID.
    #[cfg(unix)]
    {
        let target = dir.path().join("real-artifact.zip");
        std::fs::write(&target, payload).expect("write target");
        std::fs::remove_file(dir.path().join(filename)).expect("remove artifact");
        std::os::unix::fs::symlink(&target, dir.path().join(filename)).expect("create symlink");

        let resp = srv
            .client
            .get(format!(
                "{}/api/v1/updates/artifacts/{filename}",
                srv.base_url
            ))
            .send()
            .await
            .expect("symlink artifact request");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let err: ApiError = resp.json().await.expect("503 symlink error");
        assert_eq!(err.code, ErrorCode::UpdateManifestInvalid);
    }
}

#[tokio::test]
async fn update_rate_limits_return_429_and_stay_isolated_from_auth() {
    let dir = TempDir::new("updates-ratelimit");
    let filename = "Rudis-0.2.0-linux-x86_64.zip";
    let payload = b"small-artifact";
    write_atomic(dir.path(), filename, payload);
    write_atomic(
        dir.path(),
        "manifest.json",
        &sample_manifest_json("0.2.0", filename, payload),
    );

    let srv = spawn_server(Some(dir.path().to_path_buf())).await;
    let manifest_url = format!("{}/api/v1/updates/manifest", srv.base_url);
    let artifact_url = format!("{}/api/v1/updates/artifacts/{filename}", srv.base_url);

    // 60 manifest requests succeed; 61st returns 429 RATE_LIMITED.
    for i in 0..60 {
        let resp = srv
            .client
            .get(&manifest_url)
            .send()
            .await
            .expect("manifest");
        assert_eq!(resp.status(), StatusCode::OK, "manifest req #{i}");
    }
    let resp = srv
        .client
        .get(&manifest_url)
        .send()
        .await
        .expect("61st manifest");
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let err: ApiError = resp.json().await.expect("429 manifest error");
    assert_eq!(err.code, ErrorCode::RateLimited);

    // 20 artifact requests succeed (isolated from manifest bucket); 21st returns 429 RATE_LIMITED.
    for i in 0..20 {
        let resp = srv
            .client
            .get(&artifact_url)
            .send()
            .await
            .expect("artifact");
        assert_eq!(resp.status(), StatusCode::OK, "artifact req #{i}");
    }
    let resp = srv
        .client
        .get(&artifact_url)
        .send()
        .await
        .expect("21st artifact");
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let err: ApiError = resp.json().await.expect("429 artifact error");
    assert_eq!(err.code, ErrorCode::RateLimited);

    // Auth IP bucket for 127.0.0.1 must remain completely unaffected.
    assert!(
        srv.state
            .rate_limiter
            .check_auth_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .is_ok()
    );
}

#[test]
fn server_config_reads_optional_releases_dir() {
    assert_eq!(parse_releases_dir_env(None), None);
    assert_eq!(parse_releases_dir_env(Some("")), None);
    assert_eq!(parse_releases_dir_env(Some("   \t\n  ")), None);
    assert_eq!(
        parse_releases_dir_env(Some("/var/lib/rudis/releases")),
        Some(PathBuf::from("/var/lib/rudis/releases"))
    );
    assert_eq!(
        parse_releases_dir_env(Some("  /tmp/rudis-releases  ")),
        Some(PathBuf::from("/tmp/rudis-releases"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn manifest_returns_503_and_clears_cache_on_chmod_000_after_warmup() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestorePerms(PathBuf);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        }
    }

    let dir = TempDir::new("updates-chmod-000");
    let artifact = b"chmod-payload";
    let valid_manifest = sample_manifest_json("0.2.0", "Rudis-0.2.0-linux-x86_64.zip", artifact);
    let manifest_path = dir.path().join("manifest.json");
    write_atomic(dir.path(), "manifest.json", &valid_manifest);

    let srv = spawn_server(Some(dir.path().to_path_buf())).await;
    let url = format!("{}/api/v1/updates/manifest", srv.base_url);

    // Warm the cache.
    let resp = srv.client.get(&url).send().await.expect("warm request");
    assert_eq!(resp.status(), StatusCode::OK);

    // Revoke read permissions without changing mtime/len/ino.
    let _restore = RestorePerms(manifest_path.clone());
    std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000 manifest.json");

    let resp = srv
        .client
        .get(&url)
        .send()
        .await
        .expect("chmod 000 request");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err: ApiError = resp.json().await.expect("503 chmod error");
    assert_eq!(err.code, ErrorCode::UpdateManifestInvalid);

    // Restore permissions so TempDir cleans up cleanly and verify recovery.
    std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o644))
        .expect("restore manifest.json permissions");
    let resp = srv
        .client
        .get(&url)
        .send()
        .await
        .expect("recovered request");
    assert_eq!(resp.status(), StatusCode::OK);
}

#[cfg(unix)]
#[tokio::test]
async fn artifact_rejects_fifo_without_blocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    let dir = TempDir::new("updates-artifact-fifo");
    let filename = "Rudis-0.2.0-linux-x86_64.zip";
    let payload = b"fifo-placeholder";
    write_atomic(
        dir.path(),
        "manifest.json",
        &sample_manifest_json("0.2.0", filename, payload),
    );

    let fifo_path = dir.path().join(filename);
    let c_path = CString::new(fifo_path.as_os_str().as_bytes()).expect("valid CString path");
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    let srv = spawn_server(Some(dir.path().to_path_buf())).await;
    let url = format!("{}/api/v1/updates/artifacts/{filename}", srv.base_url);

    let resp = tokio::time::timeout(Duration::from_secs(5), srv.client.get(&url).send())
        .await
        .expect("FIFO artifact request must not block")
        .expect("FIFO artifact request");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err: ApiError = resp.json().await.expect("503 FIFO error");
    assert_eq!(err.code, ErrorCode::UpdateManifestInvalid);
}
