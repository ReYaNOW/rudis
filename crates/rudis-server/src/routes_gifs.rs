//! Klipy GIF catalog proxy, SSRF-hardened media proxy, PostgreSQL favorite GIFs,
//! and GIF import into chat attachments.

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use reqwest::Url;
use rudis_media::validate_gif_and_thumbhash;
use rudis_proto::{
    AddFavoriteGifRequest, AttachmentDto, AttachmentKind, ErrorCode, FavoriteGifDto, GifItemDto,
    GifSearchResponse, ImportGifRequest, MAX_IMAGE_UPLOAD_BYTES, sanitize_filename,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{ApiJson, AppError, AuthUser, UserRateScope};
use crate::config::ConfigError;
use crate::routes_attachments::{
    MAX_GIF_UPLOAD_DIM, MAX_GIF_UPLOAD_PIXELS, TempFileGuard, map_media_error,
    storage_relative_path,
};
use crate::routes_chats::require_active_member;

const KLIPY_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const TRENDING_CACHE_TTL: Duration = Duration::from_secs(300);
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(120);
const MAX_SEARCH_CACHE_ENTRIES: usize = 256;
const MAX_PROXY_CACHE_ENTRIES: usize = 64;
const MAX_PROXY_CACHE_ITEM_BYTES: usize = 2 * 1024 * 1024;
const MAX_PROXY_DOWNLOAD_BYTES: usize = 10 * 1024 * 1024;
const MAX_KLIPY_CATALOG_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_FAVORITE_GIFS_PER_USER: i64 = 200;
const MAX_GIF_KEY_LEN: usize = 128;
const MAX_TITLE_LEN: usize = 256;
const MAX_GIF_URL_BYTES: usize = 2048;
const MAX_GIF_SEARCH_QUERY_CHARS: usize = 128;
const DEFAULT_PER_PAGE: u32 = 24;
const MAX_PER_PAGE: u32 = 50;

#[derive(Clone)]
struct CachedSearch {
    response: GifSearchResponse,
    expires_at: Instant,
}

#[derive(Clone)]
struct CachedProxyBytes {
    bytes: Vec<u8>,
    content_type: String,
    inserted_at: Instant,
}

/// Shared HTTP client and bounded in-memory caches for Klipy catalog and media proxy.
pub struct GifState {
    http: reqwest::Client,
    search_cache: RwLock<HashMap<String, CachedSearch>>,
    proxy_cache: RwLock<HashMap<String, CachedProxyBytes>>,
}

impl GifState {
    /// Builds a `GifState` with a redirect-disabled `reqwest::Client` (SSRF protection).
    pub fn new() -> Result<Self, ConfigError> {
        let http = reqwest::Client::builder()
            .user_agent("rudis-server/1.0")
            .timeout(KLIPY_HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| ConfigError::InvalidEnv {
                name: "KLIPY_HTTP_CLIENT",
                detail: err.to_string(),
            })?;

        Ok(Self {
            http,
            search_cache: RwLock::new(HashMap::new()),
            proxy_cache: RwLock::new(HashMap::new()),
        })
    }

    fn get_cached_search(&self, key: &str) -> Option<GifSearchResponse> {
        let now = Instant::now();
        let guard = self.search_cache.read().ok()?;
        let entry = guard.get(key)?;
        if entry.expires_at > now {
            Some(entry.response.clone())
        } else {
            None
        }
    }

    fn put_cached_search(&self, key: String, response: GifSearchResponse, ttl: Duration) {
        let now = Instant::now();
        let Ok(mut guard) = self.search_cache.write() else {
            return;
        };
        if guard.len() >= MAX_SEARCH_CACHE_ENTRIES && !guard.contains_key(&key) {
            guard.retain(|_, v| v.expires_at > now);
            if guard.len() >= MAX_SEARCH_CACHE_ENTRIES
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            key,
            CachedSearch {
                response,
                expires_at: now + ttl,
            },
        );
    }

    fn get_cached_proxy(&self, url: &str) -> Option<(Vec<u8>, String)> {
        let guard = self.proxy_cache.read().ok()?;
        let entry = guard.get(url)?;
        Some((entry.bytes.clone(), entry.content_type.clone()))
    }

    fn put_cached_proxy(&self, url: String, bytes: Vec<u8>, content_type: String) {
        if bytes.len() > MAX_PROXY_CACHE_ITEM_BYTES {
            return;
        }
        let Ok(mut guard) = self.proxy_cache.write() else {
            return;
        };
        if guard.len() >= MAX_PROXY_CACHE_ENTRIES
            && !guard.contains_key(&url)
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.inserted_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(
            url,
            CachedProxyBytes {
                bytes,
                content_type,
                inserted_at: Instant::now(),
            },
        );
    }
}

/// Query parameters for `GET /api/v1/gifs/trending`.
#[derive(Debug, Deserialize)]
pub struct TrendingGifsQuery {
    pub page: Option<u32>,
    pub per_page: Option<u32>,
    pub locale: Option<String>,
}

/// Query parameters for `GET /api/v1/gifs/search`.
#[derive(Debug, Deserialize)]
pub struct SearchGifsQuery {
    pub q: Option<String>,
    pub page: Option<u32>,
    pub per_page: Option<u32>,
    pub locale: Option<String>,
}

/// Query parameters for `GET /api/v1/gifs/proxy`.
#[derive(Debug, Deserialize)]
pub struct ProxyGifQuery {
    pub url: String,
}

/// Validates a GIF media URL against scheme, credentials, and host allowlist (SSRF protection).
pub fn validate_klipy_url(
    raw: &str,
    allowed_hosts: &[String],
    allow_insecure_http: bool,
) -> Result<Url, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::new(ErrorCode::BadRequest, "gif url is empty"));
    }
    if trimmed.len() > MAX_GIF_URL_BYTES {
        return Err(AppError::new(ErrorCode::BadRequest, "gif url is too long"));
    }

    let url =
        Url::parse(trimmed).map_err(|_| AppError::new(ErrorCode::BadRequest, "invalid gif url"))?;

    let scheme_ok = match url.scheme() {
        "https" => true,
        "http" => allow_insecure_http,
        _ => false,
    };
    if !scheme_ok {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "gif url scheme is not allowed",
        ));
    }

    if !allow_insecure_http && url.port().is_some_and(|p| p != 443) {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "gif url port is not allowed",
        ));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "gif url must not contain credentials",
        ));
    }

    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "gif url is missing a host",
        ));
    };

    let host_lower = host.to_ascii_lowercase();
    let host_allowed = allowed_hosts.iter().any(|allowed| {
        let allowed_lower = allowed.trim().to_ascii_lowercase();
        if allowed_lower.is_empty() {
            return false;
        }
        host_lower == allowed_lower || host_lower.ends_with(&format!(".{allowed_lower}"))
    });

    if !host_allowed {
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "gif url host is not in allowlist",
        ));
    }

    Ok(url)
}

