//! Secure HTTPS update manifest fetcher and streaming SHA-256 artifact downloader.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::header::{ACCEPT, ACCEPT_ENCODING};
use reqwest::{StatusCode, redirect};
use rudis_proto::{
    MAX_ARTIFACT_BYTES, MAX_MANIFEST_BYTES, UpdateManifestDto, validate_artifact_filename,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use url::{Host, Url};
use uuid::Uuid;

use crate::traits::CoreUpdateError;

/// Maximum number of HTTP redirects followed by [`UpdateHttpClient`].
pub const MAX_UPDATE_REDIRECTS: usize = 5;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const ARTIFACT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(80);
const FALLBACK_ARTIFACT_FILENAME: &str = "update-artifact.bin";
const FALLBACK_INSTALLER_FILENAME: &str = "update-installer.exe";

/// Outcome of fetching `GET /api/v1/updates/manifest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestFetchOutcome {
    Manifest(UpdateManifestDto),
    NotConfigured,
    SkippedInsecureHttp,
    Failed(String),
}

/// Byte progress reported during streaming artifact download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

/// Parameters describing an update artifact download target and integrity expectations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArtifactDownloadSpec<'a> {
    pub server_url: &'a str,
    pub artifact_url: &'a str,
    pub expected_sha256: &'a str,
    pub expected_size_bytes: u64,
    pub staging_root: &'a Path,
}

/// Dedicated HTTP client for auto-update manifest fetches and artifact downloads.
///
/// Enforces a strict redirect policy (no HTTPS-to-HTTP downgrades, no userinfo,
/// max 5 hops, `http://` restricted strictly to loopback when the originating
/// server is also loopback `http://`), disables cookies and `Authorization`,
/// and bypasses system proxies for loopback requests.
#[derive(Clone)]
pub struct UpdateHttpClient {
    loopback_client: reqwest::Client,
    remote_client: reqwest::Client,
}

impl std::fmt::Debug for UpdateHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateHttpClient").finish_non_exhaustive()
    }
}

impl UpdateHttpClient {
    /// Creates a new [`UpdateHttpClient`] with separate loopback and remote clients.
    pub fn new() -> Result<Self, CoreUpdateError> {
        let loopback_client = reqwest::Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .no_proxy()
            .redirect(loopback_redirect_policy())
            .build()
            .map_err(|err| {
                CoreUpdateError::new(format!("failed to build loopback client: {err}"))
            })?;

        let remote_client = reqwest::Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .redirect(remote_redirect_policy())
            .build()
            .map_err(|err| CoreUpdateError::new(format!("failed to build remote client: {err}")))?;

        Ok(Self {
            loopback_client,
            remote_client,
        })
    }

    /// Builds a `reqwest::Client` bound to a specific originating `server_url`.
    pub fn build_client_for_server(server_url: &Url) -> Result<reqwest::Client, CoreUpdateError> {
        let origin = server_url.clone();
        let policy = redirect::Policy::custom(move |attempt| {
            let previous = attempt.previous();
            let hops_so_far = previous.len().saturating_sub(1);
            match validate_redirect_hop(&origin, previous.last(), attempt.url(), hops_so_far) {
                Ok(()) => attempt.follow(),
                Err(err) => attempt.error(err),
            }
        });

        let mut builder = reqwest::Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .redirect(policy);
        if is_loopback_host(server_url) {
            builder = builder.no_proxy();
        }

        builder.build().map_err(|err| {
            CoreUpdateError::new(format!("failed to build update HTTP client: {err}"))
        })
    }

    fn client_for_url(&self, url: &Url) -> &reqwest::Client {
        if is_loopback_host(url) {
            &self.loopback_client
        } else {
            &self.remote_client
        }
    }

