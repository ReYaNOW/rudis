use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rudis_core::updater::{ManifestFetchOutcome, UpdateHttpClient};
use rudis_core::{
    AppStateSnapshot, BackoffPolicy, CoreCommand, CorePreparedUpdate, CoreRuntime,
    CoreRuntimeConfig, CoreStagedArtifactKind, CoreUpdateError, CoreUpdateTargetAccess,
    CountingUiWaker, HttpClient, HttpError, InMemorySecretStore, InMemoryStorage, MockMediaEngine,
    NoopNotificationSink, SessionTokens, UpdateInstaller, UpdateUiState, WsConnectionState,
    WsSyncClient, WsSyncEvent, current_target_platform,
};
use rudis_proto::{
    AppVersion, DependencyStatus, HealthResponse, ReadyResponse, ServerInfoDto, UpdateManifestDto,
    UpdateTargetDto,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Helpers: TempDirGuard, SHA-256, deterministic PKZIP stored (method 0) codec
// ---------------------------------------------------------------------------

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Builds a valid PKZIP stored (compression method 0, IEEE CRC-32) archive in memory.
fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut central_dir = Vec::new();

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).expect("entry name fits in u16");
        let data_len = u32::try_from(data.len()).expect("entry data fits in u32");
        let local_offset = u32::try_from(archive.len()).expect("local offset fits in u32");
        let crc = crc32_ieee(data);

        // Local File Header (30 bytes + name + data).
        archive.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes()); // version needed
        archive.extend_from_slice(&0u16.to_le_bytes()); // flags
        archive.extend_from_slice(&0u16.to_le_bytes()); // method 0 = stored
        archive.extend_from_slice(&0u16.to_le_bytes()); // mod time
        archive.extend_from_slice(&0u16.to_le_bytes()); // mod date
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&data_len.to_le_bytes());
        archive.extend_from_slice(&data_len.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra len
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(data);

        // Central Directory File Header (46 bytes + name).
        central_dir.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // flags
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // method 0 = stored
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&data_len.to_le_bytes());
        central_dir.extend_from_slice(&data_len.to_le_bytes());
        central_dir.extend_from_slice(&name_len.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = u32::try_from(archive.len()).expect("central dir offset fits in u32");
    let cd_size = u32::try_from(central_dir.len()).expect("central dir size fits in u32");
    let entry_count = u16::try_from(entries.len()).expect("entry count fits in u16");

    archive.extend_from_slice(&central_dir);

    // End of Central Directory Record (22 bytes).
    archive.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // this disk
    archive.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    archive.extend_from_slice(&entry_count.to_le_bytes());
    archive.extend_from_slice(&entry_count.to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // comment len

    archive
}

fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16, String> {
    let slice = buf
        .get(offset..offset + 2)
        .ok_or_else(|| format!("unexpected EOF reading u16 at offset {offset}"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32, String> {
    let slice = buf
        .get(offset..offset + 4)
        .ok_or_else(|| format!("unexpected EOF reading u32 at offset {offset}"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn validate_safe_zip_entry_path(raw_name: &str) -> Result<(PathBuf, String), String> {
    if raw_name.is_empty()
        || raw_name.starts_with('/')
        || raw_name.contains('\\')
        || raw_name.contains(':')
        || raw_name.contains('\0')
    {
        return Err(format!("forbidden archive entry path: {raw_name}"));
    }

    let mut rel_path = PathBuf::new();
    let mut normalized_parts = Vec::new();
    for component in Path::new(raw_name).components() {
        match component {
            Component::Normal(part) => {
                let seg = part
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 path component in {raw_name}"))?;
                if seg.is_empty() || seg == "." || seg == ".." {
                    return Err(format!("disallowed path segment '{seg}' in {raw_name}"));
                }
                rel_path.push(seg);
                normalized_parts.push(seg.to_ascii_lowercase());
            }
            _ => {
                return Err(format!("path traversal or root component in {raw_name}"));
            }
        }
    }

    if normalized_parts.is_empty() {
        return Err(format!("empty relative archive path: {raw_name}"));
    }

    Ok((rel_path, normalized_parts.join("/")))
}

/// Safely extracts a stored (method 0) PKZIP archive into `dest_dir`,
/// validating EOCD, central directory, local headers, CRC-32, and path traversal.
fn extract_stored_zip_safely(archive_path: &Path, dest_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let bytes = fs::read(archive_path).map_err(|err| format!("failed to read archive: {err}"))?;
    if bytes.len() < 22 {
        return Err("archive too small to contain EOCD".to_string());
    }

    let min_eocd = bytes.len().saturating_sub(22 + usize::from(u16::MAX));
    let mut eocd_pos = None;
    for pos in (min_eocd..=bytes.len() - 22).rev() {
        if read_u32_le(&bytes, pos)? == 0x0605_4B50 {
            let comment_len = usize::from(read_u16_le(&bytes, pos + 20)?);
            if pos + 22 + comment_len == bytes.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.ok_or_else(|| "missing PKZIP EOCD signature".to_string())?;

    let entry_count = usize::from(read_u16_le(&bytes, eocd_pos + 10)?);
    let cd_size = read_u32_le(&bytes, eocd_pos + 12)? as usize;
    let cd_offset = read_u32_le(&bytes, eocd_pos + 16)? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| "central directory offset overflow".to_string())?;
    if cd_end > eocd_pos {
        return Err("central directory extends past EOCD".to_string());
    }

    fs::create_dir_all(dest_dir).map_err(|err| format!("failed to create dest dir: {err}"))?;

    let mut seen_paths = HashSet::with_capacity(entry_count);
    let mut extracted = Vec::with_capacity(entry_count);
    let mut cursor = cd_offset;

    for _ in 0..entry_count {
        if cursor.saturating_add(46) > cd_end {
            return Err("truncated central directory entry".to_string());
        }
        if read_u32_le(&bytes, cursor)? != 0x0201_4B50 {
            return Err("invalid central directory signature".to_string());
        }
        let method = read_u16_le(&bytes, cursor + 10)?;
        if method != 0 {
            return Err(format!("unsupported zip compression method: {method}"));
        }
        let expected_crc = read_u32_le(&bytes, cursor + 16)?;
        let comp_size = read_u32_le(&bytes, cursor + 20)? as usize;
        let uncomp_size = read_u32_le(&bytes, cursor + 24)? as usize;
        if comp_size != uncomp_size {
            return Err("stored entry compressed/uncompressed size mismatch".to_string());
        }
        let name_len = usize::from(read_u16_le(&bytes, cursor + 28)?);
        let extra_len = usize::from(read_u16_le(&bytes, cursor + 30)?);
        let comment_len = usize::from(read_u16_le(&bytes, cursor + 32)?);
        let local_offset = read_u32_le(&bytes, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "entry name length overflow".to_string())?;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| "central directory entry length overflow".to_string())?;
        if next_cursor > cd_end {
            return Err("central directory entry extends past central directory".to_string());
        }

        let raw_name = std::str::from_utf8(&bytes[name_start..name_end])
            .map_err(|err| format!("invalid UTF-8 entry name: {err}"))?;
        let (rel_path, normalized_key) = validate_safe_zip_entry_path(raw_name)?;
        if !seen_paths.insert(normalized_key) {
            return Err(format!("duplicate archive path: {raw_name}"));
        }

        if local_offset.saturating_add(30) > cd_offset {
            return Err("truncated local file header".to_string());
        }
        if read_u32_le(&bytes, local_offset)? != 0x0403_4B50 {
            return Err("invalid local file header signature".to_string());
        }
        let lfh_method = read_u16_le(&bytes, local_offset + 8)?;
        if lfh_method != 0 {
            return Err(format!("local header method mismatch: {lfh_method}"));
        }
        let lfh_name_len = usize::from(read_u16_le(&bytes, local_offset + 26)?);
        let lfh_extra_len = usize::from(read_u16_le(&bytes, local_offset + 28)?);
        let data_start = local_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lfh_name_len))
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| "local file header length overflow".to_string())?;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| "local file data length overflow".to_string())?;
        if data_end > cd_offset {
            return Err("local file data extends past central directory".to_string());
        }

        let payload = &bytes[data_start..data_end];
        let actual_crc = crc32_ieee(payload);
        if actual_crc != expected_crc {
            return Err(format!(
                "CRC-32 mismatch for {raw_name}: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            ));
        }

        let out_path = dest_dir.join(&rel_path);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create parent dir: {err}"))?;
        }
        let mut out_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out_path)
            .map_err(|err| format!("failed to create extracted file: {err}"))?;
        out_file
            .write_all(payload)
            .map_err(|err| format!("failed to write extracted file: {err}"))?;
        extracted.push(out_path);

        cursor = next_cursor;
    }

    if cursor != cd_end {
        return Err("trailing bytes in central directory".to_string());
    }

    Ok(extracted)
}

// ---------------------------------------------------------------------------
// RealZipUpdateInstaller: unpacks downloaded ZIP into a temp dir safely
// ---------------------------------------------------------------------------

struct PrepareGate {
    started_tx: Mutex<Option<std_mpsc::Sender<()>>>,
    release_rx: Mutex<Option<std_mpsc::Receiver<()>>>,
}

struct RealZipUpdateInstaller {
    staging_root: PathBuf,
    extract_dir: PathBuf,
    prepare_calls: AtomicUsize,
    restart_notifications: AtomicUsize,
    extracted_paths: Mutex<Vec<PathBuf>>,
    gate: Option<PrepareGate>,
}

impl std::fmt::Debug for RealZipUpdateInstaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealZipUpdateInstaller")
            .field("staging_root", &self.staging_root)
            .field("extract_dir", &self.extract_dir)
            .finish_non_exhaustive()
    }
}

impl RealZipUpdateInstaller {
    fn new(staging_root: PathBuf, extract_dir: PathBuf) -> Self {
        Self {
            staging_root,
            extract_dir,
            prepare_calls: AtomicUsize::new(0),
            restart_notifications: AtomicUsize::new(0),
            extracted_paths: Mutex::new(Vec::new()),
            gate: None,
        }
    }

    fn with_prepare_gate(mut self) -> (Self, std_mpsc::Receiver<()>, std_mpsc::Sender<()>) {
        let (started_tx, started_rx) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel();
        self.gate = Some(PrepareGate {
            started_tx: Mutex::new(Some(started_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        (self, started_rx, release_tx)
    }

    fn prepare_calls(&self) -> usize {
        self.prepare_calls.load(Ordering::SeqCst)
    }

    fn restart_notifications(&self) -> usize {
        self.restart_notifications.load(Ordering::SeqCst)
    }

    fn extracted_paths(&self) -> Vec<PathBuf> {
        self.extracted_paths.lock().unwrap().clone()
    }
}

impl UpdateInstaller for RealZipUpdateInstaller {
    fn check_install_target(&self) -> CoreUpdateTargetAccess {
        CoreUpdateTargetAccess::Writable
    }

    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError> {
        Ok(self.staging_root.clone())
    }

    fn prepare_update(
        &self,
        staged_archive: &Path,
        kind: CoreStagedArtifactKind,
        version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError> {
        self.prepare_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = self.gate.as_ref() {
            if let Some(tx) = gate.started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = gate.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
        }
        if kind != CoreStagedArtifactKind::ZipArchive {
            return Err(CoreUpdateError::new(format!(
                "expected ZipArchive, got {kind:?}"
            )));
        }
        let extracted = extract_stored_zip_safely(staged_archive, &self.extract_dir)
            .map_err(CoreUpdateError::new)?;
        *self.extracted_paths.lock().unwrap() = extracted;
        Ok(CorePreparedUpdate(Arc::new(version.to_string())))
    }

    fn take_last_update_error(&self) -> Option<String> {
        None
    }

    fn cleanup_stale_staging(&self) {}

    fn notify_restart_ready(&self, _prepared: CorePreparedUpdate) {
        self.restart_notifications.fetch_add(1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Loopback HTTP server for updater E2E & TLS fail-closed tests
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum ArtifactResponse {
    Bytes(Vec<u8>),
    GatedBytes {
        first_chunk: Vec<u8>,
        rest: Vec<u8>,
        started: Arc<Notify>,
        gate: Arc<Notify>,
    },
}

struct LoopbackUpdateServer {
    manifest: UpdateManifestDto,
    artifact: ArtifactResponse,
    manifest_hits: AtomicUsize,
    healthz_hits: AtomicUsize,
}

async fn spawn_http_server(state: Arc<LoopbackUpdateServer>) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/readyz", get(handle_readyz))
        .route("/api/v1/server/info", get(handle_server_info))
        .route("/api/v1/updates/manifest", get(handle_manifest))
        .route("/api/v1/updates/artifacts/{name}", get(handle_artifact))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback HTTP listener");
    let addr = listener.local_addr().expect("loopback local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn handle_healthz(State(state): State<Arc<LoopbackUpdateServer>>) -> Response {
    state.healthz_hits.fetch_add(1, Ordering::SeqCst);
    axum::Json(HealthResponse {
        status: "ok".to_string(),
    })
    .into_response()
}

async fn handle_readyz() -> Response {
    axum::Json(ReadyResponse {
        postgres: DependencyStatus::Ok,
        livekit: DependencyStatus::Ok,
    })
    .into_response()
}

async fn handle_server_info() -> Response {
    axum::Json(ServerInfoDto {
        server_name: "Rudis Loopback Test".to_string(),
        require_invite_code: false,
        allow_guest_join: true,
        max_attachment_bytes: 10 * 1024 * 1024,
        proto_version: 1,
    })
    .into_response()
}

async fn handle_manifest(State(state): State<Arc<LoopbackUpdateServer>>) -> Response {
    state.manifest_hits.fetch_add(1, Ordering::SeqCst);
    axum::Json(state.manifest.clone()).into_response()
}

async fn handle_artifact(State(state): State<Arc<LoopbackUpdateServer>>) -> Response {
    match state.artifact.clone() {
        ArtifactResponse::Bytes(bytes) => {
            let len = bytes.len();
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&len.to_string()).expect("content-length header"),
            );
            resp
        }
        ArtifactResponse::GatedBytes {
            first_chunk,
            rest,
            started,
            gate,
        } => {
            let total_len = first_chunk.len() + rest.len();
            let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
            tokio::spawn(async move {
                let _ = tx.send(Ok(first_chunk)).await;
                started.notify_one();
                gate.notified().await;
                let _ = tx.send(Ok(rest)).await;
            });
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            let mut resp = Response::new(Body::from_stream(stream));
            resp.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&total_len.to_string()).expect("content-length header"),
            );
            resp
        }
    }
}

fn make_manifest(
    version: AppVersion,
    target_key: &str,
    sha256: String,
    size_bytes: u64,
) -> UpdateManifestDto {
    let mut targets = BTreeMap::new();
    targets.insert(
        target_key.to_string(),
        UpdateTargetDto {
            url: "/api/v1/updates/artifacts/rudis-update.zip".to_string(),
            sha256,
            size_bytes,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        },
    );
    UpdateManifestDto {
        schema_version: 1,
        version,
        min_supported_version: None,
        published_at: None,
        release_notes: Some("Real ZIP update".to_string()),
        targets,
    }
}

fn fast_backoff() -> BackoffPolicy {
    BackoffPolicy {
        base_ms: 20,
        max_ms: 50,
        jitter_ratio: 0.0,
    }
}

async fn wait_for(
    runtime: &CoreRuntime,
    timeout: Duration,
    predicate: impl Fn(&AppStateSnapshot) -> bool,
) -> AppStateSnapshot {
    let mut rx = runtime.subscribe_snapshots();
    {
        let current = (**rx.borrow()).clone();
        if predicate(&current) {
            return current;
        }
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for snapshot condition; last update state: {:?}",
            rx.borrow().update,
        );
        tokio::time::timeout(remaining, rx.changed())
            .await
            .expect("timed out waiting for snapshot change")
            .expect("snapshot channel closed");
        let snap = (**rx.borrow()).clone();
        if predicate(&snap) {
            return snap;
        }
    }
}

async fn wait_until(timeout: Duration, condition: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for test condition"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn count_run_dirs(staging_root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(staging_root) else {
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

// ---------------------------------------------------------------------------
// 1. Fail-closed HTTPS against plain HTTP loopback server
// ---------------------------------------------------------------------------

#[tokio::test]
async fn https_clients_fail_closed_against_plain_http_loopback() {
    let dummy_zip = build_stored_zip(&[("version.txt", b"0.2.0")]);
    let target_key = current_target_platform();
    let manifest = make_manifest(
        AppVersion::new(0, 2, 0),
        &target_key,
        sha256_hex(&dummy_zip),
        dummy_zip.len() as u64,
    );
    let server = Arc::new(LoopbackUpdateServer {
        manifest,
        artifact: ArtifactResponse::Bytes(dummy_zip),
        manifest_hits: AtomicUsize::new(0),
        healthz_hits: AtomicUsize::new(0),
    });
    let addr = spawn_http_server(Arc::clone(&server)).await;
    let https_url = format!("https://{addr}");

    let update_client = UpdateHttpClient::new().expect("build UpdateHttpClient");
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        update_client.fetch_manifest(&https_url, Duration::from_secs(4)),
    )
    .await
    .expect("fetch_manifest must not hang against plain HTTP");
    match outcome {
        ManifestFetchOutcome::Failed(reason) => {
            assert!(
                !reason.is_empty(),
                "expected non-empty TLS handshake error message"
            );
        }
        other => panic!("expected ManifestFetchOutcome::Failed on TLS mismatch, got {other:?}"),
    }

    let http_client = HttpClient::new(&https_url).expect("build HttpClient");
    let health_res = tokio::time::timeout(Duration::from_secs(5), http_client.healthz())
        .await
        .expect("HttpClient::healthz must not hang against plain HTTP");
    match health_res {
        Err(HttpError::Transport(reason)) => {
            assert!(
                !reason.is_empty(),
                "expected non-empty transport error on TLS mismatch"
            );
        }
        other => panic!("expected Err(HttpError::Transport) on plain HTTP, got {other:?}"),
    }

    assert_eq!(
        server.manifest_hits.load(Ordering::SeqCst),
        0,
        "HTTPS UpdateHttpClient must not fall back to plain HTTP"
    );
    assert_eq!(
        server.healthz_hits.load(Ordering::SeqCst),
        0,
        "HTTPS HttpClient must not fall back to plain HTTP"
    );
}

// ---------------------------------------------------------------------------
// 2. Fail-closed HTTPS against immediate TCP close
// ---------------------------------------------------------------------------

#[tokio::test]
async fn https_clients_fail_closed_against_immediate_tcp_close() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind TCP listener");
    let addr = listener.local_addr().expect("TCP local_addr");
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_bg = Arc::clone(&accepted);

    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _peer)) = listener.accept().await {
            accepted_bg.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });

    let https_url = format!("https://{addr}");

    let update_client = UpdateHttpClient::new().expect("build UpdateHttpClient");
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        update_client.fetch_manifest(&https_url, Duration::from_secs(4)),
    )
    .await
    .expect("UpdateHttpClient must fail promptly on immediate TCP close");
    assert!(
        matches!(outcome, ManifestFetchOutcome::Failed(_)),
        "expected ManifestFetchOutcome::Failed on immediate TCP close, got {outcome:?}"
    );

    let http_client = HttpClient::new(&https_url).expect("build HttpClient");
    let health_res = tokio::time::timeout(Duration::from_secs(5), http_client.healthz())
        .await
        .expect("HttpClient must fail promptly on immediate TCP close");
    assert!(
        matches!(health_res, Err(HttpError::Transport(_))),
        "expected Err(HttpError::Transport) on immediate TCP close, got {health_res:?}"
    );

    assert!(
        accepted.load(Ordering::SeqCst) >= 2,
        "expected both HTTPS clients to dial the loopback TCP listener"
    );
    accept_task.abort();
}

