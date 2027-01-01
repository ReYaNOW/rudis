//! Klipy GIF catalog proxy, PostgreSQL favorite GIFs with deduplication,
//! and GIF import into chat attachments.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use reqwest::Url;
use rudis_media::validate_gif_and_thumbhash;
use rudis_proto::{
    AddFavoriteGifRequest, AttachmentDto, AttachmentKind, ErrorCode, FavoriteGifDto,
    GifCategoriesResponse, GifItemDto, GifSearchResponse, ImportGifRequest, MAX_IMAGE_UPLOAD_BYTES,
    StickerSearchResponse, sanitize_filename,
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
    IMAGE_TRANSCODE_ACQUIRE_TIMEOUT, MAX_GIF_UPLOAD_DIM, MAX_GIF_UPLOAD_PIXELS, TempFileGuard,
    acquire_transcode_permit, hex_encode, map_media_error, storage_relative_path,
};
use crate::routes_chats::require_active_member;
use crate::routes_stickers::{
    MAX_GIF_URL_BYTES, MAX_KLIPY_PAGE, fallback_gif_id_from_url, fetch_klipy_json,
    normalize_locale, normalize_page, proxy_klipy_media, value_as_u32,
};

pub use crate::routes_stickers::{normalize_klipy_url, validate_klipy_url};

const KLIPY_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const TRENDING_CACHE_TTL: Duration = Duration::from_secs(300);
pub(crate) const SEARCH_CACHE_TTL: Duration = Duration::from_secs(120);
const VERIFIED_GIF_KEY_TTL: Duration = Duration::from_secs(3600);
const GIF_PROXY_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_SEARCH_CACHE_ENTRIES: usize = 256;
const MAX_CATEGORIES_CACHE_ENTRIES: usize = 64;
const MAX_PROXY_CACHE_ENTRIES: usize = 512;
const MAX_VERIFIED_GIF_KEY_ENTRIES: usize = 4096;
const MAX_PROXY_CACHE_ITEM_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROXY_CACHE_TOTAL_BYTES: usize = 128 * 1024 * 1024;
const MAX_FAVORITE_GIFS_PER_USER: i64 = 200;
const MAX_GIF_KEY_LEN: usize = 128;
const MAX_TITLE_LEN: usize = 256;
pub(crate) const MAX_GIF_SEARCH_QUERY_CHARS: usize = 128;
pub(crate) const DEFAULT_PER_PAGE: u32 = 24;
pub(crate) const MAX_PER_PAGE: u32 = 50;

struct TtlCache<V> {
    entries: RwLock<HashMap<String, (V, Instant)>>,
    max_entries: usize,
}

impl<V: Clone> TtlCache<V> {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            max_entries,
        }
    }

    fn get(&self, key: &str) -> Option<V> {
        let now = Instant::now();
        let guard = self.entries.read().ok()?;
        let (val, expires_at) = guard.get(key)?;
        if *expires_at > now {
            Some(val.clone())
        } else {
            None
        }
    }

    fn put(&self, key: String, val: V, ttl: Duration) {
        let now = Instant::now();
        let Ok(mut guard) = self.entries.write() else {
            return;
        };
        if guard.len() >= self.max_entries && !guard.contains_key(&key) {
            guard.retain(|_, (_, exp)| *exp > now);
            if guard.len() >= self.max_entries
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, (_, exp))| *exp)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(key, (val, now + ttl));
    }
}

#[derive(Clone)]
struct CachedProxyBytes {
    bytes: Vec<u8>,
    content_type: String,
    inserted_at: Instant,
}