    /// Fetches and validates `GET <server_url>/api/v1/updates/manifest`.
    pub async fn fetch_manifest(
        &self,
        server_url: &str,
        timeout: Duration,
    ) -> ManifestFetchOutcome {
        let base_url = match normalize_update_server_url(server_url) {
            Ok(url) => url,
            Err(err) => return ManifestFetchOutcome::Failed(err.to_string()),
        };

        if base_url.scheme() == "http" && !is_loopback_host(&base_url) {
            tracing::warn!(
                server_url = %base_url,
                "skipping update manifest check over non-loopback HTTP"
            );
            return ManifestFetchOutcome::SkippedInsecureHttp;
        }

        let manifest_url = match join_api_path(&base_url, &["api", "v1", "updates", "manifest"]) {
            Ok(url) => url,
            Err(err) => return ManifestFetchOutcome::Failed(err.to_string()),
        };

        let resp = match self
            .client_for_url(&manifest_url)
            .get(manifest_url)
            .header(ACCEPT, "application/json")
            .timeout(timeout)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => return ManifestFetchOutcome::Failed(err.to_string()),
        };

        match resp.status() {
            StatusCode::NOT_FOUND => ManifestFetchOutcome::NotConfigured,
            status if status.is_success() => read_and_validate_manifest(resp).await,
            status => ManifestFetchOutcome::Failed(format!(
                "manifest request returned HTTP {}",
                status.as_u16()
            )),
        }
    }

    /// Downloads an update artifact into `<staging_root>/run-<id>/<filename>`,
    /// verifying `Content-Length`, streaming size bounds, and SHA-256.
    pub async fn download_artifact(
        &self,
        spec: ArtifactDownloadSpec<'_>,
        cancel_rx: &mut watch::Receiver<bool>,
        mut on_progress: impl FnMut(DownloadProgress),
    ) -> Result<PathBuf, CoreUpdateError> {
        let ArtifactDownloadSpec {
            server_url,
            artifact_url,
            expected_sha256,
            expected_size_bytes,
            staging_root,
        } = spec;
        if expected_size_bytes == 0 || expected_size_bytes > MAX_ARTIFACT_BYTES {
            return Err(CoreUpdateError::new(format!(
                "invalid expected artifact size: {expected_size_bytes} bytes"
            )));
        }

        let expected_sha256_lower = expected_sha256.trim().to_ascii_lowercase();
        if !is_valid_sha256_hex(&expected_sha256_lower) {
            return Err(CoreUpdateError::new(
                "expected artifact SHA-256 must be 64 hex characters",
            ));
        }

        let base_url = normalize_update_server_url(server_url)?;
        if base_url.scheme() == "http" && !is_loopback_host(&base_url) {
            return Err(CoreUpdateError::new(
                "refusing to download update artifact over non-loopback HTTP",
            ));
        }

        let resolved_url = resolve_artifact_url(&base_url, artifact_url)?;
        validate_redirect_hop(&base_url, None, &resolved_url, 0)?;

        if *cancel_rx.borrow() {
            return Err(CoreUpdateError::new("download cancelled"));
        }

        let request = self
            .client_for_url(&resolved_url)
            .get(resolved_url.clone())
            .header(ACCEPT_ENCODING, "identity")
            .timeout(ARTIFACT_DOWNLOAD_TIMEOUT);

        let mut resp = tokio::select! {
            biased;
            () = wait_for_cancel(cancel_rx) => {
                return Err(CoreUpdateError::new("download cancelled"));
            }
            res = request.send() => {
                res.map_err(|err| CoreUpdateError::new(format!("artifact request failed: {err}")))?
            }
        };

        if !resp.status().is_success() {
            return Err(CoreUpdateError::new(format!(
                "artifact download returned HTTP {}",
                resp.status().as_u16()
            )));
        }

        if let Some(content_length) = resp.content_length()
            && content_length != expected_size_bytes
        {
            return Err(CoreUpdateError::new(format!(
                "artifact Content-Length mismatch: expected {expected_size_bytes}, got {content_length}"
            )));
        }

        let filename = extract_safe_filename(&resolved_url);
        let run_dir = staging_root.join(format!("run-{}", Uuid::new_v4().simple()));
        tokio::fs::create_dir_all(&run_dir).await.map_err(|err| {
            CoreUpdateError::new(format!("failed to create staging directory: {err}"))
        })?;

        let dest_path = run_dir.join(filename);
        let stream_result = stream_and_verify_artifact(
            &mut resp,
            &dest_path,
            &expected_sha256_lower,
            expected_size_bytes,
            cancel_rx,
            &mut on_progress,
        )
        .await;

        match stream_result {
            Ok(()) => Ok(dest_path),
            Err(err) => {
                let _ = tokio::fs::remove_dir_all(&run_dir).await;
                Err(err)
            }
        }
    }
}

