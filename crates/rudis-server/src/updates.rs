//! Auto-update manifest caching and artifact download endpoints.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rudis_proto::{
    ErrorCode, LOCAL_ARTIFACT_PREFIX, MAX_MANIFEST_BYTES, UpdateManifestDto,
    validate_artifact_filename,
};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
#[cfg(test)]
use tokio::sync::Notify;
use tokio::sync::{RwLock, watch};
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::auth::{AppError, ClientIp, IpRateScope};

const MAX_CACHED_ARTIFACT_HASHES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ManifestMeta {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    file_id: (u64, u64),
}

impl ManifestMeta {
    fn from_metadata(meta: &std::fs::Metadata) -> std::io::Result<Self> {
        let modified = meta.modified()?;
        let len = meta.len();
        #[cfg(unix)]
        let file_id = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            modified,
            len,
            #[cfg(unix)]
            file_id,
        })
    }
}

#[derive(Clone, Debug)]
struct CachedManifest {
    meta: ManifestMeta,
    raw_bytes: Bytes,
    etag: String,
    manifest: UpdateManifestDto,
    allowed_artifacts: HashMap<String, (String, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ArtifactCacheKey {
    path: PathBuf,
    meta: ManifestMeta,
}

#[derive(Clone, Copy, Debug)]
enum HashFlightError {
    Io,
    TaskFailed,
}

impl HashFlightError {
    fn into_app_error(self) -> AppError {
        match self {
            Self::Io => AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update artifact is unreadable",
            ),
            Self::TaskFailed => AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update artifact integrity check failed",
            ),
        }
    }
}

type HashFlightResult = Result<String, HashFlightError>;
type HashFlightRx = watch::Receiver<Option<HashFlightResult>>;

#[derive(Debug, Default)]
struct ArtifactHashState {
    hashes: HashMap<ArtifactCacheKey, String>,
    in_flight: HashMap<ArtifactCacheKey, HashFlightRx>,
}

#[cfg(test)]
#[derive(Debug)]
struct HashPauseHook {
    started_tx: StdMutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release_rx: StdMutex<Option<std::sync::mpsc::Receiver<()>>>,
}

#[cfg(test)]
impl HashPauseHook {
    fn notify_started_and_wait(&self) {
        if let Some(tx) = lock_unpoisoned(&self.started_tx).take() {
            let _ = tx.send(());
        }
        if let Some(rx) = lock_unpoisoned(&self.release_rx).take() {
            let _ = rx.recv();
        }
    }
}

struct InFlightGuard {
    state: Arc<StdMutex<ArtifactHashState>>,
    key: Option<ArtifactCacheKey>,
}

impl InFlightGuard {
    fn disarm(&mut self) {
        self.key = None;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut guard = lock_unpoisoned(&self.state);
            guard.in_flight.remove(&key);
        }
    }
}

fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

async fn wait_for_hash_flight(mut rx: HashFlightRx) -> Result<String, AppError> {
    loop {
        if let Some(result) = rx.borrow_and_update().clone() {
            return result.map_err(HashFlightError::into_app_error);
        }
        if rx.changed().await.is_err() {
            if let Some(result) = rx.borrow().clone() {
                return result.map_err(HashFlightError::into_app_error);
            }
            return Err(HashFlightError::TaskFailed.into_app_error());
        }
    }
}

/// In-memory cache of `manifest.json` keyed by file metadata (`mtime`, `len`, and `(dev, ino)` on Unix),
/// plus a bounded cache of verified artifact SHA-256 digests keyed by `(path, metadata)` with
/// cancel-safe per-artifact single-flight deduplication so cold-cache requests hash each file once.
#[derive(Debug, Default)]
pub struct ManifestCache {
    inner: RwLock<Option<Arc<CachedManifest>>>,
    artifact_hashes: Arc<StdMutex<ArtifactHashState>>,
    #[cfg(test)]
    hash_compute_count: Arc<AtomicUsize>,
    #[cfg(test)]
    in_flight_joined: Arc<Notify>,
    #[cfg(test)]
    hash_pause_hook: StdMutex<Option<Arc<HashPauseHook>>>,
}