// ---------------------------------------------------------------------------
// 3. Fail-closed WSS against non-TLS garbage TCP response
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wss_client_fails_closed_against_non_tls_tcp_garbage() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind TCP listener");
    let addr = listener.local_addr().expect("TCP local_addr");
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_bg = Arc::clone(&accepted);

    let accept_task = tokio::spawn(async move {
        while let Ok((mut stream, _peer)) = listener.accept().await {
            accepted_bg.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nnot-tls").await;
            let _ = stream.flush().await;
            drop(stream);
        }
    });

    // Part A: Direct wss:// handshake (same connector used by WsSyncClient) rejects garbage TCP.
    let wss_url = format!("wss://{addr}/api/v1/ws");
    let direct_res = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async(wss_url.as_str()),
    )
    .await
    .expect("wss:// connect must fail promptly against garbage TCP");
    assert!(
        direct_res.is_err(),
        "wss:// connect must reject non-TLS HTTP response"
    );

    // Part B: Real WsSyncClient with https:// server URL emits ProtocolError and stops cleanly.
    let http = HttpClient::new(&format!("https://{addr}")).expect("build HttpClient");
    assert_eq!(
        http.ws_url().expect("derive wss url").as_str(),
        wss_url,
        "https:// server URL must map to wss:// WebSocket URL"
    );
    http.set_tokens(Some(SessionTokens {
        access_token: "test-access".to_string(),
        refresh_token: "test-refresh".to_string(),
        session_id: Uuid::new_v4(),
        expires_in_secs: 3600,
    }))
    .await;

    let (handle, mut events) = WsSyncClient::new(http)
        .with_backoff(fast_backoff())
        .spawn(BTreeMap::new());

    let mut saw_protocol_error = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_protocol_error {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for WsSyncEvent::ProtocolError"
        );
        let event = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("timed out receiving WsSyncEvent")
            .expect("WsSyncEvent channel closed unexpectedly");
        match event {
            WsSyncEvent::ProtocolError(msg) => {
                assert!(!msg.is_empty());
                saw_protocol_error = true;
            }
            WsSyncEvent::StateChanged(WsConnectionState::Connected)
            | WsSyncEvent::HelloAck { .. } => {
                panic!("WsSyncClient must never connect against non-TLS garbage TCP");
            }
            _ => {}
        }
    }

    handle.stop();

    let mut saw_disconnected = false;
    let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = stop_deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for WsSyncClient clean shutdown"
        );
        match tokio::time::timeout(remaining, events.recv())
            .await
            .expect("timed out waiting for WsSyncClient shutdown event")
        {
            Some(WsSyncEvent::StateChanged(WsConnectionState::Disconnected)) => {
                saw_disconnected = true;
            }
            Some(_) => {}
            None => break,
        }
    }

    assert!(
        saw_disconnected,
        "WsSyncClient must emit Disconnected on clean stop"
    );
    assert!(
        accepted.load(Ordering::SeqCst) >= 2,
        "expected both wss:// direct connect and WsSyncClient to hit loopback listener"
    );
    accept_task.abort();
}

