use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Path as AxumPath;
use axum::http::header::{ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::stream;
use rudis_core::updater::{
    ArtifactDownloadSpec, DownloadProgress, ManifestFetchOutcome, UpdateHttpClient,
    validate_redirect_hop,
};
use rudis_proto::{AppVersion, MAX_MANIFEST_BYTES, UpdateManifestDto, UpdateTargetDto};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use url::Url;
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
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

async fn spawn_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sample_manifest_json() -> String {
    let mut targets = BTreeMap::new();
    targets.insert(
        "linux-x86_64".to_string(),
        UpdateTargetDto {
            url: "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.zip".to_string(),
            sha256: "a".repeat(64),
            size_bytes: 1024,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    let manifest = UpdateManifestDto {
        schema_version: 1,
        version: AppVersion::new(0, 2, 0),
        min_supported_version: Some(AppVersion::new(0, 1, 0)),
        published_at: None,
        release_notes: Some("Bug fixes and stability improvements.".to_string()),
        targets,
    };
    serde_json::to_string(&manifest).expect("serialize manifest")
}

fn count_run_dirs(staging_root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(staging_root) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("run-"))
        })
        .count()
}

#[tokio::test]
async fn fetch_manifest_success_and_404_not_configured() {
    let manifest_body = sample_manifest_json();
    let app_ok = Router::new().route(
        "/api/v1/updates/manifest",
        get({
            let body = manifest_body.clone();
            move || {
                let body = body.clone();
                async move { (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body) }
            }
        }),
    );
    let base_ok = spawn_server(app_ok).await;

    let app_404 = Router::new().route(
        "/api/v1/updates/manifest",
        get(|| async { StatusCode::NOT_FOUND }),
    );
    let base_404 = spawn_server(app_404).await;

    let app_503 = Router::new().route(
        "/api/v1/updates/manifest",
        get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
    );
    let base_503 = spawn_server(app_503).await;

    let client = UpdateHttpClient::new().expect("create update client");

    let ok_outcome = client
        .fetch_manifest(&base_ok, Duration::from_secs(5))
        .await;
    match ok_outcome {
        ManifestFetchOutcome::Manifest(manifest) => {
            assert_eq!(manifest.version, AppVersion::new(0, 2, 0));
            assert!(manifest.targets.contains_key("linux-x86_64"));
        }
        other => panic!("expected Manifest, got {other:?}"),
    }

    let not_configured = client
        .fetch_manifest(&base_404, Duration::from_secs(5))
        .await;
    assert_eq!(not_configured, ManifestFetchOutcome::NotConfigured);

    let failed = client
        .fetch_manifest(&base_503, Duration::from_secs(5))
        .await;
    assert!(
        matches!(failed, ManifestFetchOutcome::Failed(ref msg) if msg.contains("503")),
        "expected Failed(503), got {failed:?}"
    );
}

#[tokio::test]
async fn fetch_manifest_skips_non_loopback_http_fail_open() {
    let client = UpdateHttpClient::new().expect("create update client");

    let outcome_domain = client
        .fetch_manifest("http://example.com", Duration::from_secs(2))
        .await;
    assert_eq!(outcome_domain, ManifestFetchOutcome::SkippedInsecureHttp);

    let outcome_ip = client
        .fetch_manifest("http://192.0.2.10:8080", Duration::from_secs(2))
        .await;
    assert_eq!(outcome_ip, ManifestFetchOutcome::SkippedInsecureHttp);
}

#[tokio::test]
async fn fetch_manifest_rejects_oversize_body_over_256kib() {
    let app = Router::new().route(
        "/api/v1/updates/manifest",
        get(|| async {
            // Stream chunks totaling MAX_MANIFEST_BYTES + 4096 without Content-Length.
            let chunk = vec![b' '; 16 * 1024];
            let chunk_count = (MAX_MANIFEST_BYTES / (16 * 1024)) + 1;
            let s =
                stream::iter((0..chunk_count).map(move |_| Ok::<_, std::io::Error>(chunk.clone())));
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from_stream(s))
                .expect("build streaming response")
        }),
    );
    let base = spawn_server(app).await;

    let client = UpdateHttpClient::new().expect("create update client");
    let outcome = client.fetch_manifest(&base, Duration::from_secs(5)).await;
    assert!(
        matches!(outcome, ManifestFetchOutcome::Failed(ref msg) if msg.contains("exceeds maximum")),
        "expected oversize Failed outcome, got {outcome:?}"
    );
}