/// Returns `true` if `url` points strictly to `localhost`, `127.0.0.1`, or `[::1]`.
#[must_use]
pub fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    }
}

/// Returns `true` when `http://` is permitted for `candidate` given originating `server_url`.
///
/// Plain `http://` is allowed strictly when both `server_url` and `candidate` are
/// loopback (`localhost`, `127.0.0.1`, `[::1]`) using `http://`.
#[must_use]
pub fn is_loopback_http_allowed(server_url: &Url, candidate: &Url) -> bool {
    server_url.scheme() == "http"
        && is_loopback_host(server_url)
        && candidate.scheme() == "http"
        && is_loopback_host(candidate)
}

/// Validates an initial artifact URL or a redirect hop against the update security policy.
pub fn validate_redirect_hop(
    server_url: &Url,
    previous: Option<&Url>,
    next: &Url,
    previous_count: usize,
) -> Result<(), CoreUpdateError> {
    if previous_count >= MAX_UPDATE_REDIRECTS {
        return Err(CoreUpdateError::new(format!(
            "redirect limit exceeded (max {MAX_UPDATE_REDIRECTS} hops)"
        )));
    }

    if !next.username().is_empty() || next.password().is_some() {
        return Err(CoreUpdateError::new("URL userinfo is forbidden"));
    }

    if next.host().is_none() {
        return Err(CoreUpdateError::new("URL must include a valid host"));
    }

    if previous.is_some_and(|prev| prev.scheme() == "https") && next.scheme() != "https" {
        return Err(CoreUpdateError::new(
            "HTTPS-to-HTTP redirect downgrade is forbidden",
        ));
    }

    match next.scheme() {
        "https" => Ok(()),
        "http" => {
            if is_loopback_http_allowed(server_url, next) {
                Ok(())
            } else {
                Err(CoreUpdateError::new(
                    "HTTP is only permitted when both server and target are loopback HTTP",
                ))
            }
        }
        other => Err(CoreUpdateError::new(format!(
            "unsupported URL scheme: {other}"
        ))),
    }
}

/// Parses and validates a base server URL for update operations.
pub(crate) fn normalize_update_server_url(raw: &str) -> Result<Url, CoreUpdateError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreUpdateError::new("server URL is empty"));
    }
    let url =
        Url::parse(trimmed).map_err(|err| CoreUpdateError::new(format!("invalid URL: {err}")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(CoreUpdateError::new(format!(
                "unsupported server URL scheme: {other}"
            )));
        }
    }
    if url.host().is_none() {
        return Err(CoreUpdateError::new("server URL is missing a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CoreUpdateError::new("server URL userinfo is forbidden"));
    }
    Ok(url)
}

fn loopback_redirect_policy() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        let hops_so_far = previous.len().saturating_sub(1);
        let Some(origin) = previous.first() else {
            return attempt.error(CoreUpdateError::new("missing redirect origin URL"));
        };
        match validate_redirect_hop(origin, previous.last(), attempt.url(), hops_so_far) {
            Ok(()) => attempt.follow(),
            Err(err) => attempt.error(err),
        }
    })
}