// ---------------------------------------------------------------------------
// 4. Real ZIP + SHA-256 + CoreRuntime updater E2E -> ReadyToRestart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn updater_real_zip_e2e_reaches_ready_to_restart() {
    let tmp = TempDirGuard::new("rudis-real-zip-e2e");
    let staging_root = tmp.path().join("staging");
    let extract_dir = tmp.path().join("extracted");

    let binary_payload = b"\x7fELFrudis-real-zip-binary-payload-0.2.0".to_vec();
    let version_payload = b"version=0.2.0\nchannel=stable\n".to_vec();
    let zip_bytes = build_stored_zip(&[
        ("bin/rudis-desktop.bin", &binary_payload),
        ("share/version.txt", &version_payload),
    ]);
    let split_at = zip_bytes.len() / 2;
    let first_chunk = zip_bytes[..split_at].to_vec();
    let rest = zip_bytes[split_at..].to_vec();

    let download_started = Arc::new(Notify::new());
    let download_gate = Arc::new(Notify::new());

    let target_key = current_target_platform();
    let manifest = make_manifest(
        AppVersion::new(0, 2, 0),
        &target_key,
        sha256_hex(&zip_bytes),
        zip_bytes.len() as u64,
    );
    let server = Arc::new(LoopbackUpdateServer {
        manifest,
        artifact: ArtifactResponse::GatedBytes {
            first_chunk,
            rest,
            started: Arc::clone(&download_started),
            gate: Arc::clone(&download_gate),
        },
        manifest_hits: AtomicUsize::new(0),
        healthz_hits: AtomicUsize::new(0),
    });
    let addr = spawn_http_server(Arc::clone(&server)).await;
    let base_url = format!("http://{addr}");

    let (installer, prepare_started_rx, prepare_release_tx) =
        RealZipUpdateInstaller::new(staging_root, extract_dir.clone()).with_prepare_gate();
    let installer = Arc::new(installer);

    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(base_url),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: target_key,
            update_installer: Arc::clone(&installer) as Arc<dyn UpdateInstaller>,
            ..CoreRuntimeConfig::default()
        },
    )
    .expect("spawn CoreRuntime");

    wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;

    runtime.send_command(CoreCommand::StartUpdateDownload);
    tokio::time::timeout(Duration::from_secs(5), download_started.notified())
        .await
        .expect("artifact download did not start");
    wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Downloading { .. })
    })
    .await;

    // Release download stream -> streaming SHA-256 passes -> prepare_update begins (Installing).
    download_gate.notify_one();
    tokio::task::spawn_blocking(move || {
        prepare_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("prepare_update did not start");
    })
    .await
    .expect("join prepare_started wait");

    wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Installing { .. })
    })
    .await;

    // Release prepare_update -> real ZIP extraction completes -> ReadyToRestart.
    prepare_release_tx
        .send(())
        .expect("release prepare_update gate");
    let ready = wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::ReadyToRestart { .. })
    })
    .await;
    match ready.update {
        UpdateUiState::ReadyToRestart { info } => {
            assert_eq!(info.latest_version, "0.2.0");
        }
        other => panic!("expected ReadyToRestart, got {other:?}"),
    }

    wait_until(Duration::from_secs(5), || {
        installer.restart_notifications() == 1
    })
    .await;
    assert_eq!(installer.prepare_calls(), 1);
    assert_eq!(installer.extracted_paths().len(), 2);

    let extracted_bin = extract_dir.join("bin").join("rudis-desktop.bin");
    let extracted_ver = extract_dir.join("share").join("version.txt");
    assert_eq!(
        fs::read(&extracted_bin).expect("read extracted binary"),
        binary_payload
    );
    assert_eq!(
        fs::read(&extracted_ver).expect("read extracted version"),
        version_payload
    );
}