#[tokio::test]
async fn redirect_policy_rejects_https_to_http_downgrade_userinfo_and_over_5_hops() {
    // 1. Direct unit validation of redirect/initial URL security rules.
    let https_server = Url::parse("https://rudis.example.test").expect("parse https server");
    let loopback_http_server = Url::parse("http://127.0.0.1:8080").expect("parse loopback server");

    // HTTPS server cannot point to loopback HTTP or remote HTTP.
    let loopback_http_target =
        Url::parse("http://127.0.0.1:9000/artifact.zip").expect("parse loopback target");
    assert!(validate_redirect_hop(&https_server, None, &loopback_http_target, 0).is_err());

    let remote_http_target =
        Url::parse("http://cdn.example.test/artifact.zip").expect("parse remote http target");
    assert!(
        validate_redirect_hop(&https_server, Some(&https_server), &remote_http_target, 0).is_err()
    );

    // Downgrade after an HTTPS hop is rejected even if server_url was loopback HTTP.
    let https_hop = Url::parse("https://cdn.example.test/step1").expect("parse https hop");
    assert!(
        validate_redirect_hop(
            &loopback_http_server,
            Some(&https_hop),
            &loopback_http_target,
            1
        )
        .is_err()
    );

    // Userinfo is rejected.
    let userinfo_url =
        Url::parse("https://user:secret@cdn.example.test/artifact.zip").expect("parse userinfo");
    assert!(validate_redirect_hop(&https_server, None, &userinfo_url, 0).is_err());

    // 5 hops (previous_count = 4) allowed, 6th hop (previous_count = 5) rejected.
    let https_target = Url::parse("https://cdn.example.test/final.zip").expect("parse target");
    assert!(validate_redirect_hop(&https_server, Some(&https_server), &https_target, 4).is_ok());
    assert!(validate_redirect_hop(&https_server, Some(&https_server), &https_target, 5).is_err());

    // 2. Live server tests for 5 hops (OK), 6 hops (rejected), userinfo redirect (rejected),
    // and remote HTTP redirect from loopback (rejected).
    let manifest_body = sample_manifest_json();
    let app = Router::new()
        .route(
            "/api/v1/updates/manifest",
            get(|| async { (StatusCode::FOUND, [(LOCATION, "/hop/1")]).into_response() }),
        )
        .route(
            "/hop/{n}",
            get({
                let body = manifest_body.clone();
                move |AxumPath(n): AxumPath<usize>| {
                    let body = body.clone();
                    async move {
                        if n < 5 {
                            let next = format!("/hop/{}", n + 1);
                            (StatusCode::FOUND, [(LOCATION, next)]).into_response()
                        } else {
                            (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body)
                                .into_response()
                        }
                    }
                }
            }),
        );
    let base_5_hops = spawn_server(app).await;
    let client = UpdateHttpClient::new().expect("create update client");
    let ok_5 = client
        .fetch_manifest(&base_5_hops, Duration::from_secs(5))
        .await;
    assert!(
        matches!(ok_5, ManifestFetchOutcome::Manifest(_)),
        "expected 5 redirects to succeed, got {ok_5:?}"
    );

    // 6 hops should fail.
    let app_6 = Router::new()
        .route(
            "/api/v1/updates/manifest",
            get(|| async { (StatusCode::FOUND, [(LOCATION, "/hop/1")]).into_response() }),
        )
        .route(
            "/hop/{n}",
            get({
                let body = manifest_body.clone();
                move |AxumPath(n): AxumPath<usize>| {
                    let body = body.clone();
                    async move {
                        if n < 6 {
                            let next = format!("/hop/{}", n + 1);
                            (StatusCode::FOUND, [(LOCATION, next)]).into_response()
                        } else {
                            (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body)
                                .into_response()
                        }
                    }
                }
            }),
        );
    let base_6_hops = spawn_server(app_6).await;
    let err_6 = client
        .fetch_manifest(&base_6_hops, Duration::from_secs(5))
        .await;
    assert!(
        matches!(err_6, ManifestFetchOutcome::Failed(_)),
        "expected 6 redirects to fail, got {err_6:?}"
    );

    // Redirect with userinfo should fail.
    let app_userinfo = Router::new().route(
        "/api/v1/updates/manifest",
        get(|| async {
            (
                StatusCode::FOUND,
                [(LOCATION, "http://user:pass@127.0.0.1:9/final")],
            )
                .into_response()
        }),
    );
    let base_userinfo = spawn_server(app_userinfo).await;
    let err_userinfo = client
        .fetch_manifest(&base_userinfo, Duration::from_secs(5))
        .await;
    assert!(
        matches!(err_userinfo, ManifestFetchOutcome::Failed(_)),
        "expected userinfo redirect to fail, got {err_userinfo:?}"
    );

    // download_artifact rejects http://127.0.0.1/... when server_url is https://... BEFORE request.
    let temp = TempDir::new("rudis-t5-https-to-loopback");
    let (_tx, mut rx) = watch::channel(false);
    let err = client
        .download_artifact(
            ArtifactDownloadSpec {
                server_url: "https://rudis.example.test",
                artifact_url: &format!("{base_5_hops}/api/v1/updates/artifacts/test.zip"),
                expected_sha256: &"a".repeat(64),
                expected_size_bytes: 128,
                staging_root: temp.path(),
            },
            &mut rx,
            |_| {},
        )
        .await;
    assert!(
        err.is_err(),
        "HTTPS server must not allow http://127.0.0.1 download_url"
    );
}