fn fallback_gif_id_from_url(gif_url: &str) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(gif_url.as_bytes());
    let mut out = String::with_capacity(4 + 32);
    out.push_str("url_");
    for byte in &digest[..16] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn validate_gif_key(raw: &str) -> Result<String, AppError> {
    let key = raw.trim();
    if key.is_empty() || key.len() > MAX_GIF_KEY_LEN {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "gif_key must be between 1 and 128 ASCII characters",
        ));
    }
    if key == "." || key == ".." {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "gif_key must not be '.' or '..'",
        ));
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
    {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "gif_key contains disallowed characters",
        ));
    }
    Ok(key.to_owned())
}

fn is_allowed_proxy_mime(content_type: &str) -> bool {
    matches!(
        content_type,
        "image/gif" | "image/webp" | "image/png" | "image/jpeg"
    )
}

fn value_as_u32(val: Option<&serde_json::Value>) -> u32 {
    let Some(v) = val else {
        return 0;
    };
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).unwrap_or(0);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<u32>().unwrap_or(0);
    }
    0
}

fn extract_preset_gif(file: &serde_json::Value, preset: &str) -> Option<(String, u32, u32)> {
    let gif = file.get(preset)?.get("gif")?;
    let url = gif.get("url")?.as_str()?.trim();
    if url.is_empty() {
        return None;
    }
    let width = value_as_u32(gif.get("width"));
    let height = value_as_u32(gif.get("height"));
    Some((url.to_owned(), width, height))
}

/// Parses both Klipy v1 response shapes:
/// 1. Nested presets: `item.file.{sm,md,hd,xs}.gif.{url,width,height}`
/// 2. Flat format: `item.file.gif` (URL string) + `item.file_meta.gif.{width,height}`
///
/// Skips ad or non-GIF entries without a valid `gif_url`.
#[must_use]
pub fn parse_klipy_gif_response(value: &serde_json::Value, page: u32) -> GifSearchResponse {
    let data_obj = value.get("data");
    let raw_items = data_obj
        .and_then(|d| d.get("data"))
        .and_then(serde_json::Value::as_array)
        .or_else(|| data_obj.and_then(serde_json::Value::as_array))
        .or_else(|| value.get("items").and_then(serde_json::Value::as_array));

    let has_next = data_obj
        .and_then(|d| d.get("has_next"))
        .and_then(serde_json::Value::as_bool)
        .or_else(|| value.get("has_next").and_then(serde_json::Value::as_bool))
        .unwrap_or(false);

    let current_page = data_obj
        .and_then(|d| d.get("current_page"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&p| p > 0)
        .unwrap_or_else(|| page.max(1));

    let next_page = if has_next {
        current_page.saturating_add(1)
    } else {
        current_page
    };

    let mut items = Vec::new();
    if let Some(arr) = raw_items {
        for item in arr {
            if item
                .get("type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("ad"))
            {
                continue;
            }

            let Some(file) = item.get("file") else {
                continue;
            };

            let nested_gif = ["md", "hd", "sm", "xs"]
                .iter()
                .find_map(|preset| extract_preset_gif(file, preset));
            let nested_preview = ["sm", "xs", "md", "hd"]
                .iter()
                .find_map(|preset| extract_preset_gif(file, preset));

            let (gif_url, preview_url, width, height) = if let Some((g_url, g_w, g_h)) = nested_gif
            {
                let p_url = nested_preview
                    .map(|(u, _, _)| u)
                    .unwrap_or_else(|| g_url.clone());
                (g_url, p_url, g_w, g_h)
            } else if let Some(flat_url) = file
                .get("gif")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let meta = item.get("file_meta").and_then(|m| m.get("gif"));
                let width = value_as_u32(meta.and_then(|m| m.get("width")));
                let height = value_as_u32(meta.and_then(|m| m.get("height")));
                let preview_url = file
                    .get("gif_preview")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(flat_url)
                    .to_owned();
                (flat_url.to_owned(), preview_url, width, height)
            } else {
                continue;
            };

            let id = item
                .get("id")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    item.get("slug")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| fallback_gif_id_from_url(&gif_url));

            let title = item
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();

            items.push(GifItemDto {
                id,
                title,
                gif_url,
                preview_url,
                width,
                height,
            });
        }
    }

    GifSearchResponse {
        configured: true,
        items,
        has_next,
        next_page,
    }
}