fn remote_redirect_policy() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        let hops_so_far = previous.len().saturating_sub(1);
        if hops_so_far >= MAX_UPDATE_REDIRECTS {
            return attempt.error(CoreUpdateError::new(format!(
                "redirect limit exceeded (max {MAX_UPDATE_REDIRECTS} hops)"
            )));
        }
        let next = attempt.url();
        if next.scheme() != "https" {
            return attempt.error(CoreUpdateError::new(
                "non-HTTPS redirect is forbidden for remote update servers",
            ));
        }
        if !next.username().is_empty() || next.password().is_some() {
            return attempt.error(CoreUpdateError::new("redirect URL userinfo is forbidden"));
        }
        if next.host().is_none() {
            return attempt.error(CoreUpdateError::new("redirect URL is missing a host"));
        }
        attempt.follow()
    })
}

fn join_api_path(base: &Url, segments: &[&str]) -> Result<Url, CoreUpdateError> {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut path_segments = url
            .path_segments_mut()
            .map_err(|()| CoreUpdateError::new("server URL cannot be a base"))?;
        path_segments.pop_if_empty();
        for seg in segments {
            path_segments.push(seg);
        }
    }
    Ok(url)
}

fn resolve_artifact_url(base_url: &Url, artifact_url: &str) -> Result<Url, CoreUpdateError> {
    let trimmed = artifact_url.trim();
    if trimmed.is_empty() {
        return Err(CoreUpdateError::new("artifact URL is empty"));
    }
    if trimmed.starts_with("//") {
        return Err(CoreUpdateError::new(
            "protocol-relative artifact URLs are forbidden",
        ));
    }
    if trimmed.starts_with('/') {
        base_url
            .join(trimmed)
            .map_err(|err| CoreUpdateError::new(format!("invalid relative artifact URL: {err}")))
    } else {
        Url::parse(trimmed)
            .map_err(|err| CoreUpdateError::new(format!("invalid absolute artifact URL: {err}")))
    }
}

async fn read_and_validate_manifest(mut resp: reqwest::Response) -> ManifestFetchOutcome {
    if let Some(content_length) = resp.content_length()
        && content_length > MAX_MANIFEST_BYTES as u64
    {
        return ManifestFetchOutcome::Failed(format!(
            "manifest Content-Length ({content_length} bytes) exceeds maximum ({MAX_MANIFEST_BYTES} bytes)"
        ));
    }

    let mut body = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
                    return ManifestFetchOutcome::Failed(format!(
                        "manifest body exceeds maximum size of {MAX_MANIFEST_BYTES} bytes"
                    ));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                return ManifestFetchOutcome::Failed(format!(
                    "failed reading manifest body: {err}"
                ));
            }
        }
    }

    let manifest = match serde_json::from_slice::<UpdateManifestDto>(&body) {
        Ok(manifest) => manifest,
        Err(err) => {
            return ManifestFetchOutcome::Failed(format!("invalid manifest JSON: {err}"));
        }
    };

    if let Err(err) = manifest.validate() {
        return ManifestFetchOutcome::Failed(format!("manifest validation failed: {err}"));
    }

    ManifestFetchOutcome::Manifest(manifest)
}

