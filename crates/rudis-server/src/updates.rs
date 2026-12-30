//! Auto-update manifest caching and artifact download endpoints.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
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
use tokio::sync::RwLock;
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::auth::{AppError, ClientIp, IpRateScope};

#[derive(Clone, Debug, PartialEq, Eq)]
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

/// In-memory cache of `manifest.json` keyed by file metadata (`mtime`, `len`, and `(dev, ino)` on Unix).
#[derive(Debug, Default)]
pub struct ManifestCache {
    inner: RwLock<Option<Arc<CachedManifest>>>,
}

impl ManifestCache {
    /// Creates an empty manifest cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    async fn clear(&self) {
        let mut guard = self.inner.write().await;
        *guard = None;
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

        // Fast-path stat check (symlink_metadata does not follow symlinks).
        let sym_meta = match tokio::fs::symlink_metadata(&manifest_path).await {
            Ok(meta) => meta,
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
                    "failed to stat update manifest"
                );
                return Err(AppError::new(
                    ErrorCode::UpdateManifestInvalid,
                    "update manifest is unreadable",
                ));
            }
        };

        if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
            self.clear().await;
            tracing::error!(
                path = %manifest_path.display(),
                "update manifest is not a regular file"
            );
            return Err(AppError::new(
                ErrorCode::UpdateManifestInvalid,
                "update manifest is invalid",
            ));
        }

        let stat_meta = match ManifestMeta::from_metadata(&sym_meta) {
            Ok(meta) => meta,
            Err(err) => {
                self.clear().await;
                tracing::error!(
                    error = %err,
                    path = %manifest_path.display(),
                    "failed to read update manifest metadata"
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
                && cached.meta == stat_meta
            {
                return Ok(Arc::clone(cached));
            }
        }

        // Slow-path: open with O_NOFOLLOW, verify via fstat, read, parse, and validate
        // strictly outside the write lock.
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

    let full_path = releases_dir.join(&filename);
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

    if !metadata.is_file() || metadata.len() != *expected_size_bytes {
        tracing::error!(
            path = %full_path.display(),
            is_file = metadata.is_file(),
            actual_size = metadata.len(),
            expected_size = *expected_size_bytes,
            "update artifact failed regular-file or size check"
        );
        return Err(AppError::new(
            ErrorCode::UpdateManifestInvalid,
            "update artifact does not match manifest metadata",
        ));
    }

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
        opts.custom_flags(libc::O_NOFOLLOW);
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
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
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