fn normalize_page(page: Option<u32>) -> u32 {
    page.unwrap_or(1).clamp(1, 100)
}

fn normalize_per_page(per_page: Option<u32>) -> u32 {
    per_page.unwrap_or(DEFAULT_PER_PAGE).clamp(1, MAX_PER_PAGE)
}

fn normalize_locale(locale: Option<String>) -> String {
    let raw = locale.unwrap_or_else(|| "ru_RU".to_owned());
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        "ru_RU".to_owned()
    } else {
        trimmed.to_owned()
    }
}

struct KlipyCatalogParams<'a> {
    endpoint: &'a str,
    query: Option<&'a str>,
    page: u32,
    per_page: u32,
    locale: &'a str,
    cache_key: String,
    ttl: Duration,
}

async fn fetch_klipy_catalog(
    state: &AppState,
    user_id: Uuid,
    params: KlipyCatalogParams<'_>,
) -> Result<GifSearchResponse, AppError> {
    let Some(api_key) = state.config.klipy_api_key.as_deref() else {
        return Ok(GifSearchResponse {
            configured: false,
            items: Vec::new(),
            has_next: false,
            next_page: 1,
        });
    };

    if let Some(cached) = state.gifs.get_cached_search(&params.cache_key) {
        return Ok(cached);
    }

    let base = state.config.klipy_base_url.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}/api/v1/{api_key}/gifs/{}", params.endpoint))
        .map_err(|err| {
            tracing::error!(error = %err, "invalid klipy base url");
            AppError::new(ErrorCode::InternalError, "invalid klipy configuration")
        })?;

    {
        let mut pairs = url.query_pairs_mut();
        if let Some(q) = params.query {
            pairs.append_pair("q", q);
        }
        pairs.append_pair("page", &params.page.to_string());
        pairs.append_pair("per_page", &params.per_page.to_string());
        pairs.append_pair("locale", params.locale);
        pairs.append_pair("customer_id", &user_id.to_string());
    }

    let mut resp = state.gifs.http.get(url).send().await.map_err(|err| {
        tracing::warn!(
            error = %err.without_url(),
            endpoint = params.endpoint,
            "klipy upstream request failed"
        );
        AppError::new(ErrorCode::ServiceUnavailable, "gif service unavailable")
    })?;

    if !resp.status().is_success() {
        tracing::warn!(status = %resp.status(), endpoint = params.endpoint, "klipy upstream returned non-2xx");
        return Err(AppError::new(
            ErrorCode::ServiceUnavailable,
            "gif service returned an error",
        ));
    }

    if let Some(cl) = resp.content_length()
        && cl > MAX_KLIPY_CATALOG_JSON_BYTES as u64
    {
        tracing::warn!(
            content_length = cl,
            endpoint = params.endpoint,
            "klipy upstream payload exceeded 2 MiB limit"
        );
        return Err(AppError::new(
            ErrorCode::ServiceUnavailable,
            "gif service returned oversized payload",
        ));
    }

    let mut body_bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        tracing::warn!(
            error = %err.without_url(),
            endpoint = params.endpoint,
            "klipy upstream stream failed"
        );
        AppError::new(
            ErrorCode::ServiceUnavailable,
            "gif service returned invalid payload",
        )
    })? {
        if body_bytes.len().saturating_add(chunk.len()) > MAX_KLIPY_CATALOG_JSON_BYTES {
            tracing::warn!(
                endpoint = params.endpoint,
                "klipy upstream response exceeded 2 MiB limit"
            );
            return Err(AppError::new(
                ErrorCode::ServiceUnavailable,
                "gif service returned oversized payload",
            ));
        }
        body_bytes.extend_from_slice(&chunk);
    }

    let payload: serde_json::Value = serde_json::from_slice(&body_bytes).map_err(|err| {
        tracing::warn!(error = %err, endpoint = params.endpoint, "klipy upstream returned invalid json");
        AppError::new(
            ErrorCode::ServiceUnavailable,
            "gif service returned invalid payload",
        )
    })?;

    let parsed = parse_klipy_gif_response(&payload, params.page);
    state
        .gifs
        .put_cached_search(params.cache_key, parsed.clone(), params.ttl);
    Ok(parsed)
}

/// `GET /api/v1/gifs/trending?page=1&per_page=24&locale=ru_RU`
pub async fn trending_gifs(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<TrendingGifsQuery>,
) -> Result<Json<GifSearchResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::GifCatalog)?;

    let page = normalize_page(query.page);
    let per_page = normalize_per_page(query.per_page);
    let locale = normalize_locale(query.locale);
    let cache_key = format!("trending:{page}:{per_page}:{locale}");

    let resp = fetch_klipy_catalog(
        &state,
        auth.user_id,
        KlipyCatalogParams {
            endpoint: "trending",
            query: None,
            page,
            per_page,
            locale: &locale,
            cache_key,
            ttl: TRENDING_CACHE_TTL,
        },
    )
    .await?;

    Ok(Json(resp))
}

