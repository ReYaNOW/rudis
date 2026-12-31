//! Shared Klipy SSRF/HTTP/media-proxy helpers, GIF categories, and Sticker
//! catalog/proxy/import routes.

use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use reqwest::Url;
use rudis_media::{
    ImageFormat, detect_image_format, transcode_to_webp, validate_gif_and_thumbhash,
};
use rudis_proto::{
    AttachmentDto, AttachmentKind, ErrorCode, GifCategoriesResponse, GifCategoryDto,
    ImportStickerRequest, MAX_IMAGE_UPLOAD_BYTES, MAX_UPLOAD_IMAGE_DIM, MAX_UPLOAD_IMAGE_PIXELS,
    StickerItemDto, StickerSearchResponse, sanitize_filename,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{ApiJson, AppError, AuthUser, UserRateScope};
use crate::routes_attachments::{
    MAX_GIF_UPLOAD_DIM, MAX_GIF_UPLOAD_PIXELS, TARGET_IMAGE_MAX_DIM, TempFileGuard, hex_encode,
    map_media_error, storage_relative_path,
};
use crate::routes_chats::require_active_member;
use crate::routes_gifs::{
    DEFAULT_PER_PAGE, MAX_GIF_SEARCH_QUERY_CHARS, MAX_PER_PAGE, ProxyGifQuery, SEARCH_CACHE_TTL,
    SearchGifsQuery, TRENDING_CACHE_TTL, TrendingGifsQuery,
};

const CATEGORIES_CACHE_TTL: Duration = Duration::from_secs(600);
const STICKER_SEARCH_MIN_PER_PAGE: u32 = 8;
const MAX_PROXY_DOWNLOAD_BYTES: usize = 10 * 1024 * 1024;
const MAX_KLIPY_CATALOG_JSON_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_GIF_URL_BYTES: usize = 2048;
pub(crate) const MAX_KLIPY_PAGE: u32 = 100;

/// Query parameters for `GET /api/v1/gifs/categories`.
#[derive(Debug, Deserialize)]
pub struct GifCategoriesQuery {
    pub locale: Option<String>,
}

/// Validates a Klipy media URL against scheme, credentials, and host allowlist (SSRF protection).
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

/// Validates and returns the canonical serialized form of a Klipy media URL.
pub fn normalize_klipy_url(
    raw: &str,
    allowed_hosts: &[String],
    allow_insecure_http: bool,
) -> Result<String, AppError> {
    let validated = validate_klipy_url(raw, allowed_hosts, allow_insecure_http)?;
    Ok(validated.as_str().to_owned())
}

pub(crate) fn fallback_gif_id_from_url(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    format!("url_{}", hex_encode(&digest[..16]))
}

pub(crate) fn value_as_u32(val: Option<&serde_json::Value>) -> u32 {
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

pub(crate) fn normalize_page(page: Option<u32>) -> u32 {
    page.unwrap_or(1).clamp(1, MAX_KLIPY_PAGE)
}

pub(crate) fn normalize_locale(locale: Option<String>) -> String {
    let raw = locale.unwrap_or_else(|| "ru_RU".to_owned());
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        "ru_RU".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_allowed_proxy_mime(content_type: &str) -> bool {
    matches!(
        content_type,
        "image/gif" | "image/webp" | "image/png" | "image/jpeg"
    )
}

/// Fetches and parses a bounded JSON payload (<= 2 MiB) from Klipy upstream without leaking URLs.
pub(crate) async fn fetch_klipy_json(
    state: &AppState,
    url: Url,
    endpoint: &str,
) -> Result<serde_json::Value, AppError> {
    let mut resp = state.gifs.http.get(url).send().await.map_err(|err| {
        tracing::warn!(
            error = %err.without_url(),
            endpoint,
            "klipy upstream request failed"
        );
        AppError::new(ErrorCode::ServiceUnavailable, "gif service unavailable")
    })?;

    if !resp.status().is_success() {
        tracing::warn!(
            status = %resp.status(),
            endpoint,
            "klipy upstream returned non-2xx"
        );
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
            endpoint,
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
            endpoint,
            "klipy upstream stream failed"
        );
        AppError::new(
            ErrorCode::ServiceUnavailable,
            "gif service returned invalid payload",
        )
    })? {
        if body_bytes.len().saturating_add(chunk.len()) > MAX_KLIPY_CATALOG_JSON_BYTES {
            tracing::warn!(endpoint, "klipy upstream response exceeded 2 MiB limit");
            return Err(AppError::new(
                ErrorCode::ServiceUnavailable,
                "gif service returned oversized payload",
            ));
        }
        body_bytes.extend_from_slice(&chunk);
    }

    serde_json::from_slice(&body_bytes).map_err(|err| {
        tracing::warn!(error = %err, endpoint, "klipy upstream returned invalid json");
        AppError::new(
            ErrorCode::ServiceUnavailable,
            "gif service returned invalid payload",
        )
    })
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

/// Shared SSRF-safe Klipy media proxy used by both GIF and sticker proxy endpoints.
pub(crate) async fn proxy_klipy_media(
    state: &AppState,
    user_id: Uuid,
    raw_url: &str,
) -> Result<Response, AppError> {
    state
        .rate_limiter
        .check_user(user_id, UserRateScope::GifProxy)?;

    let validated = validate_klipy_url(
        raw_url,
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

fn normalize_sticker_trending_per_page(per_page: Option<u32>) -> u32 {
    per_page.unwrap_or(DEFAULT_PER_PAGE).clamp(1, MAX_PER_PAGE)
}

fn normalize_sticker_search_per_page(per_page: Option<u32>) -> u32 {
    per_page
        .unwrap_or(DEFAULT_PER_PAGE)
        .clamp(STICKER_SEARCH_MIN_PER_PAGE, MAX_PER_PAGE)
}

/// Parses Klipy `GET /api/v1/{key}/gifs/categories` response payload.
#[must_use]
pub fn parse_klipy_categories_response(value: &serde_json::Value) -> GifCategoriesResponse {
    let raw_categories = value
        .get("data")
        .and_then(|d| d.get("categories"))
        .and_then(serde_json::Value::as_array)
        .or_else(|| {
            value
                .get("categories")
                .and_then(serde_json::Value::as_array)
        });

    let mut categories = Vec::new();
    if let Some(arr) = raw_categories {
        for entry in arr {
            let Some(name) = entry
                .get("category")
                .and_then(serde_json::Value::as_str)
                .or_else(|| entry.get("name").and_then(serde_json::Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let query = entry
                .get("query")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(name)
                .to_owned();
            let preview_url = entry
                .get("preview_url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            categories.push(GifCategoryDto {
                name: name.to_owned(),
                query,
                preview_url,
            });
        }
    }

    GifCategoriesResponse {
        configured: true,
        categories,
    }
}

/// `GET /api/v1/gifs/categories?locale=ru_RU`
pub async fn gif_categories(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<GifCategoriesQuery>,
) -> Result<Json<GifCategoriesResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::GifCatalog)?;

    let Some(api_key) = state.config.klipy_api_key.as_deref() else {
        return Ok(Json(GifCategoriesResponse {
            configured: false,
            categories: Vec::new(),
        }));
    };

    let locale = normalize_locale(query.locale);
    if let Some(cached) = state.gifs.get_cached_categories(&locale) {
        return Ok(Json(cached));
    }

    let base = state.config.klipy_base_url.trim_end_matches('/');
    let mut url =
        Url::parse(&format!("{base}/api/v1/{api_key}/gifs/categories")).map_err(|err| {
            tracing::error!(error = %err, "invalid klipy base url");
            AppError::new(ErrorCode::InternalError, "invalid klipy configuration")
        })?;
    url.query_pairs_mut().append_pair("locale", &locale);

    let payload = fetch_klipy_json(&state, url, "gifs/categories").await?;
    let parsed = parse_klipy_categories_response(&payload);
    state
        .gifs
        .put_cached_categories(locale, parsed.clone(), CATEGORIES_CACHE_TTL);

    Ok(Json(parsed))
}

fn extract_preset_sticker(file: &serde_json::Value, preset: &str) -> Option<(String, u32, u32)> {
    let preset_obj = file.get(preset)?;
    for fmt in ["gif", "webp", "png"] {
        if let Some(media) = preset_obj.get(fmt)
            && let Some(url) = media
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let width = value_as_u32(media.get("width"));
            let height = value_as_u32(media.get("height"));
            return Some((url.to_owned(), width, height));
        }
    }
    None
}

fn extract_flat_sticker(
    item: &serde_json::Value,
    file: &serde_json::Value,
) -> Option<(String, String, u32, u32)> {
    for fmt in ["gif", "webp", "png"] {
        if let Some(url) = file
            .get(fmt)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let meta = item.get("file_meta").and_then(|m| m.get(fmt));
            let width = value_as_u32(meta.and_then(|m| m.get("width")));
            let height = value_as_u32(meta.and_then(|m| m.get("height")));
            let preview_key = format!("{fmt}_preview");
            let preview_url = file
                .get(&preview_key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(url)
                .to_owned();
            return Some((url.to_owned(), preview_url, width, height));
        }
    }
    None
}

/// Parses Klipy sticker search/trending response payloads, skipping `type == "ad"` items.
///
/// Format priority: `gif` > `webp` > `png`.
/// Preset priority: `md` > `hd` > `sm` > `xs` for `sticker_url`, and
/// `sm` > `xs` > `md` > `hd` for `preview_url`.
#[must_use]
pub fn parse_klipy_sticker_response(value: &serde_json::Value, page: u32) -> StickerSearchResponse {
    let data_obj = value.get("data");
    let raw_items = data_obj
        .and_then(|d| d.get("data"))
        .and_then(serde_json::Value::as_array)
        .or_else(|| data_obj.and_then(serde_json::Value::as_array))
        .or_else(|| value.get("items").and_then(serde_json::Value::as_array));

    let raw_has_next = data_obj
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

    let has_next = raw_has_next && current_page < MAX_KLIPY_PAGE;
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

            let nested_sticker = ["md", "hd", "sm", "xs"]
                .iter()
                .find_map(|preset| extract_preset_sticker(file, preset));
            let nested_preview = ["sm", "xs", "md", "hd"]
                .iter()
                .find_map(|preset| extract_preset_sticker(file, preset));

            let (sticker_url, preview_url, width, height) =
                if let Some((s_url, s_w, s_h)) = nested_sticker {
                    let p_url = nested_preview
                        .map(|(u, _, _)| u)
                        .unwrap_or_else(|| s_url.clone());
                    (s_url, p_url, s_w, s_h)
                } else if let Some(flat) = extract_flat_sticker(item, file) {
                    flat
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
                .unwrap_or_else(|| fallback_gif_id_from_url(&sticker_url));

            let title = item
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();

            items.push(StickerItemDto {
                id,
                title,
                sticker_url,
                preview_url,
                width,
                height,
            });
        }
    }

    StickerSearchResponse {
        configured: true,
        items,
        has_next,
        next_page,
    }
}

struct KlipyStickerParams<'a> {
    endpoint: &'a str,
    query: Option<&'a str>,
    page: u32,
    per_page: u32,
    locale: &'a str,
    cache_key: String,
    ttl: Duration,
}