#[tokio::test]
async fn download_artifact_streams_verifies_sha256_and_reports_progress() {
    let payload: Vec<u8> = (0..(96 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected_sha = sha256_hex(&payload);
    let expected_len = payload.len() as u64;
    let saw_identity_encoding = Arc::new(AtomicBool::new(false));

    let app = Router::new().route(
        "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.zip",
        get({
            let payload = payload.clone();
            let saw_identity = Arc::clone(&saw_identity_encoding);
            move |headers: HeaderMap| {
                let payload = payload.clone();
                let saw_identity = Arc::clone(&saw_identity);
                async move {
                    if headers.get(ACCEPT_ENCODING) == Some(&HeaderValue::from_static("identity")) {
                        saw_identity.store(true, Ordering::SeqCst);
                    }
                    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                        payload.chunks(32 * 1024).map(|c| Ok(c.to_vec())).collect();
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_LENGTH, payload.len().to_string())
                        .body(Body::from_stream(stream::iter(chunks)))
                        .expect("build artifact response")
                }
            }
        }),
    );
    let base = spawn_server(app).await;

    let temp = TempDir::new("rudis-t5-download-ok");
    let client = UpdateHttpClient::new().expect("create update client");
    let (_tx, mut rx) = watch::channel(false);
    let mut progress_events: Vec<DownloadProgress> = Vec::new();

    let staged_path = client
        .download_artifact(
            ArtifactDownloadSpec {
                server_url: &base,
                artifact_url: "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.zip",
                expected_sha256: &expected_sha,
                expected_size_bytes: expected_len,
                staging_root: temp.path(),
            },
            &mut rx,
            |p| progress_events.push(p),
        )
        .await
        .expect("download artifact");

    assert!(
        saw_identity_encoding.load(Ordering::SeqCst),
        "Accept-Encoding: identity must be sent"
    );
    assert_eq!(
        staged_path.file_name().and_then(|n| n.to_str()),
        Some("Rudis-0.2.0-linux-x86_64.zip")
    );
    let written = std::fs::read(&staged_path).expect("read staged file");
    assert_eq!(written, payload);
    assert_eq!(
        progress_events.last().copied(),
        Some(DownloadProgress {
            downloaded_bytes: expected_len,
            total_bytes: expected_len,
        })
    );
}

#[tokio::test]
async fn download_artifact_rejects_content_length_mismatch_early() {
    let chunks_polled = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.zip",
        get({
            let chunks_polled = Arc::clone(&chunks_polled);
            move || {
                let chunks_polled = Arc::clone(&chunks_polled);
                async move {
                    let s = stream::unfold(0usize, move |state| {
                        let chunks_polled = Arc::clone(&chunks_polled);
                        async move {
                            if state >= 10 {
                                return None;
                            }
                            chunks_polled.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            Some((Ok::<_, std::io::Error>(vec![b'x'; 1024]), state + 1))
                        }
                    });
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_LENGTH, "10240")
                        .body(Body::from_stream(s))
                        .expect("build mismatch response")
                }
            }
        }),
    );
    let base = spawn_server(app).await;

    let temp = TempDir::new("rudis-t5-cl-mismatch");
    let client = UpdateHttpClient::new().expect("create update client");
    let (_tx, mut rx) = watch::channel(false);

    let err = client
        .download_artifact(
            ArtifactDownloadSpec {
                server_url: &base,
                artifact_url: "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.zip",
                expected_sha256: &"b".repeat(64),
                expected_size_bytes: 512,
                staging_root: temp.path(),
            },
            &mut rx,
            |_| {},
        )
        .await
        .expect_err("Content-Length mismatch must fail");

    assert!(
        err.to_string().contains("Content-Length mismatch"),
        "unexpected error: {err}"
    );
    assert_eq!(
        count_run_dirs(temp.path()),
        0,
        "staging dir must not leave run-* on early Content-Length rejection"
    );
}