async fn stream_and_verify_artifact(
    resp: &mut reqwest::Response,
    dest_path: &Path,
    expected_sha256_lower: &str,
    expected_size_bytes: u64,
    cancel_rx: &mut watch::Receiver<bool>,
    on_progress: &mut impl FnMut(DownloadProgress),
) -> Result<(), CoreUpdateError> {
    let mut file = tokio::fs::File::create(dest_path).await.map_err(|err| {
        CoreUpdateError::new(format!("failed to create staged artifact file: {err}"))
    })?;

    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_progress_at: Option<Instant> = None;

    loop {
        let next_chunk = tokio::select! {
            biased;
            () = wait_for_cancel(cancel_rx) => {
                return Err(CoreUpdateError::new("download cancelled"));
            }
            chunk = resp.chunk() => {
                chunk.map_err(|err| CoreUpdateError::new(format!("artifact stream error: {err}")))?
            }
        };

        let Some(chunk) = next_chunk else {
            break;
        };

        let new_total = downloaded.saturating_add(chunk.len() as u64);
        if new_total > expected_size_bytes || new_total > MAX_ARTIFACT_BYTES {
            return Err(CoreUpdateError::new(format!(
                "artifact size exceeded expected {expected_size_bytes} bytes"
            )));
        }

        file.write_all(&chunk).await.map_err(|err| {
            CoreUpdateError::new(format!("failed writing staged artifact: {err}"))
        })?;
        hasher.update(&chunk);
        downloaded = new_total;

        let now = Instant::now();
        let should_report =
            last_progress_at.is_none_or(|prev| now.duration_since(prev) >= PROGRESS_THROTTLE);
        if should_report && downloaded < expected_size_bytes {
            last_progress_at = Some(now);
            on_progress(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes: expected_size_bytes,
            });
        }
    }

    file.flush()
        .await
        .map_err(|err| CoreUpdateError::new(format!("failed flushing staged artifact: {err}")))?;
    drop(file);

    if downloaded != expected_size_bytes {
        return Err(CoreUpdateError::new(format!(
            "artifact size mismatch: expected {expected_size_bytes} bytes, got {downloaded}"
        )));
    }

    let actual_sha256 = hex_lower(&hasher.finalize());
    if actual_sha256 != expected_sha256_lower {
        return Err(CoreUpdateError::new(format!(
            "artifact SHA-256 mismatch: expected {expected_sha256_lower}, got {actual_sha256}"
        )));
    }

    on_progress(DownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: expected_size_bytes,
    });

    Ok(())
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn extract_safe_filename(url: &Url) -> String {
    if let Some(mut segments) = url.path_segments()
        && let Some(last) = segments.rfind(|s| !s.is_empty())
        && validate_artifact_filename(last).is_ok()
    {
        return last.to_owned();
    }
    if url
        .path()
        .as_bytes()
        .last_chunk::<4>()
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".exe"))
    {
        return FALLBACK_INSTALLER_FILENAME.to_owned();
    }
    FALLBACK_ARTIFACT_FILENAME.to_owned()
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_safe_filename_preserves_exe_extension_on_fallback() {
        let valid = Url::parse("https://cdn.example.com/Rudis-0.2.0-setup.exe").unwrap();
        assert_eq!(extract_safe_filename(&valid), "Rudis-0.2.0-setup.exe");

        let encoded_space = Url::parse("https://cdn.example.com/Rudis%200.2.0-setup.exe").unwrap();
        assert_eq!(
            extract_safe_filename(&encoded_space),
            FALLBACK_INSTALLER_FILENAME
        );

        let plus_upper = Url::parse("https://cdn.example.com/Rudis+0.2.0-setup.EXE").unwrap();
        assert_eq!(
            extract_safe_filename(&plus_upper),
            FALLBACK_INSTALLER_FILENAME
        );

        let long_name = format!("https://cdn.example.com/{}-setup.exe", "a".repeat(130));
        let long_url = Url::parse(&long_name).unwrap();
        assert_eq!(
            extract_safe_filename(&long_url),
            FALLBACK_INSTALLER_FILENAME
        );

        let non_exe = Url::parse("https://cdn.example.com/Rudis%200.2.0.zip").unwrap();
        assert_eq!(extract_safe_filename(&non_exe), FALLBACK_ARTIFACT_FILENAME);

        let empty_path = Url::parse("https://cdn.example.com/").unwrap();
        assert_eq!(
            extract_safe_filename(&empty_path),
            FALLBACK_ARTIFACT_FILENAME
        );
    }
}