impl ManifestCache {
    /// Creates an empty manifest cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn set_test_hash_pause(
        &self,
        started_tx: tokio::sync::oneshot::Sender<()>,
        release_rx: std::sync::mpsc::Receiver<()>,
    ) {
        *lock_unpoisoned(&self.hash_pause_hook) = Some(Arc::new(HashPauseHook {
            started_tx: StdMutex::new(Some(started_tx)),
            release_rx: StdMutex::new(Some(release_rx)),
        }));
    }

    async fn clear(&self) {
        let mut guard = self.inner.write().await;
        *guard = None;
        let mut hash_guard = lock_unpoisoned(&self.artifact_hashes);
        hash_guard.hashes.clear();
    }

    async fn resolve_artifact_hash(
        &self,
        file: &File,
        full_path: &Path,
        cache_key: ArtifactCacheKey,
    ) -> Result<String, AppError> {
        enum FirstLookup {
            Cached(String),
            InFlight(HashFlightRx),
            Miss,
        }

        let first = {
            let state = lock_unpoisoned(&self.artifact_hashes);
            if let Some(sha) = state.hashes.get(&cache_key) {
                FirstLookup::Cached(sha.clone())
            } else if let Some(rx) = state.in_flight.get(&cache_key) {
                FirstLookup::InFlight(rx.clone())
            } else {
                FirstLookup::Miss
            }
        };

        match first {
            FirstLookup::Cached(sha) => return Ok(sha),
            FirstLookup::InFlight(rx) => {
                #[cfg(test)]
                self.in_flight_joined.notify_one();
                return wait_for_hash_flight(rx).await;
            }
            FirstLookup::Miss => {}
        }

        let hash_file = match file.try_clone().await {
            Ok(cloned) => cloned,
            Err(err) => {
                tracing::error!(
                    error = %err,
                    path = %full_path.display(),
                    "failed to clone update artifact file handle"
                );
                return Err(HashFlightError::Io.into_app_error());
            }
        };

        enum SecondLookup {
            Cached(String),
            Joined(HashFlightRx),
            Started(HashFlightRx),
        }

        let second = {
            let mut state = lock_unpoisoned(&self.artifact_hashes);
            if let Some(sha) = state.hashes.get(&cache_key) {
                SecondLookup::Cached(sha.clone())
            } else if let Some(existing_rx) = state.in_flight.get(&cache_key) {
                SecondLookup::Joined(existing_rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                state.in_flight.insert(cache_key.clone(), rx.clone());
                drop(state);

                let shared_state = Arc::clone(&self.artifact_hashes);
                let log_path = full_path.to_path_buf();
                #[cfg(test)]
                let hash_compute_count = Arc::clone(&self.hash_compute_count);
                #[cfg(test)]
                let pause_hook = lock_unpoisoned(&self.hash_pause_hook).take();

                // Run hashing and cache publication inside a detached background task so
                // cancelling the initiating HTTP request cannot orphan the blocking work or
                // force waiting requests to recompute SHA-256.
                tokio::spawn(async move {
                    let mut cleanup = InFlightGuard {
                        state: Arc::clone(&shared_state),
                        key: Some(cache_key.clone()),
                    };

                    #[cfg(test)]
                    hash_compute_count.fetch_add(1, Ordering::SeqCst);

                    let std_file = hash_file.into_std().await;
                    let hashed = tokio::task::spawn_blocking(move || {
                        #[cfg(test)]
                        if let Some(hook) = pause_hook {
                            hook.notify_started_and_wait();
                        }
                        compute_file_sha256_and_rewind(std_file)
                    })
                    .await;

                    let result = match hashed {
                        Ok(Ok((_rewound_std_file, computed_sha))) => Ok(computed_sha),
                        Ok(Err(err)) => {
                            tracing::error!(
                                error = %err,
                                path = %log_path.display(),
                                "failed to hash update artifact"
                            );
                            Err(HashFlightError::Io)
                        }
                        Err(err) => {
                            tracing::error!(
                                error = %err,
                                path = %log_path.display(),
                                "update artifact hash task failed"
                            );
                            Err(HashFlightError::TaskFailed)
                        }
                    };

                    {
                        let mut guard = lock_unpoisoned(&shared_state);
                        guard.in_flight.remove(&cache_key);
                        if let Ok(ref computed_sha) = result {
                            if guard.hashes.len() >= MAX_CACHED_ARTIFACT_HASHES {
                                guard.hashes.clear();
                            }
                            guard.hashes.insert(cache_key, computed_sha.clone());
                        }
                        cleanup.disarm();
                    }

                    tx.send_replace(Some(result));
                });

                SecondLookup::Started(rx)
            }
        };

        match second {
            SecondLookup::Cached(sha) => Ok(sha),
            SecondLookup::Joined(rx) => {
                #[cfg(test)]
                self.in_flight_joined.notify_one();
                wait_for_hash_flight(rx).await
            }
            SecondLookup::Started(rx) => wait_for_hash_flight(rx).await,
        }
    }

    async fn open_verified_artifact(
        &self,
        releases_dir: &Path,
        filename: &str,
        expected_sha256: &str,
        expected_size_bytes: u64,
    ) -> Result<File, AppError> {
        let full_path = releases_dir.join(filename);
        let file = match open_no_follow(&full_path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(AppError::new(
                    ErrorCode::NotFound,
                    "update artifact not found",
                ));
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    path = %full_path.display(),
                    "failed to open update artifact"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update artifact is invalid or unreadable",
                ));
            }
        };

        let metadata = match file.metadata().await {
            Ok(meta) => meta,
            Err(err) => {
                tracing::error!(
                    error = %err,
                    path = %full_path.display(),
                    "failed to fstat update artifact"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update artifact metadata is unreadable",
                ));
            }
        };

        if !metadata.is_file() || metadata.len() != expected_size_bytes {
            tracing::error!(
                path = %full_path.display(),
                is_file = metadata.is_file(),
                actual_size = metadata.len(),
                expected_size = expected_size_bytes,
                "update artifact failed regular-file or size check"
            );
            return Err(AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update artifact does not match manifest metadata",
            ));
        }

        let file_meta = match ManifestMeta::from_metadata(&metadata) {
            Ok(meta) => meta,
            Err(err) => {
                tracing::error!(
                    error = %err,
                    path = %full_path.display(),
                    "failed to extract fstat metadata for update artifact"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update artifact metadata is unreadable",
                ));
            }
        };

        let cache_key = ArtifactCacheKey {
            path: full_path.clone(),
            meta: file_meta,
        };
        let actual_sha256 = self
            .resolve_artifact_hash(&file, &full_path, cache_key)
            .await?;

        if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
            tracing::error!(
                path = %full_path.display(),
                expected_sha256 = %expected_sha256,
                actual_sha256 = %actual_sha256,
                "update artifact failed SHA-256 integrity check"
            );
            return Err(AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update artifact failed integrity check",
            ));
        }

        Ok(file)
    }

    async fn get_or_reload(
        &self,
        releases_dir: Option<&Path>,
    ) -> Result<Arc<CachedManifest>, AppError> {
        let Some(dir) = releases_dir else {
            self.clear().await;
            return Err(AppError::new(
                ErrorCode::UpdatesNotConfigured,
                "updates are not configured on this server",
            ));
        };

        let manifest_path = dir.join("manifest.json");

        // Open with O_NOFOLLOW | O_NONBLOCK and verify via fstat before checking the cache,
        // so permission revocation (e.g. chmod 000), symlink swaps, or non-regular files
        // always invalidate the cache instead of hitting a stale metadata entry.
        let file = match open_no_follow(&manifest_path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.clear().await;
                return Err(AppError::new(
                    ErrorCode::UpdatesNotConfigured,
                    "update manifest not found",
                ));
            }
            Err(err) => {
                self.clear().await;
                tracing::error!(
                    error = %err,
                    path = %manifest_path.display(),
                    "failed to open update manifest"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update manifest is unreadable",
                ));
            }
        };

        let fd_metadata = match file.metadata().await {
            Ok(meta) => meta,
            Err(err) => {
                self.clear().await;
                tracing::error!(
                    error = %err,
                    path = %manifest_path.display(),
                    "failed to fstat update manifest"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update manifest metadata is unreadable",
                ));
            }
        };

        if !fd_metadata.is_file() || fd_metadata.len() > MAX_MANIFEST_BYTES as u64 {
            self.clear().await;
            tracing::error!(
                path = %manifest_path.display(),
                len = fd_metadata.len(),
                is_file = fd_metadata.is_file(),
                "update manifest failed regular-file or size check"
            );
            return Err(AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update manifest is invalid or exceeds size limit",
            ));
        }

        let fd_meta = match ManifestMeta::from_metadata(&fd_metadata) {
            Ok(meta) => meta,
            Err(err) => {
                self.clear().await;
                tracing::error!(
                    error = %err,
                    path = %manifest_path.display(),
                    "failed to extract fstat metadata for update manifest"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update manifest metadata is unreadable",
                ));
            }
        };

        {
            let guard = self.inner.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.meta == fd_meta
            {
                return Ok(Arc::clone(cached));
            }
        }

        let mut raw = Vec::with_capacity(
            usize::try_from(fd_metadata.len())
                .unwrap_or(0)
                .min(MAX_MANIFEST_BYTES),
        );
        let mut limited = file.take((MAX_MANIFEST_BYTES + 1) as u64);
        if let Err(err) = limited.read_to_end(&mut raw).await {
            self.clear().await;
            tracing::error!(
                error = %err,
                path = %manifest_path.display(),
                "failed to read update manifest"
            );
            return Err(AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update manifest is unreadable",
            ));
        }

        if raw.len() > MAX_MANIFEST_BYTES {
            self.clear().await;
            tracing::error!(
                path = %manifest_path.display(),
                len = raw.len(),
                "update manifest exceeded maximum byte size during read"
            );
            return Err(AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update manifest exceeds size limit",
            ));
        }

        let manifest: UpdateManifestDto = match serde_json::from_slice(&raw) {
            Ok(dto) => dto,
            Err(err) => {
                self.clear().await;
                tracing::error!(
                    error = %err,
                    path = %manifest_path.display(),
                    "failed to parse update manifest JSON"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update manifest JSON is invalid",
                ));
            }
        };

        if let Err(err) = manifest.validate() {
            self.clear().await;
            tracing::error!(
                error = %err,
                path = %manifest_path.display(),
                "update manifest failed validation"
            );
            return Err(AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update manifest failed validation",
            ));
        }

        let allowed_artifacts = collect_local_artifacts(&manifest);
        let etag = sha256_hex(&raw);

        let cached = Arc::new(CachedManifest {
            meta: fd_meta,
            raw_bytes: Bytes::from(raw),
            etag,
            manifest,
            allowed_artifacts,
        });

        tracing::info!(
            version = %cached.manifest.version,
            etag = %cached.etag,
            local_artifacts = cached.allowed_artifacts.len(),
            "loaded update manifest"
        );

        let mut guard = self.inner.write().await;
        *guard = Some(Arc::clone(&cached));
        Ok(cached)
    }
}