/// `GET /api/v1/gifs/search?q=...&page=1&per_page=24&locale=ru_RU`
pub async fn search_gifs(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<SearchGifsQuery>,
) -> Result<Json<GifSearchResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::GifCatalog)?;

    let page = normalize_page(query.page);
    let per_page = normalize_per_page(query.per_page);
    let locale = normalize_locale(query.locale);
    let q_trimmed = query.q.as_deref().unwrap_or("").trim();

    if q_trimmed.chars().count() > MAX_GIF_SEARCH_QUERY_CHARS {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "search query must be at most 128 characters",
        ));
    }

    if q_trimmed.is_empty() {
        let cache_key = format!("trending:{page}:{per_page}:{locale}");
        let resp = fetch_klipy_catalog(
            &state,
            auth.user_id,
            KlipyCatalogParams {
                endpoint: "trending",
                query: None,
                page,
                per_page,
                locale: &locale,
                cache_key,
                ttl: TRENDING_CACHE_TTL,
            },
        )
        .await?;
        return Ok(Json(resp));
    }

    let cache_key = format!("search:{q_trimmed}:{page}:{per_page}:{locale}");
    let resp = fetch_klipy_catalog(
        &state,
        auth.user_id,
        KlipyCatalogParams {
            endpoint: "search",
            query: Some(q_trimmed),
            page,
            per_page,
            locale: &locale,
            cache_key,
            ttl: SEARCH_CACHE_TTL,
        },
    )
    .await?;

    Ok(Json(resp))
}

fn build_proxy_response(bytes: Vec<u8>, content_type: &str) -> Response {
    let len = bytes.len();
    let mut resp = Body::from(bytes).into_response();
    let headers = resp.headers_mut();
    if let Ok(val) = HeaderValue::from_str(content_type) {
        headers.insert(CONTENT_TYPE, val);
    } else {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/gif"));
    }
    if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(CONTENT_LENGTH, val);
    }
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp
}

/// `GET /api/v1/gifs/proxy?url=...`
pub async fn proxy_gif(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<ProxyGifQuery>,
) -> Result<Response, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::GifProxy)?;

    let validated = validate_klipy_url(
        &query.url,
        &state.config.klipy_allowed_hosts,
        state.config.klipy_allow_insecure_http,
    )?;
    let cache_key = validated.as_str().to_owned();

    if let Some((bytes, content_type)) = state.gifs.get_cached_proxy(&cache_key) {
        return Ok(build_proxy_response(bytes, &content_type));
    }

    let mut resp = state.gifs.http.get(validated).send().await.map_err(|err| {
        tracing::warn!(error = %err, "gif proxy upstream request failed");
        AppError::new(ErrorCode::ServiceUnavailable, "failed to fetch gif media")
    })?;

    if !resp.status().is_success() {
        return Err(AppError::new(
            ErrorCode::ServiceUnavailable,
            "gif media upstream returned an error",
        ));
    }

    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();

    if !is_allowed_proxy_mime(&content_type) {
        return Err(AppError::new(
            ErrorCode::AttachmentInvalid,
            "upstream response is not an allowed image type",
        ));
    }

    if let Some(cl) = resp.content_length()
        && cl > MAX_PROXY_DOWNLOAD_BYTES as u64
    {
        return Err(AppError::new(
            ErrorCode::PayloadTooLarge,
            "gif media exceeds 10 MiB proxy limit",
        ));
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        tracing::warn!(error = %err, "gif proxy stream failed");
        AppError::new(ErrorCode::ServiceUnavailable, "failed to read gif stream")
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_PROXY_DOWNLOAD_BYTES {
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "gif media exceeds 10 MiB proxy limit",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }

    if bytes.is_empty() {
        return Err(AppError::new(
            ErrorCode::AttachmentInvalid,
            "empty gif payload from upstream",
        ));
    }

    state
        .gifs
        .put_cached_proxy(cache_key, bytes.clone(), content_type.clone());

    Ok(build_proxy_response(bytes, &content_type))
}