// ---------------------------------------------------------------------------
// 5. Negative real-ZIP cases: SHA-256 mismatch, truncated ZIP, path traversal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn updater_real_zip_rejects_sha256_mismatch() {
    let tmp = TempDirGuard::new("rudis-real-zip-bad-sha");
    let staging_root = tmp.path().join("staging");
    let extract_dir = tmp.path().join("extracted");

    let zip_bytes = build_stored_zip(&[("bin/rudis-desktop.bin", b"valid-zip-content")]);
    let target_key = current_target_platform();
    let wrong_sha = "0".repeat(64);
    assert_ne!(wrong_sha, sha256_hex(&zip_bytes));

    let manifest = make_manifest(
        AppVersion::new(0, 2, 0),
        &target_key,
        wrong_sha,
        zip_bytes.len() as u64,
    );
    let server = Arc::new(LoopbackUpdateServer {
        manifest,
        artifact: ArtifactResponse::Bytes(zip_bytes),
        manifest_hits: AtomicUsize::new(0),
        healthz_hits: AtomicUsize::new(0),
    });
    let addr = spawn_http_server(Arc::clone(&server)).await;

    let installer = Arc::new(RealZipUpdateInstaller::new(
        staging_root.clone(),
        extract_dir.clone(),
    ));
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(format!("http://{addr}")),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: target_key,
            update_installer: Arc::clone(&installer) as Arc<dyn UpdateInstaller>,
            ..CoreRuntimeConfig::default()
        },
    )
    .expect("spawn CoreRuntime");

    wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;

    runtime.send_command(CoreCommand::StartUpdateDownload);
    let failed = wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Failed { .. })
    })
    .await;
    match failed.update {
        UpdateUiState::Failed { message, .. } => {
            assert!(!message.is_empty());
        }
        other => panic!("expected Failed on SHA-256 mismatch, got {other:?}"),
    }

    assert_eq!(
        installer.prepare_calls(),
        0,
        "prepare_update must not run when SHA-256 verification fails"
    );
    assert_eq!(installer.restart_notifications(), 0);
    assert!(!extract_dir.exists());
    assert_eq!(
        count_run_dirs(&staging_root),
        0,
        "failed SHA-256 download must clean up staging run directory"
    );
}