/// Logs the startup status of `RUDIS_RELEASES_DIR` without failing server initialization.
pub fn log_releases_dir_status(releases_dir: Option<&Path>) {
    let Some(dir) = releases_dir else {
        tracing::info!("RUDIS_RELEASES_DIR is not set; auto-update endpoints disabled");
        return;
    };
    if !dir.is_dir() {
        tracing::warn!(
            path = %dir.display(),
            "RUDIS_RELEASES_DIR does not exist or is not a directory"
        );
        return;
    }
    let manifest_path = dir.join("manifest.json");
    if !manifest_path.exists() {
        tracing::warn!(
            path = %manifest_path.display(),
            "update manifest.json not found in RUDIS_RELEASES_DIR"
        );
    } else {
        tracing::info!(
            path = %dir.display(),
            "auto-update releases directory configured"
        );
    }
}

/// `GET /api/v1/updates/manifest` — returns the validated release manifest with `ETag`/`304`.
pub async fn get_manifest(
    State(state): State<AppState>,
    client_ip: ClientIp,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    state
        .rate_limiter
        .check_ip_scope(client_ip.0, IpRateScope::UpdateManifest)?;

    let cached = state
        .manifest_cache
        .get_or_reload(state.config.releases_dir.as_deref())
        .await?;

    let quoted_etag = format!("\"{}\"", cached.etag);

    if if_none_match_matches(&headers, &cached.etag) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        let resp_headers = resp.headers_mut();
        if let Ok(val) = HeaderValue::from_str(&quoted_etag) {
            resp_headers.insert(ETAG, val);
        }
        resp_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        return Ok(resp);
    }

    let mut resp = (StatusCode::OK, cached.raw_bytes.clone()).into_response();
    let resp_headers = resp.headers_mut();
    resp_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(val) = HeaderValue::from_str(&quoted_etag) {
        resp_headers.insert(ETAG, val);
    }
    resp_headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(resp)
}