/// `GET /api/v1/gifs/favorites`
pub async fn list_favorite_gifs(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<FavoriteGifDto>>, AppError> {
    let rows = sqlx::query(
        "SELECT gif_key, title, attachment_id, gif_url, preview_url, width, height, created_at \
         FROM user_favorite_gifs \
         WHERE user_id = $1 \
         ORDER BY created_at DESC \
         LIMIT $2",
    )
    .bind(auth.user_id)
    .bind(MAX_FAVORITE_GIFS_PER_USER)
    .fetch_all(&state.pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let width_i32: i32 = row.try_get("width")?;
        let height_i32: i32 = row.try_get("height")?;
        out.push(FavoriteGifDto {
            gif_key: row.try_get("gif_key")?,
            title: row.try_get("title")?,
            attachment_id: row.try_get("attachment_id")?,
            gif_url: row.try_get("gif_url")?,
            preview_url: row.try_get("preview_url")?,
            width: u32::try_from(width_i32).unwrap_or(0),
            height: u32::try_from(height_i32).unwrap_or(0),
            created_at: row.try_get("created_at")?,
        });
    }

    Ok(Json(out))
}

/// Verifies that an attachment exists, is accessible to `user_id`, and is an `image/gif`.
/// Returns `(storage_rel_path, original_filename, size_bytes)` on success.
async fn verify_attachment_access(
    state: &AppState,
    attachment_id: Uuid,
    user_id: Uuid,
) -> Result<(String, String, i64), AppError> {
    let row = sqlx::query(
        "SELECT a.storage_rel_path, a.original_filename, a.mime_type, a.size_bytes, \
                a.uploader_id, a.message_id, \
                m.deleted_at AS msg_deleted_at, \
                EXISTS( \
                    SELECT 1 FROM chat_members cm \
                    WHERE cm.chat_id = a.chat_id \
                      AND cm.user_id = $2 \
                      AND cm.left_at IS NULL \
                ) AS is_active_member \
         FROM attachments a \
         LEFT JOIN messages m ON m.id = a.message_id \
         WHERE a.id = $1",
    )
    .bind(attachment_id)
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| AppError::new(ErrorCode::NotFound, "attachment not found"))?;

    let is_active_member: bool = row.try_get("is_active_member")?;
    let uploader_id: Uuid = row.try_get("uploader_id")?;
    let message_id: Option<Uuid> = row.try_get("message_id")?;
    let msg_deleted_at: Option<DateTime<Utc>> = row.try_get("msg_deleted_at")?;

    if !is_active_member
        || (message_id.is_none() && uploader_id != user_id)
        || (message_id.is_some() && msg_deleted_at.is_some())
    {
        return Err(AppError::new(
            ErrorCode::Forbidden,
            "not authorized to access this attachment",
        ));
    }

    let mime_type: String = row.try_get("mime_type")?;
    if !mime_type.eq_ignore_ascii_case("image/gif") {
        return Err(AppError::new(
            ErrorCode::AttachmentInvalid,
            "attachment is not a GIF",
        ));
    }

    let storage_rel_path: String = row.try_get("storage_rel_path")?;
    let original_filename: String = row.try_get("original_filename")?;
    let size_bytes: i64 = row.try_get("size_bytes")?;
    Ok((storage_rel_path, original_filename, size_bytes))
}

/// `POST /api/v1/gifs/favorites`
pub async fn add_favorite_gif(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiJson(req): ApiJson<AddFavoriteGifRequest>,
) -> Result<(StatusCode, Json<FavoriteGifDto>), AppError> {
    let gif_key = validate_gif_key(&req.gif_key)?;

    let gif_url = req.gif_url.trim().to_owned();
    let preview_url = req.preview_url.trim().to_owned();
    if gif_url.len() > MAX_GIF_URL_BYTES || preview_url.len() > MAX_GIF_URL_BYTES {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "gif_url and preview_url must be at most 2048 bytes",
        ));
    }

    let title_trimmed = req.title.trim();
    if title_trimmed.chars().count() > MAX_TITLE_LEN {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "title must be at most 256 characters",
        ));
    }
    if title_trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "title must not contain control characters",
        ));
    }
    let title = title_trimmed.to_owned();

    if req.attachment_id.is_none() && gif_url.is_empty() {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "either attachment_id or gif_url must be provided",
        ));
    }

    if !gif_url.is_empty() {
        let _ = validate_klipy_url(
            &gif_url,
            &state.config.klipy_allowed_hosts,
            state.config.klipy_allow_insecure_http,
        )?;
    }
    if !preview_url.is_empty() {
        let _ = validate_klipy_url(
            &preview_url,
            &state.config.klipy_allowed_hosts,
            state.config.klipy_allow_insecure_http,
        )?;
    }

    if let Some(att_id) = req.attachment_id {
        let _ = verify_attachment_access(&state, att_id, auth.user_id).await?;
    }

    let mut tx = state.pool.begin().await?;
    let _locked_user: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(auth.user_id)
        .fetch_one(&mut *tx)
        .await?;

    let existing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM user_favorite_gifs WHERE user_id = $1 AND gif_key = $2)",
    )
    .bind(auth.user_id)
    .bind(&gif_key)
    .fetch_one(&mut *tx)
    .await?;

    if !existing {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM user_favorite_gifs WHERE user_id = $1")
                .bind(auth.user_id)
                .fetch_one(&mut *tx)
                .await?;
        if count >= MAX_FAVORITE_GIFS_PER_USER {
            return Err(AppError::new(
                ErrorCode::BadRequest,
                "favorite GIF limit reached",
            ));
        }
    }

    let width_i32 = i32::try_from(req.width).unwrap_or(0);
    let height_i32 = i32::try_from(req.height).unwrap_or(0);

    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO user_favorite_gifs \
            (user_id, gif_key, title, attachment_id, gif_url, preview_url, width, height, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now()) \
         ON CONFLICT (user_id, gif_key) DO UPDATE SET \
            title = EXCLUDED.title, \
            attachment_id = EXCLUDED.attachment_id, \
            gif_url = EXCLUDED.gif_url, \
            preview_url = EXCLUDED.preview_url, \
            width = EXCLUDED.width, \
            height = EXCLUDED.height, \
            created_at = now() \
         RETURNING created_at",
    )
    .bind(auth.user_id)
    .bind(&gif_key)
    .bind(&title)
    .bind(req.attachment_id)
    .bind(&gif_url)
    .bind(&preview_url)
    .bind(width_i32)
    .bind(height_i32)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(FavoriteGifDto {
            gif_key,
            title,
            attachment_id: req.attachment_id,
            gif_url,
            preview_url,
            width: req.width,
            height: req.height,
            created_at,
        }),
    ))
}