async fn fetch_klipy_stickers(
    state: &AppState,
    user_id: Uuid,
    params: KlipyStickerParams<'_>,
) -> Result<StickerSearchResponse, AppError> {
    let Some(api_key) = state.config.klipy_api_key.as_deref() else {
        return Ok(StickerSearchResponse {
            configured: false,
            items: Vec::new(),
            has_next: false,
            next_page: 1,
        });
    };

    if let Some(cached) = state.gifs.get_cached_stickers(&params.cache_key) {
        return Ok(cached);
    }

    let base = state.config.klipy_base_url.trim_end_matches('/');
    let mut url = Url::parse(&format!(
        "{base}/api/v1/{api_key}/stickers/{}",
        params.endpoint
    ))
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

    let label = format!("stickers/{}", params.endpoint);
    let payload = fetch_klipy_json(state, url, &label).await?;
    let parsed = parse_klipy_sticker_response(&payload, params.page);
    state
        .gifs
        .put_cached_stickers(params.cache_key, parsed.clone(), params.ttl);

    Ok(parsed)
}

/// `GET /api/v1/stickers/trending?page=1&per_page=24&locale=ru_RU`
pub async fn trending_stickers(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<TrendingGifsQuery>,
) -> Result<Json<StickerSearchResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::GifCatalog)?;

    let page = normalize_page(query.page);
    let per_page = normalize_sticker_trending_per_page(query.per_page);
    let locale = normalize_locale(query.locale);
    let cache_key = format!("trending:{page}:{per_page}:{locale}");

    let resp = fetch_klipy_stickers(
        &state,
        auth.user_id,
        KlipyStickerParams {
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

/// `GET /api/v1/stickers/search?q=...&page=1&per_page=24&locale=ru_RU`
pub async fn search_stickers(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<SearchGifsQuery>,
) -> Result<Json<StickerSearchResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::GifCatalog)?;

    let page = normalize_page(query.page);
    let locale = normalize_locale(query.locale);
    let q_trimmed = query.q.as_deref().unwrap_or("").trim();

    if q_trimmed.chars().count() > MAX_GIF_SEARCH_QUERY_CHARS {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "search query must be at most 128 characters",
        ));
    }

    if q_trimmed.is_empty() {
        let per_page = normalize_sticker_trending_per_page(query.per_page);
        let cache_key = format!("trending:{page}:{per_page}:{locale}");
        let resp = fetch_klipy_stickers(
            &state,
            auth.user_id,
            KlipyStickerParams {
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

    let per_page = normalize_sticker_search_per_page(query.per_page);
    let cache_key = format!("search:{q_trimmed}:{page}:{per_page}:{locale}");
    let resp = fetch_klipy_stickers(
        &state,
        auth.user_id,
        KlipyStickerParams {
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

/// `GET /api/v1/stickers/proxy?url=...`
pub async fn proxy_sticker(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<ProxyGifQuery>,
) -> Result<Response, AppError> {
    proxy_klipy_media(&state, auth.user_id, &query.url).await
}

fn build_sticker_filename(title: Option<&str>, ext: &str) -> String {
    let raw = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("sticker");
    let suffix = format!(".{ext}");
    let with_ext = if raw.to_ascii_lowercase().ends_with(&suffix) {
        raw.to_owned()
    } else {
        format!("{raw}{suffix}")
    };
    sanitize_filename(&with_ext).unwrap_or_else(|_| format!("sticker.{ext}"))
}

/// `POST /api/v1/chats/{chat_id}/stickers/import`
pub async fn import_sticker(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(chat_id): AxumPath<Uuid>,
    ApiJson(req): ApiJson<ImportStickerRequest>,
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

    let validated_url = validate_klipy_url(
        &req.sticker_url,
        &state.config.klipy_allowed_hosts,
        state.config.klipy_allow_insecure_http,
    )?;

    let mut resp = state
        .gifs
        .http
        .get(validated_url)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "sticker import upstream request failed");
            AppError::new(
                ErrorCode::ServiceUnavailable,
                "failed to fetch sticker media",
            )
        })?;

    if !resp.status().is_success() {
        return Err(AppError::new(
            ErrorCode::ServiceUnavailable,
            "sticker media upstream returned an error",
        ));
    }

    if let Some(cl) = resp.content_length()
        && cl > effective_limit
    {
        return Err(AppError::new(
            ErrorCode::PayloadTooLarge,
            "sticker exceeds maximum allowed size",
        ));
    }

    let mut raw_bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        tracing::warn!(error = %err, "sticker import stream failed");
        AppError::new(
            ErrorCode::ServiceUnavailable,
            "failed to read sticker stream",
        )
    })? {
        if raw_bytes.len().saturating_add(chunk.len()) as u64 > effective_limit {
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "sticker exceeds maximum allowed size",
            ));
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    if raw_bytes.is_empty() {
        return Err(AppError::new(
            ErrorCode::AttachmentInvalid,
            "empty sticker payload",
        ));
    }

    let detected_fmt = match detect_image_format(&raw_bytes) {
        Some(
            fmt @ (ImageFormat::Gif | ImageFormat::WebP | ImageFormat::Png | ImageFormat::Jpeg),
        ) => fmt,
        _ => {
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "unsupported sticker image format",
            ));
        }
    };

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

    let (ext, mime_type, out_bytes, width, height, thumbhash) = match detected_fmt {
        ImageFormat::Gif => {
            let gif_bytes = raw_bytes;
            let (validated, gif_bytes) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let res = validate_gif_and_thumbhash(
                    &gif_bytes,
                    MAX_GIF_UPLOAD_DIM,
                    MAX_GIF_UPLOAD_PIXELS,
                );
                (res, gif_bytes)
            })
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "sticker gif validation task panicked");
                AppError::new(ErrorCode::InternalError, "sticker validation failed")
            })?;
            let validated = validated.map_err(map_media_error)?;
            (
                "gif",
                "image/gif".to_owned(),
                gif_bytes,
                validated.width,
                validated.height,
                validated.thumbhash,
            )
        }
        ImageFormat::WebP | ImageFormat::Png | ImageFormat::Jpeg => {
            let processed = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                transcode_to_webp(
                    &raw_bytes,
                    MAX_UPLOAD_IMAGE_DIM,
                    MAX_UPLOAD_IMAGE_PIXELS,
                    TARGET_IMAGE_MAX_DIM,
                )
            })
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "sticker image transcode task panicked");
                AppError::new(ErrorCode::InternalError, "sticker transcoding failed")
            })?
            .map_err(map_media_error)?;
            (
                "webp",
                "image/webp".to_owned(),
                processed.webp_bytes,
                processed.width,
                processed.height,
                processed.thumbhash,
            )
        }
        ImageFormat::Jxl => {
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "unsupported sticker image format",
            ));
        }
    };

    let size_bytes = i64::try_from(out_bytes.len())
        .map_err(|_| AppError::new(ErrorCode::PayloadTooLarge, "sticker too large"))?;
    let sha256_bytes: Vec<u8> = Sha256::digest(&out_bytes).to_vec();
    let sha256_hex = hex_encode(&sha256_bytes);
    let original_filename = build_sticker_filename(req.title.as_deref(), ext);

    let tmp_dir = state.config.storage_dir.join(".tmp");
    tokio::fs::create_dir_all(&tmp_dir).await.map_err(|err| {
        tracing::error!(error = %err, dir = %tmp_dir.display(), "failed to create sticker temp dir");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;

    let attachment_id = Uuid::new_v4();
    let tmp_path = tmp_dir.join(format!("sticker-import-{attachment_id}.part"));
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
    let mut tmp_file = File::create(&tmp_path).await.map_err(|err| {
        tracing::error!(error = %err, "failed to create temp sticker file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    tmp_file.write_all(&out_bytes).await.map_err(|err| {
        tracing::error!(error = %err, "failed to write temp sticker bytes");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    tmp_file.sync_all().await.map_err(|err| {
        tracing::error!(error = %err, "failed to sync temp sticker file");
        AppError::new(ErrorCode::InternalError, "storage error")
    })?;
    drop(tmp_file);

    let rel_path = storage_relative_path(attachment_id, ext);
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
            tracing::error!(error = %err, "failed to move sticker file into storage");
            AppError::new(ErrorCode::InternalError, "storage error")
        })?;
    tmp_guard.disarm();

    let width_i32 = i32::try_from(width).ok();
    let height_i32 = i32::try_from(height).ok();

    let insert_res = sqlx::query_scalar::<_, DateTime<Utc>>(
        "INSERT INTO attachments \
            (id, chat_id, uploader_id, message_id, kind, original_filename, mime_type, \
             size_bytes, storage_rel_path, width, height, thumbhash, sha256, orphan_since) \
         VALUES ($1, $2, $3, NULL, 'image', $4, $5, $6, $7, $8, $9, $10, $11, now()) \
         RETURNING created_at",
    )
    .bind(attachment_id)
    .bind(chat_id)
    .bind(auth.user_id)
    .bind(&original_filename)
    .bind(&mime_type)
    .bind(size_bytes)
    .bind(&rel_path)
    .bind(width_i32)
    .bind(height_i32)
    .bind(thumbhash.as_slice())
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
            mime_type,
            size_bytes,
            width: Some(width),
            height: Some(height),
            thumbhash: Some(thumbhash),
            sha256: Some(sha256_hex),
            source_gif_key: None,
            created_at,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn validate_and_normalize_klipy_url_ssrf_rules() {
        let allowed = vec!["klipy.com".to_owned()];

        assert!(validate_klipy_url("https://klipy.com/a.gif", &allowed, false).is_ok());
        assert!(
            validate_klipy_url("https://static.klipy.com/media/cat.gif", &allowed, false).is_ok()
        );
        assert_eq!(
            normalize_klipy_url("  HTTPS://CDN.KLIPY.COM:443/a/../x.gif  ", &allowed, false)
                .unwrap(),
            "https://cdn.klipy.com/x.gif"
        );

        assert!(validate_klipy_url("http://static.klipy.com/cat.gif", &allowed, false).is_err());
        assert!(validate_klipy_url("http://static.klipy.com/cat.gif", &allowed, true).is_ok());
        assert!(validate_klipy_url("https://evil.com/cat.gif", &allowed, false).is_err());
        assert!(validate_klipy_url("https://klipy.com.evil.com/cat.gif", &allowed, false).is_err());
        assert!(validate_klipy_url("https://notklipy.com/cat.gif", &allowed, false).is_err());
        assert!(validate_klipy_url("https://127.0.0.1/cat.gif", &allowed, false).is_err());
        assert!(
            validate_klipy_url("https://169.254.169.254/latest/meta-data", &allowed, false)
                .is_err()
        );
        assert!(validate_klipy_url("https://[::1]/cat.gif", &allowed, false).is_err());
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
        assert!(validate_klipy_url("file:///etc/passwd", &allowed, true).is_err());
        assert!(validate_klipy_url("ftp://static.klipy.com/cat.gif", &allowed, true).is_err());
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

    #[test]
    fn parse_klipy_categories_extracts_valid_entries() {
        let payload = json!({
            "result": true,
            "data": {
                "locale": "ru_RU",
                "categories": [
                    {
                        "category": "Реакции",
                        "query": "reactions",
                        "preview_url": "https://static.klipy.com/cat/reactions.gif"
                    },
                    {
                        "category": "   ",
                        "query": "empty",
                        "preview_url": "https://static.klipy.com/cat/empty.gif"
                    },
                    {
                        "category": "Котики",
                        "query": "",
                        "preview_url": "https://static.klipy.com/cat/cats.gif"
                    }
                ]
            }
        });

        let parsed = parse_klipy_categories_response(&payload);
        assert!(parsed.configured);
        assert_eq!(parsed.categories.len(), 2);
        assert_eq!(parsed.categories[0].name, "Реакции");
        assert_eq!(parsed.categories[0].query, "reactions");
        assert_eq!(
            parsed.categories[0].preview_url,
            "https://static.klipy.com/cat/reactions.gif"
        );
        assert_eq!(parsed.categories[1].name, "Котики");
        assert_eq!(parsed.categories[1].query, "Котики");
    }

    #[test]
    fn parse_klipy_stickers_prefers_gif_webp_png_and_skips_ads() {
        let payload = json!({
            "result": true,
            "data": {
                "current_page": 1,
                "has_next": true,
                "data": [
                    {
                        "id": "st-gif",
                        "title": "Animated Sticker",
                        "file": {
                            "sm": {
                                "gif": { "url": "https://static.klipy.com/st1-sm.gif", "width": 128, "height": 128 },
                                "webp": { "url": "https://static.klipy.com/st1-sm.webp", "width": 128, "height": 128 }
                            },
                            "md": {
                                "gif": { "url": "https://static.klipy.com/st1-md.gif", "width": 256, "height": 256 },
                                "webp": { "url": "https://static.klipy.com/st1-md.webp", "width": 256, "height": 256 }
                            }
                        }
                    },
                    {
                        "id": "st-webp",
                        "title": "WebP Sticker",
                        "file": {
                            "xs": {
                                "webp": { "url": "https://static.klipy.com/st2-xs.webp", "width": 96, "height": 96 }
                            },
                            "md": {
                                "webp": { "url": "https://static.klipy.com/st2-md.webp", "width": 240, "height": 200 },
                                "png": { "url": "https://static.klipy.com/st2-md.png", "width": 240, "height": 200 }
                            }
                        }
                    },
                    {
                        "id": "st-png",
                        "title": "PNG Sticker",
                        "file": {
                            "hd": {
                                "png": { "url": "https://static.klipy.com/st3-hd.png", "width": 512, "height": 512 }
                            }
                        }
                    },
                    {
                        "id": "ad-sticker",
                        "type": "ad",
                        "title": "Ad",
                        "file": {
                            "md": {
                                "png": { "url": "https://static.klipy.com/ad.png", "width": 300, "height": 300 }
                            }
                        }
                    }
                ]
            }
        });

        let parsed = parse_klipy_sticker_response(&payload, 1);
        assert!(parsed.configured);
        assert!(parsed.has_next);
        assert_eq!(parsed.next_page, 2);
        assert_eq!(parsed.items.len(), 3);

        assert_eq!(parsed.items[0].id, "st-gif");
        assert_eq!(
            parsed.items[0].sticker_url,
            "https://static.klipy.com/st1-md.gif"
        );
        assert_eq!(
            parsed.items[0].preview_url,
            "https://static.klipy.com/st1-sm.gif"
        );
        assert_eq!((parsed.items[0].width, parsed.items[0].height), (256, 256));

        assert_eq!(parsed.items[1].id, "st-webp");
        assert_eq!(
            parsed.items[1].sticker_url,
            "https://static.klipy.com/st2-md.webp"
        );
        assert_eq!(
            parsed.items[1].preview_url,
            "https://static.klipy.com/st2-xs.webp"
        );
        assert_eq!((parsed.items[1].width, parsed.items[1].height), (240, 200));

        assert_eq!(parsed.items[2].id, "st-png");
        assert_eq!(
            parsed.items[2].sticker_url,
            "https://static.klipy.com/st3-hd.png"
        );
        assert_eq!(
            parsed.items[2].preview_url,
            "https://static.klipy.com/st3-hd.png"
        );
        assert_eq!((parsed.items[2].width, parsed.items[2].height), (512, 512));
    }

    #[test]
    fn sticker_per_page_clamps_trending_and_search_bounds() {
        assert_eq!(normalize_sticker_trending_per_page(None), 24);
        assert_eq!(normalize_sticker_trending_per_page(Some(0)), 1);
        assert_eq!(normalize_sticker_trending_per_page(Some(5)), 5);
        assert_eq!(normalize_sticker_trending_per_page(Some(999)), 50);

        assert_eq!(normalize_sticker_search_per_page(None), 24);
        assert_eq!(normalize_sticker_search_per_page(Some(0)), 8);
        assert_eq!(normalize_sticker_search_per_page(Some(7)), 8);
        assert_eq!(normalize_sticker_search_per_page(Some(8)), 8);
        assert_eq!(normalize_sticker_search_per_page(Some(100)), 50);
    }

    #[test]
    fn parse_klipy_sticker_caps_has_next_at_max_page() {
        let p99 = json!({
            "data": {
                "current_page": 99,
                "has_next": true,
                "data": []
            }
        });
        let parsed99 = parse_klipy_sticker_response(&p99, 99);
        assert!(parsed99.has_next);
        assert_eq!(parsed99.next_page, 100);

        let p100 = json!({
            "data": {
                "current_page": MAX_KLIPY_PAGE,
                "has_next": true,
                "data": []
            }
        });
        let parsed100 = parse_klipy_sticker_response(&p100, MAX_KLIPY_PAGE);
        assert!(!parsed100.has_next);
        assert_eq!(parsed100.next_page, MAX_KLIPY_PAGE);

        let p105 = json!({
            "data": {
                "current_page": 105,
                "has_next": true,
                "data": []
            }
        });
        let parsed105 = parse_klipy_sticker_response(&p105, MAX_KLIPY_PAGE);
        assert!(!parsed105.has_next);
        assert_eq!(parsed105.next_page, 105);
    }
}