/// `GET /api/v1/updates/artifacts/{filename}` — streams a whitelisted release artifact.
pub async fn download_artifact(
    State(state): State<AppState>,
    client_ip: ClientIp,
    AxumPath(filename): AxumPath<String>,
) -> Result<Response, AppError> {
    state
        .rate_limiter
        .check_ip_scope(client_ip.0, IpRateScope::UpdateArtifact)?;

    if let Err(err) = validate_artifact_filename(&filename) {
        return Err(AppError::new(ErrorCode::BadRequest, err.to_string()));
    }

    let cached = state
        .manifest_cache
        .get_or_reload(state.config.releases_dir.as_deref())
        .await?;

    let Some((expected_sha256, expected_size_bytes)) = cached.allowed_artifacts.get(&filename)
    else {
        return Err(AppError::new(
            ErrorCode::NotFound,
            "update artifact not found",
        ));
    };

    let Some(releases_dir) = state.config.releases_dir.as_deref() else {
        return Err(AppError::new(
            ErrorCode::UpdatesNotConfigured,
            "updates are not configured on this server",
        ));
    };

    let file = state
        .manifest_cache
        .open_verified_artifact(
            releases_dir,
            &filename,
            expected_sha256,
            *expected_size_bytes,
        )
        .await?;

    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);
    let mut resp = body.into_response();
    let headers = resp.headers_mut();

    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(val) = HeaderValue::from_str(&expected_size_bytes.to_string()) {
        headers.insert(CONTENT_LENGTH, val);
    }
    let quoted_etag = format!("\"{expected_sha256}\"");
    if let Ok(val) = HeaderValue::from_str(&quoted_etag) {
        headers.insert(ETAG, val);
    }
    let disp = format!("attachment; filename=\"{filename}\"");
    if let Ok(val) = HeaderValue::from_str(&disp) {
        headers.insert(CONTENT_DISPOSITION, val);
    }
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));

    Ok(resp)
}