/// `DELETE /api/v1/gifs/favorites/{gif_key}`
pub async fn delete_favorite_gif(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(gif_key): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    sqlx::query("DELETE FROM user_favorite_gifs WHERE user_id = $1 AND gif_key = $2")
        .bind(auth.user_id)
        .bind(&gif_key)
        .execute(&state.pool)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

fn build_gif_filename(title: Option<&str>, fallback: &str) -> String {
    let raw = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    let with_ext = if raw.to_ascii_lowercase().ends_with(".gif") {
        raw.to_owned()
    } else {
        format!("{raw}.gif")
    };
    sanitize_filename(&with_ext).unwrap_or_else(|_| "gif.gif".to_owned())
}

/// `POST /api/v1/chats/{chat_id}/gifs/import`
pub async fn import_gif(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(chat_id): AxumPath<Uuid>,
    ApiJson(req): ApiJson<ImportGifRequest>,
) -> Result<(StatusCode, Json<AttachmentDto>), AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::AttachmentUpload)?;

    {
        let mut conn = state.pool.acquire().await?;
        let _membership = require_active_member(&mut conn, chat_id, auth.user_id).await?;
    }

    let max_attachment_bytes: i64 =
        sqlx::query_scalar("SELECT max_attachment_bytes FROM server_settings WHERE id = 1")
            .fetch_one(&state.pool)
            .await?;
    let effective_limit = u64::try_from(max_attachment_bytes)
        .unwrap_or(0)
        .min(MAX_IMAGE_UPLOAD_BYTES);

    let tmp_dir = state.config.storage_dir.join(".tmp");
    tokio::fs::create_dir_all(&tmp_dir).await.map_err(|err| {
        tracing::error!(error = %err, dir = %tmp_dir.display(), "failed to create gif temp dir");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;

    let tmp_path = tmp_dir.join(format!("gif-import-{}.part", Uuid::new_v4()));
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());

    let (raw_bytes, original_filename) = if let Some(src_id) = req.attachment_id {
        let (src_rel_path, src_filename, src_size_bytes) =
            verify_attachment_access(&state, src_id, auth.user_id).await?;
        if src_size_bytes <= 0 {
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "source attachment is empty",
            ));
        }
        if src_size_bytes as u64 > effective_limit {
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "gif exceeds maximum allowed size",
            ));
        }
        let src_full_path = state.config.storage_dir.join(&src_rel_path);
        let src_file = File::open(&src_full_path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AppError::new(ErrorCode::NotFound, "source attachment file not found")
            } else {
                tracing::error!(error = %err, path = %src_full_path.display(), "failed to open source gif attachment");
                AppError::new(ErrorCode::InternalError, "storage error")
            }
        })?;
        let mut bytes = Vec::new();
        src_file
            .take(effective_limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .map_err(|err| {
                tracing::error!(error = %err, path = %src_full_path.display(), "failed to read source gif attachment");
                AppError::new(ErrorCode::InternalError, "storage error")
            })?;
        if bytes.is_empty() {
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "source attachment is empty",
            ));
        }
        if bytes.len() as u64 > effective_limit {
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "gif exceeds maximum allowed size",
            ));
        }
        let mut tmp_file = File::create(&tmp_path).await.map_err(|err| {
            tracing::error!(error = %err, "failed to create temp gif file");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
        tmp_file.write_all(&bytes).await.map_err(|err| {
            tracing::error!(error = %err, "failed to write temp gif file");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
        tmp_file.sync_all().await.map_err(|err| {
            tracing::error!(error = %err, "failed to sync temp gif file");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
        drop(tmp_file);

        let filename = build_gif_filename(req.title.as_deref(), &src_filename);
        (bytes, filename)
    } else if let Some(gif_url) = req
        .gif_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let validated = validate_klipy_url(
            gif_url,
            &state.config.klipy_allowed_hosts,
            state.config.klipy_allow_insecure_http,
        )?;

        let mut resp = state.gifs.http.get(validated).send().await.map_err(|err| {
            tracing::warn!(error = %err, "gif import upstream request failed");
            AppError::new(ErrorCode::ServiceUnavailable, "failed to fetch gif media")
        })?;

        if !resp.status().is_success() {
            return Err(AppError::new(
                ErrorCode::ServiceUnavailable,
                "gif media upstream returned an error",
            ));
        }

        if let Some(cl) = resp.content_length()
            && cl > effective_limit
        {
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "gif exceeds maximum allowed size",
            ));
        }

        let mut tmp_file = File::create(&tmp_path).await.map_err(|err| {
            tracing::error!(error = %err, "failed to create temp gif file");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;

        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            tracing::warn!(error = %err, "gif import stream failed");
            AppError::new(ErrorCode::ServiceUnavailable, "failed to read gif stream")
        })? {
            if bytes.len().saturating_add(chunk.len()) as u64 > effective_limit {
                drop(tmp_file);
                tmp_guard.cleanup().await;
                return Err(AppError::new(
                    ErrorCode::PayloadTooLarge,
                    "gif exceeds maximum allowed size",
                ));
            }
            tmp_file.write_all(&chunk).await.map_err(|err| {
                tracing::error!(error = %err, "failed to write temp gif chunk");
                AppError::new(ErrorCode::InternalError, "storage error")
            })?;
            bytes.extend_from_slice(&chunk);
        }

        if bytes.is_empty() {
            drop(tmp_file);
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "empty gif payload",
            ));
        }

        tmp_file.sync_all().await.map_err(|err| {
            tracing::error!(error = %err, "failed to sync temp gif file");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
        drop(tmp_file);

        let filename = build_gif_filename(req.title.as_deref(), "klipy.gif");
        (bytes, filename)
    } else {
        tmp_guard.cleanup().await;
        return Err(AppError::new(
            ErrorCode::BadRequest,
            "either attachment_id or gif_url must be provided",
        ));
    };

    let size_bytes = i64::try_from(raw_bytes.len())
        .map_err(|_| AppError::new(ErrorCode::PayloadTooLarge, "gif too large"))?;
    let sha256_bytes: Vec<u8> = Sha256::digest(&raw_bytes).to_vec();

    let permit = state
        .image_transcode_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| {
            AppError::new(
                ErrorCode::ServiceUnavailable,
                "image transcoder unavailable",
            )
        })?;

    let validated = match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        validate_gif_and_thumbhash(&raw_bytes, MAX_GIF_UPLOAD_DIM, MAX_GIF_UPLOAD_PIXELS)
    })
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(err)) => {
            tmp_guard.cleanup().await;
            return Err(map_media_error(err));
        }
        Err(err) => {
            tracing::error!(error = %err, "gif validation task panicked");
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::InternalError,
                "gif validation failed",
            ));
        }
    };

    let attachment_id = Uuid::new_v4();
    let rel_path = storage_relative_path(attachment_id, "gif");
    let dest_path = state.config.storage_dir.join(&rel_path);
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|err| {
            tracing::error!(error = %err, "failed to create attachment shard dir");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
    }

    tokio::fs::rename(&tmp_path, &dest_path)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "failed to move gif file into storage");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
    tmp_guard.disarm();

    let width_i32 = i32::try_from(validated.width).ok();
    let height_i32 = i32::try_from(validated.height).ok();

    let insert_res = sqlx::query_scalar::<_, DateTime<Utc>>(
        "INSERT INTO attachments \
            (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
             size_bytes, storage_rel_path, width, height, thumbhash, sha256, orphan_since) \
         VALUES ($1, $2, $3, NULL, 'image', $4, 'image/gif', $5, $6, $7, $8, $9, $10, now()) \
         RETURNING created_at",
    )
    .bind(attachment_id)
    .bind(chat_id)
    .bind(auth.user_id)
    .bind(&original_filename)
    .bind(size_bytes)
    .bind(&rel_path)
    .bind(width_i32)
    .bind(height_i32)
    .bind(validated.thumbhash.as_slice())
    .bind(&sha256_bytes)
    .fetch_one(&state.pool)
    .await;

    let created_at = match insert_res {
        Ok(ts) => ts,
        Err(err) => {
            let _ = tokio::fs::remove_file(&dest_path).await;
            return Err(err.into());
        }
    };

    Ok((
        StatusCode::CREATED,
        Json(AttachmentDto {
            id: attachment_id,
            chat_id,
            uploader_id: auth.user_id,
            kind: AttachmentKind::Image,
            original_filename,
            mime_type: "image/gif".to_owned(),
            size_bytes,
            width: Some(validated.width),
            height: Some(validated.height),
            thumbhash: Some(validated.thumbhash),
            created_at,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_klipy_nested_presets_and_skips_invalid_items() {
        let payload = json!({
            "result": true,
            "data": {
                "current_page": 2,
                "has_next": true,
                "data": [
                    {
                        "id": 101,
                        "title": "Happy Cat",
                        "file": {
                            "xs": { "gif": { "url": "https://static.klipy.com/xs.gif", "width": 100, "height": 80 } },
                            "sm": { "gif": { "url": "https://static.klipy.com/sm.gif", "width": 200, "height": 160 } },
                            "md": { "gif": { "url": "https://static.klipy.com/md.gif", "width": 400, "height": 320 } },
                            "hd": { "gif": { "url": "https://static.klipy.com/hd.gif", "width": 800, "height": 640 } }
                        }
                    },
                    {
                        "id": "ad-1",
                        "type": "ad",
                        "title": "Sponsored",
                        "file": {
                            "md": { "gif": { "url": "https://static.klipy.com/ad.gif", "width": 300, "height": 250 } }
                        }
                    },
                    {
                        "id": "no-gif",
                        "title": "Broken",
                        "file": {
                            "md": { "mp4": { "url": "https://static.klipy.com/only.mp4" } }
                        }
                    }
                ]
            }
        });

        let parsed = parse_klipy_gif_response(&payload, 1);
        assert!(parsed.configured);
        assert!(parsed.has_next);
        assert_eq!(parsed.next_page, 3);
        assert_eq!(parsed.items.len(), 1);
        let item = &parsed.items[0];
        assert_eq!(item.id, "101");
        assert_eq!(item.title, "Happy Cat");
        assert_eq!(item.gif_url, "https://static.klipy.com/md.gif");
        assert_eq!(item.preview_url, "https://static.klipy.com/sm.gif");
        assert_eq!(item.width, 400);
        assert_eq!(item.height, 320);
    }

    #[test]
    fn parse_klipy_flat_format() {
        let payload = json!({
            "data": {
                "current_page": 1,
                "has_next": false,
                "data": [
                    {
                        "id": "flat-42",
                        "title": "Wave",
                        "file": {
                            "gif": "https://static.klipy.com/wave.gif",
                            "gif_preview": "https://static.klipy.com/wave-sm.gif"
                        },
                        "file_meta": {
                            "gif": { "width": 320, "height": 240 }
                        }
                    }
                ]
            }
        });

        let parsed = parse_klipy_gif_response(&payload, 1);
        assert!(parsed.configured);
        assert!(!parsed.has_next);
        assert_eq!(parsed.next_page, 1);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].id, "flat-42");
        assert_eq!(parsed.items[0].gif_url, "https://static.klipy.com/wave.gif");
        assert_eq!(
            parsed.items[0].preview_url,
            "https://static.klipy.com/wave-sm.gif"
        );
        assert_eq!(parsed.items[0].width, 320);
        assert_eq!(parsed.items[0].height, 240);
    }

    #[test]
    fn validate_klipy_url_ssrf_rules() {
        let allowed = vec!["klipy.com".to_owned()];

        assert!(validate_klipy_url("https://klipy.com/a.gif", &allowed, false).is_ok());
        assert!(
            validate_klipy_url("https://static.klipy.com/media/cat.gif", &allowed, false).is_ok()
        );
        assert!(validate_klipy_url("https://CDN.KLIPY.COM/x.gif", &allowed, false).is_ok());

        // Reject http when allow_insecure_http is false.
        assert!(validate_klipy_url("http://static.klipy.com/cat.gif", &allowed, false).is_err());
        // Allow http only when explicitly enabled.
        assert!(validate_klipy_url("http://static.klipy.com/cat.gif", &allowed, true).is_ok());

        // Reject non-allowlisted domains and suffix spoofing.
        assert!(validate_klipy_url("https://evil.com/cat.gif", &allowed, false).is_err());
        assert!(validate_klipy_url("https://klipy.com.evil.com/cat.gif", &allowed, false).is_err());
        assert!(validate_klipy_url("https://notklipy.com/cat.gif", &allowed, false).is_err());

        // Reject IP addresses.
        assert!(validate_klipy_url("https://127.0.0.1/cat.gif", &allowed, false).is_err());
        assert!(
            validate_klipy_url("https://169.254.169.254/latest/meta-data", &allowed, false)
                .is_err()
        );
        assert!(validate_klipy_url("https://[::1]/cat.gif", &allowed, false).is_err());

        // Reject credentials in URL.
        assert!(
            validate_klipy_url("https://user@static.klipy.com/cat.gif", &allowed, false).is_err()
        );
        assert!(
            validate_klipy_url(
                "https://user:pass@static.klipy.com/cat.gif",
                &allowed,
                false
            )
            .is_err()
        );

        // Reject non-http(s) schemes.
        assert!(validate_klipy_url("file:///etc/passwd", &allowed, true).is_err());
        assert!(validate_klipy_url("ftp://static.klipy.com/cat.gif", &allowed, true).is_err());

        // Reject non-443 ports when allow_insecure_http is false.
        assert!(
            validate_klipy_url("https://static.klipy.com:8443/cat.gif", &allowed, false).is_err()
        );
        assert!(
            validate_klipy_url("https://static.klipy.com:443/cat.gif", &allowed, false).is_ok()
        );
        assert!(
            validate_klipy_url("https://static.klipy.com:8443/cat.gif", &allowed, true).is_ok()
        );
    }

    #[test]
    fn validate_gif_key_rejects_unsafe_values() {
        assert!(validate_gif_key("klipy:cat-1").is_ok());
        assert!(validate_gif_key("att:550e8400-e29b-41d4-a716-446655440000").is_ok());
        assert!(validate_gif_key("a_b.c:1-2").is_ok());

        assert!(validate_gif_key("").is_err());
        assert!(validate_gif_key("   ").is_err());
        assert!(validate_gif_key(".").is_err());
        assert!(validate_gif_key("..").is_err());
        assert!(validate_gif_key("a/b").is_err());
        assert!(validate_gif_key("../secret").is_err());
        assert!(validate_gif_key("abc\0def").is_err());
        assert!(validate_gif_key("bad key").is_err());
        assert!(validate_gif_key(&"a".repeat(MAX_GIF_KEY_LEN + 1)).is_err());
    }

    #[test]
    fn parse_klipy_fallback_id_uses_sha256_hex() {
        let payload = json!({
            "data": {
                "current_page": 1,
                "has_next": false,
                "data": [
                    {
                        "title": "No ID",
                        "file": {
                            "gif": "https://static.klipy.com/no-id.gif"
                        }
                    }
                ]
            }
        });

        let parsed1 = parse_klipy_gif_response(&payload, 1);
        let parsed2 = parse_klipy_gif_response(&payload, 1);
        assert_eq!(parsed1.items.len(), 1);
        let id = &parsed1.items[0].id;
        assert!(id.starts_with("url_"), "expected url_ prefix, got {id}");
        assert_eq!(id.len(), 4 + 32);
        assert_eq!(id, &parsed2.items[0].id);
        assert!(validate_gif_key(id).is_ok());
    }

    #[test]
    fn is_allowed_proxy_mime_strict_allowlist() {
        assert!(is_allowed_proxy_mime("image/gif"));
        assert!(is_allowed_proxy_mime("image/webp"));
        assert!(is_allowed_proxy_mime("image/png"));
        assert!(is_allowed_proxy_mime("image/jpeg"));

        assert!(!is_allowed_proxy_mime("image/svg+xml"));
        assert!(!is_allowed_proxy_mime("text/html"));
        assert!(!is_allowed_proxy_mime("application/octet-stream"));
        assert!(!is_allowed_proxy_mime(""));
    }
}