#[tokio::test]
async fn updater_real_zip_rejects_corrupted_truncated_archive() {
    let tmp = TempDirGuard::new("rudis-real-zip-corrupt");
    let staging_root = tmp.path().join("staging");
    let extract_dir = tmp.path().join("extracted");

    let valid_zip = build_stored_zip(&[("bin/rudis-desktop.bin", b"payload-to-truncate")]);
    // Truncate EOCD & central directory, but publish matching SHA-256 so extraction must reject it.
    let truncated_zip = valid_zip[..valid_zip.len() / 2].to_vec();
    let target_key = current_target_platform();
    let manifest = make_manifest(
        AppVersion::new(0, 2, 0),
        &target_key,
        sha256_hex(&truncated_zip),
        truncated_zip.len() as u64,
    );
    let server = Arc::new(LoopbackUpdateServer {
        manifest,
        artifact: ArtifactResponse::Bytes(truncated_zip),
        manifest_hits: AtomicUsize::new(0),
        healthz_hits: AtomicUsize::new(0),
    });
    let addr = spawn_http_server(Arc::clone(&server)).await;

    let installer = Arc::new(RealZipUpdateInstaller::new(
        staging_root,
        extract_dir.clone(),
    ));
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(format!("http://{addr}")),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: target_key,
            update_installer: Arc::clone(&installer) as Arc<dyn UpdateInstaller>,
            ..CoreRuntimeConfig::default()
        },
    )
    .expect("spawn CoreRuntime");

    wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;

    runtime.send_command(CoreCommand::StartUpdateDownload);
    let failed = wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Failed { .. })
    })
    .await;
    match failed.update {
        UpdateUiState::Failed { message, .. } => {
            assert!(
                message.contains("EOCD"),
                "expected truncated ZIP error mentioning EOCD, got: {message}"
            );
        }
        other => panic!("expected Failed on truncated ZIP, got {other:?}"),
    }

    assert_eq!(installer.prepare_calls(), 1);
    assert_eq!(installer.restart_notifications(), 0);
    assert!(installer.extracted_paths().is_empty());
    assert!(!extract_dir.join("bin").join("rudis-desktop.bin").exists());
}