#[tokio::test]
async fn download_artifact_rejects_bad_sha256_and_size_overflow_and_cleans_staging() {
    let payload = vec![0x42u8; 4096];
    let wrong_sha = sha256_hex(b"completely-different-bytes");

    let app = Router::new()
        .route(
            "/api/v1/updates/artifacts/bad-sha.zip",
            get({
                let payload = payload.clone();
                move || {
                    let payload = payload.clone();
                    async move {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_LENGTH, payload.len().to_string())
                            .body(Body::from(payload))
                            .expect("build bad sha response")
                    }
                }
            }),
        )
        .route(
            "/api/v1/updates/artifacts/overflow.zip",
            get(|| async {
                // Chunked response with no Content-Length that sends 8 KiB when 2 KiB expected.
                let chunks = (0..4).map(|_| Ok::<_, std::io::Error>(vec![0x55u8; 2048]));
                Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::from_stream(stream::iter(chunks)))
                    .expect("build overflow response")
            }),
        );
    let base = spawn_server(app).await;

    let temp = TempDir::new("rudis-t5-bad-sha-overflow");
    let client = UpdateHttpClient::new().expect("create update client");
    let (_tx, mut rx) = watch::channel(false);

    // 1. Bad SHA-256
    let sha_err = client
        .download_artifact(
            ArtifactDownloadSpec {
                server_url: &base,
                artifact_url: "/api/v1/updates/artifacts/bad-sha.zip",
                expected_sha256: &wrong_sha,
                expected_size_bytes: payload.len() as u64,
                staging_root: temp.path(),
            },
            &mut rx,
            |_| {},
        )
        .await
        .expect_err("bad SHA-256 must fail");
    assert!(
        sha_err.to_string().contains("SHA-256 mismatch"),
        "unexpected error: {sha_err}"
    );
    assert_eq!(count_run_dirs(temp.path()), 0, "staging must be cleaned up");

    // 2. Streaming size overflow
    let overflow_err = client
        .download_artifact(
            ArtifactDownloadSpec {
                server_url: &base,
                artifact_url: "/api/v1/updates/artifacts/overflow.zip",
                expected_sha256: &wrong_sha,
                expected_size_bytes: 2048,
                staging_root: temp.path(),
            },
            &mut rx,
            |_| {},
        )
        .await
        .expect_err("size overflow must fail");
    assert!(
        overflow_err.to_string().contains("exceeded expected"),
        "unexpected error: {overflow_err}"
    );
    assert_eq!(count_run_dirs(temp.path()), 0, "staging must be cleaned up");
}

#[tokio::test]
async fn download_artifact_cancels_via_watch_and_cleans_staging() {
    let first_chunk_sent = Arc::new(Notify::new());
    let app = Router::new().route(
        "/api/v1/updates/artifacts/slow.zip",
        get({
            let first_chunk_sent = Arc::clone(&first_chunk_sent);
            move || {
                let first_chunk_sent = Arc::clone(&first_chunk_sent);
                async move {
                    let s = stream::unfold(0u8, move |step| {
                        let first_chunk_sent = Arc::clone(&first_chunk_sent);
                        async move {
                            match step {
                                0 => {
                                    first_chunk_sent.notify_one();
                                    Some((Ok::<_, std::io::Error>(vec![0x11u8; 1024]), 1))
                                }
                                _ => {
                                    std::future::pending::<()>().await;
                                    None
                                }
                            }
                        }
                    });
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_LENGTH, "4096")
                        .body(Body::from_stream(s))
                        .expect("build slow response")
                }
            }
        }),
    );
    let base = spawn_server(app).await;

    let temp = TempDir::new("rudis-t5-cancel");
    let client = UpdateHttpClient::new().expect("create update client");
    let (cancel_tx, mut cancel_rx) = watch::channel(false);

    let cancel_task = tokio::spawn(async move {
        first_chunk_sent.notified().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = cancel_tx.send(true);
    });

    let err = client
        .download_artifact(
            ArtifactDownloadSpec {
                server_url: &base,
                artifact_url: "/api/v1/updates/artifacts/slow.zip",
                expected_sha256: &"c".repeat(64),
                expected_size_bytes: 4096,
                staging_root: temp.path(),
            },
            &mut cancel_rx,
            |_| {},
        )
        .await
        .expect_err("cancelled download must return Err");

    let _ = cancel_task.await;
    assert!(
        err.to_string().contains("cancelled"),
        "unexpected error: {err}"
    );
    assert_eq!(
        count_run_dirs(temp.path()),
        0,
        "cancelled download must remove run-* staging directory"
    );
}