/// Shared HTTP client and bounded in-memory caches for Klipy GIF/sticker catalogs and media proxy.
pub struct GifState {
    pub(crate) http: reqwest::Client,
    search_cache: TtlCache<GifSearchResponse>,
    categories_cache: TtlCache<GifCategoriesResponse>,
    sticker_cache: TtlCache<StickerSearchResponse>,
    verified_gif_keys: TtlCache<String>,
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
            search_cache: TtlCache::new(MAX_SEARCH_CACHE_ENTRIES),
            categories_cache: TtlCache::new(MAX_CATEGORIES_CACHE_ENTRIES),
            sticker_cache: TtlCache::new(MAX_SEARCH_CACHE_ENTRIES),
            verified_gif_keys: TtlCache::new(MAX_VERIFIED_GIF_KEY_ENTRIES),
            proxy_cache: RwLock::new(HashMap::new()),
        })
    }

    fn record_catalog_gif_keys(
        &self,
        items: &[GifItemDto],
        allowed_hosts: &[String],
        allow_insecure_http: bool,
    ) {
        for item in items {
            if let Ok(norm_url) =
                normalize_klipy_url(&item.gif_url, allowed_hosts, allow_insecure_http)
            {
                let key = canonical_klipy_gif_key(item);
                if validate_gif_key(&key).is_ok() {
                    self.verified_gif_keys
                        .put(norm_url, key, VERIFIED_GIF_KEY_TTL);
                }
            }
        }
    }

    fn lookup_verified_gif_key(&self, normalized_url: &str) -> Option<String> {
        self.verified_gif_keys.get(normalized_url)
    }

    pub(crate) fn get_cached_categories(&self, locale: &str) -> Option<GifCategoriesResponse> {
        self.categories_cache.get(locale)
    }

    pub(crate) fn put_cached_categories(
        &self,
        locale: String,
        response: GifCategoriesResponse,
        ttl: Duration,
    ) {
        self.categories_cache.put(locale, response, ttl);
    }

    pub(crate) fn get_cached_stickers(&self, key: &str) -> Option<StickerSearchResponse> {
        self.sticker_cache.get(key)
    }

    pub(crate) fn put_cached_stickers(
        &self,
        key: String,
        response: StickerSearchResponse,
        ttl: Duration,
    ) {
        self.sticker_cache.put(key, response, ttl);
    }

    pub(crate) fn get_cached_proxy(&self, url: &str) -> Option<(Vec<u8>, String)> {
        self.get_cached_proxy_with_ttl(url, GIF_PROXY_CACHE_TTL)
    }

    fn get_cached_proxy_with_ttl(&self, url: &str, ttl: Duration) -> Option<(Vec<u8>, String)> {
        {
            let guard = self.proxy_cache.read().ok()?;
            let entry = guard.get(url)?;
            if entry.inserted_at.elapsed() <= ttl {
                return Some((entry.bytes.clone(), entry.content_type.clone()));
            }
        }
        if let Ok(mut guard) = self.proxy_cache.write()
            && guard
                .get(url)
                .is_some_and(|entry| entry.inserted_at.elapsed() > ttl)
        {
            guard.remove(url);
        }
        None
    }

    pub(crate) fn put_cached_proxy(&self, url: String, bytes: Vec<u8>, content_type: String) {
        let incoming_len = bytes.len();
        if incoming_len > MAX_PROXY_CACHE_ITEM_BYTES || incoming_len > MAX_PROXY_CACHE_TOTAL_BYTES {
            return;
        }
        let Ok(mut guard) = self.proxy_cache.write() else {
            return;
        };
        let existing_len = guard.get(&url).map_or(0, |e| e.bytes.len());
        let mut total_bytes: usize = guard
            .values()
            .map(|e| e.bytes.len())
            .sum::<usize>()
            .saturating_sub(existing_len);
        while (guard.len() >= MAX_PROXY_CACHE_ENTRIES && !guard.contains_key(&url))
            || total_bytes.saturating_add(incoming_len) > MAX_PROXY_CACHE_TOTAL_BYTES
        {
            let Some(oldest_key) = guard
                .iter()
                .filter(|(k, _)| k.as_str() != url.as_str())
                .min_by_key(|(_, v)| v.inserted_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = guard.remove(&oldest_key) {
                total_bytes = total_bytes.saturating_sub(removed.bytes.len());
            }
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

/// Query parameters for `GET /api/v1/gifs/trending` and `GET /api/v1/stickers/trending`.
#[derive(Debug, Deserialize)]
pub struct TrendingGifsQuery {
    pub page: Option<u32>,
    pub per_page: Option<u32>,
    pub locale: Option<String>,
}

/// Query parameters for `GET /api/v1/gifs/search` and `GET /api/v1/stickers/search`.
#[derive(Debug, Deserialize)]
pub struct SearchGifsQuery {
    pub q: Option<String>,
    pub page: Option<u32>,
    pub per_page: Option<u32>,
    pub locale: Option<String>,
}

/// Query parameters for `GET /api/v1/gifs/proxy` and `GET /api/v1/stickers/proxy`.
#[derive(Debug, Deserialize)]
pub struct ProxyGifQuery {
    pub url: String,
}

fn canonical_klipy_gif_key(item: &GifItemDto) -> String {
    let trimmed = item.id.trim();
    let valid_id = !trimmed.is_empty()
        && trimmed.len() <= 58
        && trimmed != "."
        && trimmed != ".."
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'));
    if valid_id {
        format!("klipy:{trimmed}")
    } else {
        let source = if !trimmed.is_empty() {
            trimmed
        } else {
            item.gif_url.trim()
        };
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in source.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        format!("klipy:url_{hash:016x}")
    }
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

            let nested_gif = ["md", "hd", "sm", "xs"]
                .iter()
                .find_map(|preset| extract_preset_gif(file, preset));
            let nested_preview = ["xs", "sm", "md", "hd"]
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

fn normalize_per_page(per_page: Option<u32>) -> u32 {
    per_page.unwrap_or(DEFAULT_PER_PAGE).clamp(1, MAX_PER_PAGE)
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

    if let Some(cached) = state.gifs.search_cache.get(&params.cache_key) {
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

    let payload = fetch_klipy_json(state, url, params.endpoint).await?;
    let parsed = parse_klipy_gif_response(&payload, params.page);
    state.gifs.record_catalog_gif_keys(
        &parsed.items,
        &state.config.klipy_allowed_hosts,
        state.config.klipy_allow_insecure_http,
    );
    state
        .gifs
        .search_cache
        .put(params.cache_key, parsed.clone(), params.ttl);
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

/// `GET /api/v1/gifs/proxy?url=...`
pub async fn proxy_gif(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<ProxyGifQuery>,
) -> Result<Response, AppError> {
    proxy_klipy_media(&state, auth.user_id, &query.url).await
}

fn row_to_favorite_gif_dto(row: &sqlx::postgres::PgRow) -> Result<FavoriteGifDto, AppError> {
    let width_i32: i32 = row.try_get("width")?;
    let height_i32: i32 = row.try_get("height")?;
    Ok(FavoriteGifDto {
        gif_key: row.try_get("gif_key")?,
        title: row.try_get("title")?,
        attachment_id: row.try_get("attachment_id")?,
        gif_url: row.try_get("gif_url")?,
        preview_url: row.try_get("preview_url")?,
        width: u32::try_from(width_i32).unwrap_or(0),
        height: u32::try_from(height_i32).unwrap_or(0),
        content_sha256: row.try_get("content_sha256")?,
        created_at: row.try_get("created_at")?,
    })
}

/// `GET /api/v1/gifs/favorites`
pub async fn list_favorite_gifs(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<FavoriteGifDto>>, AppError> {
    let rows = sqlx::query(
        "SELECT gif_key, title, attachment_id, gif_url, preview_url, width, height, \
                content_sha256, created_at \
         FROM user_favorite_gifs \
         WHERE user_id = $1 \
         ORDER BY created_at DESC, (gif_url <> '') DESC, gif_key ASC \
         LIMIT $2",
    )
    .bind(auth.user_id)
    .bind(MAX_FAVORITE_GIFS_PER_USER)
    .fetch_all(&state.pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut seen_atts: HashSet<Uuid> = HashSet::new();
    let mut seen_shas: HashSet<String> = HashSet::new();

    for row in rows {
        let dto = row_to_favorite_gif_dto(&row)?;
        if seen_keys.contains(&dto.gif_key) {
            continue;
        }
        if !dto.gif_url.is_empty() && seen_urls.contains(&dto.gif_url) {
            continue;
        }
        if let Some(att_id) = dto.attachment_id
            && seen_atts.contains(&att_id)
        {
            continue;
        }
        if let Some(ref sha) = dto.content_sha256
            && !sha.is_empty()
            && seen_shas.contains(sha)
        {
            continue;
        }

        seen_keys.insert(dto.gif_key.clone());
        if !dto.gif_url.is_empty() {
            seen_urls.insert(dto.gif_url.clone());
        }
        if let Some(att_id) = dto.attachment_id {
            seen_atts.insert(att_id);
        }
        if let Some(ref sha) = dto.content_sha256
            && !sha.is_empty()
        {
            seen_shas.insert(sha.clone());
        }
        out.push(dto);
    }

    Ok(Json(out))
}

struct VerifiedGifAttachment {
    storage_rel_path: String,
    original_filename: String,
    size_bytes: i64,
    sha256_hex: String,
    source_gif_key: Option<String>,
    source_gif_url: Option<String>,
}

/// Verifies that an attachment exists, is accessible to `user_id`, and is an `image/gif`.
async fn verify_attachment_access(
    state: &AppState,
    attachment_id: Uuid,
    user_id: Uuid,
) -> Result<VerifiedGifAttachment, AppError> {
    let row = sqlx::query(
        "SELECT a.storage_rel_path, a.original_filename, a.mime_type, a.size_bytes, \
                a.sha256, a.source_gif_key, a.source_gif_url, \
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

    let sha256_raw: Vec<u8> = row.try_get("sha256")?;
    let source_gif_key: Option<String> = row.try_get("source_gif_key")?;
    let source_gif_url: Option<String> = row.try_get("source_gif_url")?;

    Ok(VerifiedGifAttachment {
        storage_rel_path: row.try_get("storage_rel_path")?,
        original_filename: row.try_get("original_filename")?,
        size_bytes: row.try_get("size_bytes")?,
        sha256_hex: hex_encode(&sha256_raw),
        source_gif_key: source_gif_key.filter(|s| !s.trim().is_empty()),
        source_gif_url: source_gif_url.filter(|s| !s.trim().is_empty()),
    })
}

/// `POST /api/v1/gifs/favorites`
pub async fn add_favorite_gif(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiJson(req): ApiJson<AddFavoriteGifRequest>,
) -> Result<(StatusCode, Json<FavoriteGifDto>), AppError> {
    let gif_key = validate_gif_key(&req.gif_key)?;

    let raw_gif_url = req.gif_url.trim();
    let raw_preview_url = req.preview_url.trim();
    if raw_gif_url.len() > MAX_GIF_URL_BYTES || raw_preview_url.len() > MAX_GIF_URL_BYTES {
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

    if req.attachment_id.is_none() && raw_gif_url.is_empty() {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "either attachment_id or gif_url must be provided",
        ));
    }

    let norm_gif_url = if raw_gif_url.is_empty() {
        String::new()
    } else {
        normalize_klipy_url(
            raw_gif_url,
            &state.config.klipy_allowed_hosts,
            state.config.klipy_allow_insecure_http,
        )?
    };
    let norm_preview_url = if raw_preview_url.is_empty() {
        String::new()
    } else {
        normalize_klipy_url(
            raw_preview_url,
            &state.config.klipy_allowed_hosts,
            state.config.klipy_allow_insecure_http,
        )?
    };

    let (mut content_sha256, att_src_key, att_src_url) = if let Some(att_id) = req.attachment_id {
        let info = verify_attachment_access(&state, att_id, auth.user_id).await?;
        (
            Some(info.sha256_hex),
            info.source_gif_key,
            info.source_gif_url,
        )
    } else {
        (None, None, None)
    };

    if content_sha256.is_none() && !norm_gif_url.is_empty() {
        content_sha256 = sqlx::query_scalar::<_, String>(
            "SELECT encode(a.sha256, 'hex') \
             FROM attachments a \
             LEFT JOIN messages m ON m.id = a.message_id \
             WHERE a.source_gif_url = $1 \
               AND EXISTS ( \
                   SELECT 1 FROM chat_members cm \
                   WHERE cm.chat_id = a.chat_id \
                     AND cm.user_id = $2 \
                     AND cm.left_at IS NULL \
               ) \
               AND ( \
                   (a.message_id IS NULL AND a.uploader_id = $2) \
                   OR (a.message_id IS NOT NULL AND m.id IS NOT NULL AND m.deleted_at IS NULL) \
               ) \
             ORDER BY a.created_at DESC \
             LIMIT 1",
        )
        .bind(&norm_gif_url)
        .bind(auth.user_id)
        .fetch_optional(&state.pool)
        .await?;
    }

    let mut tx = state.pool.begin().await?;
    let _locked_user: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(auth.user_id)
        .fetch_one(&mut *tx)
        .await?;

    let existing_key: Option<String> = sqlx::query_scalar(
        "SELECT gif_key \
         FROM user_favorite_gifs \
         WHERE user_id = $1 \
           AND ( \
               gif_key = $2 \
               OR ($3::UUID IS NOT NULL AND attachment_id = $3) \
               OR ($4::TEXT IS NOT NULL AND content_sha256 = $4) \
               OR ($5::TEXT <> '' AND gif_url = $5) \
               OR ($6::TEXT IS NOT NULL AND gif_key = $6) \
               OR ($7::TEXT IS NOT NULL AND gif_url = $7) \
           ) \
         ORDER BY (gif_url <> '') DESC, created_at DESC, gif_key ASC \
         LIMIT 1",
    )
    .bind(auth.user_id)
    .bind(&gif_key)
    .bind(req.attachment_id)
    .bind(content_sha256.as_deref())
    .bind(&norm_gif_url)
    .bind(att_src_key.as_deref())
    .bind(att_src_url.as_deref())
    .fetch_optional(&mut *tx)
    .await?;

    let width_i32 = i32::try_from(req.width).unwrap_or(0);
    let height_i32 = i32::try_from(req.height).unwrap_or(0);

    let effective_gif_url = if !norm_gif_url.is_empty() {
        norm_gif_url.clone()
    } else {
        att_src_url.clone().unwrap_or_default()
    };
    let effective_preview_url = if !norm_preview_url.is_empty() {
        norm_preview_url.clone()
    } else if norm_gif_url.is_empty() && !effective_gif_url.is_empty() {
        effective_gif_url.clone()
    } else {
        String::new()
    };

    let row = if let Some(existing_gif_key) = existing_key {
        sqlx::query(
            "UPDATE user_favorite_gifs \
             SET title = CASE WHEN $3 <> '' AND (gif_key = $9 OR title = '') THEN $3 ELSE title END, \
                 attachment_id = CASE WHEN gif_url <> '' OR $5 <> '' THEN NULL ELSE COALESCE(attachment_id, $4) END, \
                 gif_url = CASE WHEN gif_url <> '' THEN gif_url ELSE $5 END, \
                 preview_url = CASE WHEN preview_url <> '' THEN preview_url ELSE $6 END, \
                 width = CASE WHEN $7 > 0 AND (gif_key = $9 OR width = 0) THEN $7 ELSE width END, \
                 height = CASE WHEN $8 > 0 AND (gif_key = $9 OR height = 0) THEN $8 ELSE height END, \
                 content_sha256 = COALESCE(content_sha256, $10), \
                 created_at = now() \
             WHERE user_id = $1 AND gif_key = $2 \
             RETURNING gif_key, title, attachment_id, gif_url, preview_url, width, height, \
                       content_sha256, created_at",
        )
        .bind(auth.user_id)
        .bind(&existing_gif_key)
        .bind(&title)
        .bind(req.attachment_id)
        .bind(&effective_gif_url)
        .bind(&effective_preview_url)
        .bind(width_i32)
        .bind(height_i32)
        .bind(&gif_key)
        .bind(content_sha256.as_deref())
        .fetch_one(&mut *tx)
        .await?
    } else {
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

        let canonical_key = if gif_key.starts_with("att:") {
            att_src_key
                .as_deref()
                .and_then(|k| validate_gif_key(k).ok())
                .unwrap_or(gif_key)
        } else {
            gif_key
        };

        let insert_attachment_id = if effective_gif_url.is_empty() {
            req.attachment_id
        } else {
            None
        };

        sqlx::query(
            "INSERT INTO user_favorite_gifs \
                (user_id, gif_key, title, attachment_id, gif_url, preview_url, width, height, \
                 content_sha256, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now()) \
             RETURNING gif_key, title, attachment_id, gif_url, preview_url, width, height, \
                       content_sha256, created_at",
        )
        .bind(auth.user_id)
        .bind(&canonical_key)
        .bind(&title)
        .bind(insert_attachment_id)
        .bind(&effective_gif_url)
        .bind(&effective_preview_url)
        .bind(width_i32)
        .bind(height_i32)
        .bind(content_sha256.as_deref())
        .fetch_one(&mut *tx)
        .await?
    };

    let dto = row_to_favorite_gif_dto(&row)?;
    tx.commit().await?;

    Ok((StatusCode::CREATED, Json(dto)))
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

    if let Some(raw_gif_key) = req
        .gif_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = validate_gif_key(raw_gif_key)?;
    }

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

    let (raw_bytes, original_filename, source_gif_key, source_gif_url) = if let Some(src_id) =
        req.attachment_id
    {
        let src_info = verify_attachment_access(&state, src_id, auth.user_id).await?;
        if src_info.size_bytes <= 0 {
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::AttachmentInvalid,
                "source attachment is empty",
            ));
        }
        if src_info.size_bytes as u64 > effective_limit {
            tmp_guard.cleanup().await;
            return Err(AppError::new(
                ErrorCode::PayloadTooLarge,
                "gif exceeds maximum allowed size",
            ));
        }
        let src_full_path = state.config.storage_dir.join(&src_info.storage_rel_path);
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

        let filename = build_gif_filename(req.title.as_deref(), &src_info.original_filename);
        (
            bytes,
            filename,
            src_info.source_gif_key,
            src_info.source_gif_url,
        )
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
        let normalized_url = validated.as_str().to_owned();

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
        let verified_gif_key = state.gifs.lookup_verified_gif_key(&normalized_url);
        (bytes, filename, verified_gif_key, Some(normalized_url))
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
    let sha256_hex = hex_encode(&sha256_bytes);

    let permit =
        acquire_transcode_permit(&state.image_transcode_sem, IMAGE_TRANSCODE_ACQUIRE_TIMEOUT)
            .await?;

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
             size_bytes, storage_rel_path, width, height, thumbhash, sha256, \
             source_gif_key, source_gif_url, orphan_since) \
         VALUES ($1, $2, $3, NULL, 'image', $4, 'image/gif', $5, $6, $7, $8, $9, $10, $11, $12, now()) \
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
    .bind(source_gif_key.as_deref())
    .bind(source_gif_url.as_deref())
    .fetch_one(&state.pool)
    .await;

    let created_at = match insert_res {
        Ok(ts) => ts,
        Err(err) => {
            let _ = tokio::fs::remove_file(&dest_path).await;
            return Err(err.into());
        }
    };

    if let Some(ref norm_url) = source_gif_url {
        sqlx::query(
            "UPDATE user_favorite_gifs \
             SET content_sha256 = $1 \
             WHERE user_id = $2 \
               AND content_sha256 IS NULL \
               AND (gif_url = $3 OR ($4::TEXT IS NOT NULL AND gif_key = $4))",
        )
        .bind(&sha256_hex)
        .bind(auth.user_id)
        .bind(norm_url)
        .bind(source_gif_key.as_deref())
        .execute(&state.pool)
        .await?;
    }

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
            sha256: Some(sha256_hex),
            source_gif_key,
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
        assert_eq!(item.preview_url, "https://static.klipy.com/xs.gif");
        assert_eq!(item.width, 400);
        assert_eq!(item.height, 320);
    }

    #[test]
    fn parse_klipy_preview_falls_back_to_sm_when_xs_missing() {
        let payload = json!({
            "data": {
                "current_page": 1,
                "has_next": false,
                "data": [
                    {
                        "id": "no-xs",
                        "title": "Fallback",
                        "file": {
                            "sm": { "gif": { "url": "https://static.klipy.com/sm.gif", "width": 200, "height": 160 } },
                            "md": { "gif": { "url": "https://static.klipy.com/md.gif", "width": 400, "height": 320 } }
                        }
                    }
                ]
            }
        });

        let parsed = parse_klipy_gif_response(&payload, 1);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].gif_url, "https://static.klipy.com/md.gif");
        assert_eq!(
            parsed.items[0].preview_url,
            "https://static.klipy.com/sm.gif"
        );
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
    fn parse_klipy_gif_caps_has_next_at_max_page() {
        let p99 = json!({
            "data": {
                "current_page": 99,
                "has_next": true,
                "data": []
            }
        });
        let parsed99 = parse_klipy_gif_response(&p99, 99);
        assert!(parsed99.has_next);
        assert_eq!(parsed99.next_page, 100);

        let p100 = json!({
            "data": {
                "current_page": MAX_KLIPY_PAGE,
                "has_next": true,
                "data": []
            }
        });
        let parsed100 = parse_klipy_gif_response(&p100, MAX_KLIPY_PAGE);
        assert!(!parsed100.has_next);
        assert_eq!(parsed100.next_page, MAX_KLIPY_PAGE);

        let p105 = json!({
            "data": {
                "current_page": 105,
                "has_next": true,
                "data": []
            }
        });
        let parsed105 = parse_klipy_gif_response(&p105, MAX_KLIPY_PAGE);
        assert!(!parsed105.has_next);
        assert_eq!(parsed105.next_page, 105);
    }

    #[test]
    fn proxy_cache_evicts_expired_entries_and_serves_fresh_entries() {
        let state = GifState::new().expect("create gif state");
        let fresh_url = "https://static.klipy.com/fresh.gif";
        let expired_url = "https://static.klipy.com/expired.gif";

        state.put_cached_proxy(
            fresh_url.to_owned(),
            b"GIF89a-fresh".to_vec(),
            "image/gif".to_owned(),
        );
        assert_eq!(
            state.get_cached_proxy(fresh_url),
            Some((b"GIF89a-fresh".to_vec(), "image/gif".to_owned()))
        );

        if let Some(expired_at) =
            Instant::now().checked_sub(GIF_PROXY_CACHE_TTL + Duration::from_secs(1))
        {
            state
                .proxy_cache
                .write()
                .expect("write proxy cache")
                .insert(
                    expired_url.to_owned(),
                    CachedProxyBytes {
                        bytes: b"GIF89a-old".to_vec(),
                        content_type: "image/gif".to_owned(),
                        inserted_at: expired_at,
                    },
                );
            assert!(state.get_cached_proxy(expired_url).is_none());
            assert!(
                !state
                    .proxy_cache
                    .read()
                    .expect("read proxy cache")
                    .contains_key(expired_url),
                "expired proxy entry should be evicted from cache"
            );
        } else {
            // Fallback for freshly booted hosts where monotonic uptime < GIF_PROXY_CACHE_TTL.
            let short_ttl = Duration::from_millis(5);
            state.put_cached_proxy(
                expired_url.to_owned(),
                b"GIF89a-old".to_vec(),
                "image/gif".to_owned(),
            );
            std::thread::sleep(Duration::from_millis(15));
            assert!(
                state
                    .get_cached_proxy_with_ttl(expired_url, short_ttl)
                    .is_none()
            );
            assert!(
                !state
                    .proxy_cache
                    .read()
                    .expect("read proxy cache")
                    .contains_key(expired_url),
                "expired proxy entry should be evicted from cache"
            );
        }
    }
}