fn collect_local_artifacts(manifest: &UpdateManifestDto) -> HashMap<String, (String, u64)> {
    let mut allowed = HashMap::new();
    for target in manifest.targets.values() {
        if let Some(filename) = target.url.strip_prefix(LOCAL_ARTIFACT_PREFIX) {
            allowed.insert(
                filename.to_owned(),
                (target.sha256.clone(), target.size_bytes),
            );
        }
        if let (Some(inst_url), Some(inst_sha), Some(inst_size)) = (
            target.installer_url.as_deref(),
            target.installer_sha256.as_deref(),
            target.installer_size_bytes,
        ) && let Some(filename) = inst_url.strip_prefix(LOCAL_ARTIFACT_PREFIX)
        {
            allowed.insert(filename.to_owned(), (inst_sha.to_owned(), inst_size));
        }
    }
    allowed
}

async fn open_no_follow(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        let mut opts = tokio::fs::OpenOptions::new();
        opts.read(true);
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        opts.open(path).await
    }
    #[cfg(not(unix))]
    {
        let sym_meta = tokio::fs::symlink_metadata(path).await?;
        if sym_meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        File::open(path).await
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    format_sha256_hex(&digest)
}

fn format_sha256_hex(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn compute_file_sha256_and_rewind(
    mut file: std::fs::File,
) -> std::io::Result<(std::fs::File, String)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    file.seek(SeekFrom::Start(0))?;
    Ok((file, format_sha256_hex(&digest)))
}

/// Evaluates `If-None-Match` against `current_etag` (unquoted) using RFC 9110 §13.1.2 weak comparison.
fn if_none_match_matches(headers: &HeaderMap, current_etag: &str) -> bool {
    for value in headers.get_all(IF_NONE_MATCH) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        if header_value_matches_etag(raw, current_etag) {
            return true;
        }
    }
    false
}