#[tokio::test]
async fn updater_real_zip_rejects_path_traversal_entry() {
    let tmp = TempDirGuard::new("rudis-real-zip-traversal");
    let staging_root = tmp.path().join("staging");
    let extract_dir = tmp.path().join("extracted");

    let traversal_zip = build_stored_zip(&[("../evil.txt", b"escaped-payload")]);
    let target_key = current_target_platform();
    let manifest = make_manifest(
        AppVersion::new(0, 2, 0),
        &target_key,
        sha256_hex(&traversal_zip),
        traversal_zip.len() as u64,
    );
    let server = Arc::new(LoopbackUpdateServer {
        manifest,
        artifact: ArtifactResponse::Bytes(traversal_zip),
        manifest_hits: AtomicUsize::new(0),
        healthz_hits: AtomicUsize::new(0),
    });
    let addr = spawn_http_server(Arc::clone(&server)).await;

    let installer = Arc::new(RealZipUpdateInstaller::new(
        staging_root,
        extract_dir.clone(),
    ));
    let runtime = CoreRuntime::with_config(
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemorySecretStore::new()),
        Arc::new(MockMediaEngine::new()),
        Arc::new(NoopNotificationSink),
        Arc::new(CountingUiWaker::new()),
        CoreRuntimeConfig {
            ws_backoff: fast_backoff(),
            default_server_url: Some(format!("http://{addr}")),
            current_version: AppVersion::new(0, 1, 0),
            target_platform: target_key,
            update_installer: Arc::clone(&installer) as Arc<dyn UpdateInstaller>,
            ..CoreRuntimeConfig::default()
        },
    )
    .expect("spawn CoreRuntime");

    wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Available { .. })
    })
    .await;

    runtime.send_command(CoreCommand::StartUpdateDownload);
    let failed = wait_for(&runtime, Duration::from_secs(5), |s| {
        matches!(s.update, UpdateUiState::Failed { .. })
    })
    .await;
    match failed.update {
        UpdateUiState::Failed { message, .. } => {
            assert!(
                message.contains("traversal") || message.contains("disallowed"),
                "expected path traversal rejection message, got: {message}"
            );
        }
        other => panic!("expected Failed on path traversal ZIP, got {other:?}"),
    }

    assert_eq!(installer.prepare_calls(), 1);
    assert_eq!(installer.restart_notifications(), 0);
    assert!(installer.extracted_paths().is_empty());
    assert!(
        !tmp.path().join("evil.txt").exists(),
        "path traversal payload must never be written outside extract_dir"
    );
    assert!(!extract_dir.join("evil.txt").exists());
}