fn header_value_matches_etag(raw: &str, current_etag: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        if bytes[i] == b'*' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j == bytes.len() || bytes[j] == b',' {
                return true;
            }
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }

        // Optional case-sensitive weak indicator `W/`.
        if i + 2 <= bytes.len() && bytes[i] == b'W' && bytes[i + 1] == b'/' {
            i += 2;
        }

        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'"' {
                let candidate = &raw[start..i];
                i += 1;
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if (j == bytes.len() || bytes[j] == b',') && candidate == current_etag {
                    return true;
                }
                i = j;
                continue;
            }
        }

        while i < bytes.len() && bytes[i] != b',' {
            i += 1;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn atomic_replace(dir: &Path, filename: &str, bytes: &[u8]) {
        let tmp = dir.join(format!(".tmp-{filename}-{}", Uuid::new_v4()));
        std::fs::write(&tmp, bytes).expect("write temp artifact");
        std::fs::rename(&tmp, dir.join(filename)).expect("rename artifact into place");
    }

    #[tokio::test]
    async fn artifact_integrity_rejects_same_length_mismatch_and_accepts_matching_payload() {
        let dir =
            std::env::temp_dir().join(format!("rudis-updates-sha256-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp releases dir");
        let _guard = TempDirGuard(dir.clone());

        let filename = "rudis-test.zip";
        let payload_a = b"rudis-update-payload-AAAA-123456";
        let payload_b = b"rudis-update-payload-BBBB-123456";
        assert_eq!(payload_a.len(), payload_b.len());

        let sha_a = sha256_hex(payload_a);
        let manifest_json = format!(
            r#"{{
                "schema_version": 1,
                "version": "1.2.3",
                "targets": {{
                    "linux-x86_64": {{
                        "url": "/api/v1/updates/artifacts/{filename}",
                        "sha256": "{sha_a}",
                        "size_bytes": {}
                    }}
                }}
            }}"#,
            payload_a.len()
        );
        std::fs::write(dir.join("manifest.json"), manifest_json).expect("write manifest.json");

        let cache = ManifestCache::new();
        let cached = cache
            .get_or_reload(Some(&dir))
            .await
            .expect("manifest must load and validate");
        let (expected_sha, expected_size) = cached
            .allowed_artifacts
            .get(filename)
            .expect("artifact in manifest");
        assert_eq!(expected_sha, &sha_a);
        assert_eq!(*expected_size, payload_a.len() as u64);

        // File B has identical size to A but wrong SHA-256 -> must fail with 503 integrity error.
        atomic_replace(&dir, filename, payload_b);
        let err = cache
            .open_verified_artifact(&dir, filename, expected_sha, *expected_size)
            .await
            .expect_err("corrupted same-length artifact must be rejected");
        assert_eq!(err.0.code, ErrorCode::UpdateManifestInvalid);
        assert_eq!(err.0.code.http_status(), 503);

        // Replace with valid file A -> must succeed and return rewound file with full payload A.
        atomic_replace(&dir, filename, payload_a);
        #[cfg(windows)]
        {
            // NTFS mtime granularity (~15.6ms) can collide on back-to-back same-size writes
            // within the same tick, and Windows lacks Unix (dev, ino) in ArtifactCacheKey.
            std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join(filename))
                .expect("open replaced artifact for mtime bump")
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1))
                .expect("bump mtime on Windows NTFS");
        }
        let mut file = cache
            .open_verified_artifact(&dir, filename, expected_sha, *expected_size)
            .await
            .expect("valid artifact must pass integrity check");
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back)
            .await
            .expect("read verified artifact");
        assert_eq!(read_back.as_slice(), payload_a);

        // Second open hits the metadata-keyed digest cache and still streams full payload A.
        let mut cached_file = cache
            .open_verified_artifact(&dir, filename, expected_sha, *expected_size)
            .await
            .expect("cached artifact must pass integrity check");
        let mut cached_read = Vec::new();
        cached_file
            .read_to_end(&mut cached_read)
            .await
            .expect("read cached verified artifact");
        assert_eq!(cached_read.as_slice(), payload_a);

        // Replacing A with B invalidates the cache entry and fails integrity check again.
        atomic_replace(&dir, filename, payload_b);
        #[cfg(windows)]
        {
            // NTFS mtime granularity (~15.6ms) can collide on back-to-back same-size writes
            // within the same tick, and Windows lacks Unix (dev, ino) in ArtifactCacheKey.
            std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join(filename))
                .expect("open swapped artifact for mtime bump")
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
                .expect("bump mtime on Windows NTFS");
        }
        let err_after_swap = cache
            .open_verified_artifact(&dir, filename, expected_sha, *expected_size)
            .await
            .expect_err("swapped corrupted artifact must invalidate cache and be rejected");
        assert_eq!(err_after_swap.0.code, ErrorCode::UpdateManifestInvalid);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cold_artifact_parallel_requests_hash_once_via_single_flight() {
        let dir = std::env::temp_dir().join(format!(
            "rudis-updates-singleflight-test-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp releases dir");
        let _guard = TempDirGuard(dir.clone());

        let filename = "rudis-large.zip";
        let payload = vec![0x5Au8; 2 * 1024 * 1024];
        let expected_sha = sha256_hex(&payload);
        let expected_size = payload.len() as u64;
        atomic_replace(&dir, filename, &payload);

        let cache = Arc::new(ManifestCache::new());
        let concurrency = 16usize;
        let barrier = Arc::new(tokio::sync::Barrier::new(concurrency));
        let mut handles = Vec::with_capacity(concurrency);

        for _ in 0..concurrency {
            let cache = Arc::clone(&cache);
            let dir = dir.clone();
            let expected_sha = expected_sha.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let mut file = cache
                    .open_verified_artifact(&dir, filename, &expected_sha, expected_size)
                    .await
                    .expect("parallel open_verified_artifact must succeed");
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .await
                    .expect("read verified artifact");
                bytes.len()
            }));
        }

        for handle in handles {
            let len = handle.await.expect("join worker");
            assert_eq!(len, payload.len());
        }

        assert_eq!(
            cache.hash_compute_count.load(Ordering::SeqCst),
            1,
            "cold artifact must be hashed exactly once across parallel requests"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelled_first_request_completes_single_flight_for_waiting_request() {
        let dir = std::env::temp_dir().join(format!(
            "rudis-updates-singleflight-cancel-test-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp releases dir");
        let _guard = TempDirGuard(dir.clone());

        let filename = "rudis-cancel.zip";
        let payload = vec![0xA5u8; 512 * 1024];
        let expected_sha = sha256_hex(&payload);
        let expected_size = payload.len() as u64;
        atomic_replace(&dir, filename, &payload);

        let cache = Arc::new(ManifestCache::new());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        cache.set_test_hash_pause(started_tx, release_rx);

        let req1 = tokio::spawn({
            let cache = Arc::clone(&cache);
            let dir = dir.clone();
            let expected_sha = expected_sha.clone();
            async move {
                cache
                    .open_verified_artifact(&dir, filename, &expected_sha, expected_size)
                    .await
            }
        });

        started_rx
            .await
            .expect("first request must start cold hash computation");

        let req2 = tokio::spawn({
            let cache = Arc::clone(&cache);
            let dir = dir.clone();
            let expected_sha = expected_sha.clone();
            async move {
                let mut file = cache
                    .open_verified_artifact(&dir, filename, &expected_sha, expected_size)
                    .await
                    .expect("waiting request must succeed after first request cancels");
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .await
                    .expect("read verified artifact");
                bytes
            }
        });

        cache.in_flight_joined.notified().await;

        // Cancel the initiating request while hashing is still in progress.
        req1.abort();
        let join_err = req1
            .await
            .expect_err("first request must finish as cancelled");
        assert!(join_err.is_cancelled());

        // Allow the single background hash computation to complete.
        release_tx
            .send(())
            .expect("release paused hash computation");

        let bytes = req2.await.expect("join second request");
        assert_eq!(bytes, payload);
        assert_eq!(
            cache.hash_compute_count.load(Ordering::SeqCst),
            1,
            "cancelled first request must not trigger a second SHA-256 computation"
        );

        // Subsequent request must hit the populated digest cache without recomputing.
        let mut req3_file = cache
            .open_verified_artifact(&dir, filename, &expected_sha, expected_size)
            .await
            .expect("cached request must succeed");
        let mut req3_bytes = Vec::new();
        req3_file
            .read_to_end(&mut req3_bytes)
            .await
            .expect("read cached artifact");
        assert_eq!(req3_bytes, payload);
        assert_eq!(cache.hash_compute_count.load(Ordering::SeqCst), 1);
    }
}
