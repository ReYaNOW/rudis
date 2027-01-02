//! SSRF-hardened OpenGraph link preview endpoint (`POST /api/v1/link-previews`)
//! with PostgreSQL caching, global concurrency limiting, and in-flight deduplication.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use rudis_proto::{ErrorCode, LinkPreviewBatchRequest, LinkPreviewBatchResponse, LinkPreviewDto};
use sqlx::Row;
use tokio::sync::{Semaphore, watch};
use url::{Host, Url};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{ApiJson, AppError, AuthUser, ClientIp};
use crate::config::sha256_bytes;

/// Maximum number of URLs accepted in a single batch request.
pub const MAX_BATCH_URLS: usize = 5;
/// Maximum accepted URL length in bytes.
pub const MAX_URL_LEN: usize = 2048;
/// Maximum number of concurrent outbound preview fetches across the server.
pub const LINK_PREVIEW_CONCURRENCY: usize = 8;
/// Maximum number of manual HTTP redirect hops allowed.
const MAX_REDIRECTS: usize = 3;
/// Maximum HTML response body read per URL (256 KiB).
const MAX_HTML_BYTES: usize = 256 * 1024;
/// DNS lookup timeout per hop.
const DNS_TIMEOUT: Duration = Duration::from_secs(2);
/// TCP/TLS connect timeout per hop.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Total end-to-end deadline for fetching and reading one URL.
const TOTAL_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-user and per-IP rate limit for `POST /api/v1/link-previews` (requests per minute).
const LINK_PREVIEW_RPM: usize = 20;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const RATE_MAX_KEYS: usize = 10_000;

const MAX_SITE_NAME_CHARS: usize = 64;
const MAX_TITLE_CHARS: usize = 140;
const MAX_DESCRIPTION_CHARS: usize = 240;

const USER_AGENT: &str = "RudisLinkPreview/1.0";

/// Parsed OpenGraph / HTML title metadata for a fetched page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPreview {
    pub site_name: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
}

type InFlightTx = watch::Sender<Option<Option<ParsedPreview>>>;

/// Shared concurrency, deduplication, and rate-limit state for link previews.
#[derive(Debug)]
pub struct LinkPreviewState {
    semaphore: Arc<Semaphore>,
    in_flight: Mutex<HashMap<String, InFlightTx>>,
    user_rate: Mutex<HashMap<Uuid, VecDeque<Instant>>>,
    ip_rate: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl Default for LinkPreviewState {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkPreviewState {
    /// Creates a new [`LinkPreviewState`] with default concurrency and rate limits.
    #[must_use]
    pub fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(LINK_PREVIEW_CONCURRENCY)),
            in_flight: Mutex::new(HashMap::new()),
            user_rate: Mutex::new(HashMap::new()),
            ip_rate: Mutex::new(HashMap::new()),
        }
    }

    fn check_rate_limit(&self, user_id: Uuid, ip: IpAddr) -> Result<(), AppError> {
        let now = Instant::now();
        let user_ok = check_sliding_window(&self.user_rate, user_id, now);
        let ip_ok = check_sliding_window(&self.ip_rate, ip, now);
        if user_ok && ip_ok {
            Ok(())
        } else {
            Err(AppError::new(
                ErrorCode::RateLimited,
                "too many link preview requests; please retry shortly",
            ))
        }
    }
}

fn check_sliding_window<K: Eq + std::hash::Hash + Copy>(
    map_lock: &Mutex<HashMap<K, VecDeque<Instant>>>,
    key: K,
    now: Instant,
) -> bool {
    check_sliding_window_with_limits(map_lock, key, now, RATE_MAX_KEYS, LINK_PREVIEW_RPM)
}

fn check_sliding_window_with_limits<K: Eq + std::hash::Hash + Copy>(
    map_lock: &Mutex<HashMap<K, VecDeque<Instant>>>,
    key: K,
    now: Instant,
    max_keys: usize,
    max_rpm: usize,
) -> bool {
    let Ok(mut map) = map_lock.lock() else {
        return true;
    };
    if !map.contains_key(&key) && map.len() >= max_keys {
        map.retain(|_, q| {
            while let Some(&front) = q.front() {
                if now.saturating_duration_since(front) >= RATE_WINDOW {
                    q.pop_front();
                } else {
                    break;
                }
            }
            !q.is_empty()
        });
        if map.len() >= max_keys {
            // Evict the oldest non-rate-limited key so key-flooding cannot reset
            // already-blocked keys. If every tracked key is saturated, fail closed
            // for the new key rather than clearing the map or growing unboundedly.
            let victim = map
                .iter()
                .filter(|(_, q)| q.len() < max_rpm)
                .min_by_key(|(_, q)| (q.front().copied(), q.len()))
                .map(|(&k, _)| k);
            if let Some(victim_key) = victim {
                map.remove(&victim_key);
            } else {
                return false;
            }
        }
    }
    let q = map.entry(key).or_default();
    while let Some(&front) = q.front() {
        if now.saturating_duration_since(front) >= RATE_WINDOW {
            q.pop_front();
        } else {
            break;
        }
    }
    if q.len() >= max_rpm {
        return false;
    }
    q.push_back(now);
    true
}

struct InFlightGuard<'a> {
    map: &'a Mutex<HashMap<String, InFlightTx>>,
    key: String,
    tx: InFlightTx,
    completed: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.tx.send(Some(None));
        }
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.key);
        }
    }
}

/// `POST /api/v1/link-previews` — resolves OpenGraph previews for up to 5 URLs.
pub async fn fetch_link_previews(
    State(state): State<AppState>,
    ClientIp(client_ip): ClientIp,
    auth: AuthUser,
    ApiJson(req): ApiJson<LinkPreviewBatchRequest>,
) -> Result<Json<LinkPreviewBatchResponse>, AppError> {
    state
        .link_previews
        .check_rate_limit(auth.user_id, client_ip)?;

    if req.urls.is_empty() {
        return Ok(Json(LinkPreviewBatchResponse {
            previews: Vec::new(),
        }));
    }
    if req.urls.len() > MAX_BATCH_URLS {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            format!("at most {MAX_BATCH_URLS} URLs are allowed per request"),
        ));
    }

    let targets = group_batch_targets(req.urls);

    let mut previews = Vec::new();
    for target in targets {
        if let Some(parsed) =
            resolve_single_preview(&state, &target.normalized, &target.url_hash).await?
        {
            for requested_url in target.requested_urls {
                previews.push(LinkPreviewDto {
                    url: requested_url,
                    site_name: parsed.site_name.clone(),
                    title: parsed.title.clone(),
                    description: parsed.description.clone(),
                });
            }
        }
    }

    Ok(Json(LinkPreviewBatchResponse { previews }))
}

struct PreviewBatchTarget {
    requested_urls: Vec<String>,
    normalized: Url,
    url_hash: String,
}

fn group_batch_targets(raw_urls: Vec<String>) -> Vec<PreviewBatchTarget> {
    let mut index_by_hash: HashMap<String, usize> = HashMap::with_capacity(raw_urls.len());
    let mut targets: Vec<PreviewBatchTarget> = Vec::with_capacity(raw_urls.len());
    for raw in raw_urls {
        let trimmed = raw.trim();
        let Some(normalized) = validate_and_normalize_url(trimmed) else {
            continue;
        };
        let url_hash = sha256_hex(normalized.as_str());
        if let Some(&idx) = index_by_hash.get(&url_hash) {
            let entry = &mut targets[idx];
            if !entry.requested_urls.iter().any(|u| u == trimmed) {
                entry.requested_urls.push(trimmed.to_owned());
            }
        } else {
            let idx = targets.len();
            index_by_hash.insert(url_hash.clone(), idx);
            targets.push(PreviewBatchTarget {
                requested_urls: vec![trimmed.to_owned()],
                normalized,
                url_hash,
            });
        }
    }
    targets
}

enum CacheLookup {
    Hit(Option<ParsedPreview>),
    Miss,
}

async fn lookup_cached_preview(
    pool: &sqlx::PgPool,
    url_hash: &str,
) -> Result<CacheLookup, AppError> {
    let row = sqlx::query(
        "SELECT status, site_name, title, description \
         FROM link_previews \
         WHERE url_hash = $1 AND expires_at > now()",
    )
    .bind(url_hash)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(CacheLookup::Miss);
    };

    let status: String = row.try_get("status")?;
    if status != "ok" {
        return Ok(CacheLookup::Hit(None));
    }
    let site_name: Option<String> = row.try_get("site_name")?;
    let title: Option<String> = row.try_get("title")?;
    let description: Option<String> = row.try_get("description")?;
    if title.is_none() && description.is_none() {
        return Ok(CacheLookup::Hit(None));
    }
    Ok(CacheLookup::Hit(Some(ParsedPreview {
        site_name,
        title,
        description,
    })))
}

async fn store_cached_preview(
    pool: &sqlx::PgPool,
    url_hash: &str,
    normalized_url: &str,
    parsed: Option<&ParsedPreview>,
) -> Result<(), AppError> {
    match parsed {
        Some(p) => {
            sqlx::query(
                "INSERT INTO link_previews \
                 (url_hash, url, status, site_name, title, description, fetched_at, expires_at) \
                 VALUES ($1, $2, 'ok', $3, $4, $5, now(), now() + interval '24 hours') \
                 ON CONFLICT (url_hash) DO UPDATE \
                 SET url = EXCLUDED.url, \
                     status = 'ok', \
                     site_name = EXCLUDED.site_name, \
                     title = EXCLUDED.title, \
                     description = EXCLUDED.description, \
                     fetched_at = now(), \
                     expires_at = now() + interval '24 hours'",
            )
            .bind(url_hash)
            .bind(normalized_url)
            .bind(p.site_name.as_deref())
            .bind(p.title.as_deref())
            .bind(p.description.as_deref())
            .execute(pool)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO link_previews \
                 (url_hash, url, status, site_name, title, description, fetched_at, expires_at) \
                 VALUES ($1, $2, 'failed', NULL, NULL, NULL, now(), now() + interval '1 hour') \
                 ON CONFLICT (url_hash) DO UPDATE \
                 SET url = EXCLUDED.url, \
                     status = 'failed', \
                     site_name = NULL, \
                     title = NULL, \
                     description = NULL, \
                     fetched_at = now(), \
                     expires_at = now() + interval '1 hour'",
            )
            .bind(url_hash)
            .bind(normalized_url)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

async fn resolve_single_preview(
    state: &AppState,
    normalized: &Url,
    url_hash: &str,
) -> Result<Option<ParsedPreview>, AppError> {
    if let CacheLookup::Hit(cached) = lookup_cached_preview(&state.pool, url_hash).await? {
        return Ok(cached);
    }

    // Deduplicate concurrent fetches for the same URL hash.
    enum FlightRole<'a> {
        Leader(InFlightGuard<'a>),
        Follower(watch::Receiver<Option<Option<ParsedPreview>>>),
    }

    let role = {
        let Ok(mut map) = state.link_previews.in_flight.lock() else {
            return Ok(None);
        };
        if let Some(existing_tx) = map.get(url_hash) {
            FlightRole::Follower(existing_tx.subscribe())
        } else {
            let (tx, _rx) = watch::channel(None);
            map.insert(url_hash.to_owned(), tx.clone());
            FlightRole::Leader(InFlightGuard {
                map: &state.link_previews.in_flight,
                key: url_hash.to_owned(),
                tx,
                completed: false,
            })
        }
    };

    match role {
        FlightRole::Follower(mut rx) => {
            if rx.wait_for(|v| v.is_some()).await.is_ok() {
                let value = rx.borrow().clone().flatten();
                Ok(value)
            } else {
                Ok(None)
            }
        }
        FlightRole::Leader(mut guard) => {
            let Ok(_permit) = state.link_previews.semaphore.acquire().await else {
                return Ok(None);
            };

            // Re-check cache in case a previous leader committed just before we registered.
            if let CacheLookup::Hit(cached) = lookup_cached_preview(&state.pool, url_hash).await? {
                guard.completed = true;
                let _ = guard.tx.send(Some(cached.clone()));
                return Ok(cached);
            }

            let fetched = fetch_and_parse_url(normalized.clone()).await;
            let _ =
                store_cached_preview(&state.pool, url_hash, normalized.as_str(), fetched.as_ref())
                    .await;

            guard.completed = true;
            let _ = guard.tx.send(Some(fetched.clone()));
            Ok(fetched)
        }
    }
}

/// Validates and normalizes an outbound URL candidate for link preview fetching.
///
/// Rejects non-HTTP(S) schemes, credentials/userinfo, non-standard ports,
/// oversized URLs, `localhost`, and non-public literal IP addresses.
#[must_use]
pub fn validate_and_normalize_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_LEN {
        return None;
    }

    let mut url = Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if !matches!(url.port(), None | Some(80) | Some(443)) {
        return None;
    }

    match url.host()? {
        Host::Domain(domain) => {
            if domain.is_empty()
                || domain.eq_ignore_ascii_case("localhost")
                || domain.to_ascii_lowercase().ends_with(".localhost")
            {
                return None;
            }
        }
        Host::Ipv4(v4) => {
            if !is_public_ip(IpAddr::V4(v4)) {
                return None;
            }
        }
        Host::Ipv6(v6) => {
            if !is_public_ip(IpAddr::V6(v6)) {
                return None;
            }
        }
    }

    url.set_fragment(None);
    Some(url)
}

/// Returns `true` strictly for globally routable public unicast IP addresses.
///
/// Normalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) before checking.
#[must_use]
pub const fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

const fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _d] = v4.octets();
    if a == 0 {
        // 0.0.0.0/8 (unspecified / current network)
        return false;
    }
    if a == 10 {
        // 10.0.0.0/8 (RFC 1918 private)
        return false;
    }
    if a == 100 && matches!(b, 64..=127) {
        // 100.64.0.0/10 (RFC 6598 CGNAT)
        return false;
    }
    if a == 127 {
        // 127.0.0.0/8 (loopback)
        return false;
    }
    if a == 169 && b == 254 {
        // 169.254.0.0/16 (link-local / cloud metadata)
        return false;
    }
    if a == 172 && matches!(b, 16..=31) {
        // 172.16.0.0/12 (RFC 1918 private)
        return false;
    }
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        // 192.0.0.0/24 (IETF protocol assignments) & 192.0.2.0/24 (TEST-NET-1)
        return false;
    }
    if a == 192 && b == 168 {
        // 192.168.0.0/16 (RFC 1918 private)
        return false;
    }
    if a == 198 && (b == 18 || b == 19) {
        // 198.18.0.0/15 (benchmarking)
        return false;
    }
    if a == 198 && b == 51 && c == 100 {
        // 198.51.100.0/24 (TEST-NET-2)
        return false;
    }
    if a == 203 && b == 0 && c == 113 {
        // 203.0.113.0/24 (TEST-NET-3)
        return false;
    }
    if a >= 224 {
        // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved / broadcast)
        return false;
    }
    true
}

const fn is_public_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }

    let seg = v6.segments();
    // Unspecified (::), loopback (::1), and deprecated IPv4-compatible (::/96).
    if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
        return false;
    }
    // Unique Local Addresses (fc00::/7).
    if (seg[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // Link-local unicast (fe80::/10) and deprecated site-local (fec0::/10).
    if (seg[0] & 0xffc0) == 0xfe80 || (seg[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // Multicast (ff00::/8).
    if (seg[0] & 0xff00) == 0xff00 {
        return false;
    }
    // Documentation (2001:db8::/32).
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    // NAT64 well-known prefix (64:ff9b::/96).
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        return false;
    }
    // NAT64 local-use prefix (64:ff9b:1::/48).
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 {
        return false;
    }
    // Discard-only prefix (100::/64).
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return false;
    }
    true
}

async fn fetch_and_parse_url(initial_url: Url) -> Option<ParsedPreview> {
    tokio::time::timeout(TOTAL_FETCH_TIMEOUT, fetch_and_parse_url_inner(initial_url))
        .await
        .ok()
        .flatten()
}

async fn fetch_and_parse_url_inner(mut current_url: Url) -> Option<ParsedPreview> {
    for hop in 0..=MAX_REDIRECTS {
        let port = current_url.port_or_known_default().unwrap_or(443);
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TOTAL_FETCH_TIMEOUT)
            .user_agent(USER_AGENT);

        match current_url.host()? {
            Host::Domain(domain) => {
                let domain_owned = domain.to_owned();
                let resolved: Vec<SocketAddr> = tokio::time::timeout(
                    DNS_TIMEOUT,
                    tokio::net::lookup_host((domain_owned.as_str(), port)),
                )
                .await
                .ok()?
                .ok()?
                .collect();

                if resolved.is_empty() || !resolved.iter().all(|addr| is_public_ip(addr.ip())) {
                    return None;
                }
                builder = builder.resolve_to_addrs(&domain_owned, &resolved);
            }
            Host::Ipv4(v4) => {
                if !is_public_ip(IpAddr::V4(v4)) {
                    return None;
                }
            }
            Host::Ipv6(v6) => {
                if !is_public_ip(IpAddr::V6(v6)) {
                    return None;
                }
            }
        }

        let client = builder.build().ok()?;
        let mut resp = client.get(current_url.clone()).send().await.ok()?;
        let status = resp.status();

        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return None;
            }
            let location = resp.headers().get(LOCATION)?.to_str().ok()?;
            let joined = current_url.join(location).ok()?;
            current_url = validate_and_normalize_url(joined.as_str())?;
            continue;
        }

        if !status.is_success() {
            return None;
        }

        let content_type = resp.headers().get(CONTENT_TYPE)?.to_str().ok()?;
        let media_type = content_type.split(';').next().map_or("", str::trim);
        if !media_type.eq_ignore_ascii_case("text/html")
            && !media_type.eq_ignore_ascii_case("application/xhtml+xml")
        {
            return None;
        }

        let mut buf = Vec::with_capacity(16 * 1024);
        while let Some(chunk) = resp.chunk().await.ok()? {
            let remaining = MAX_HTML_BYTES.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= MAX_HTML_BYTES {
                break;
            }
        }

        let html = String::from_utf8_lossy(&buf);
        return parse_html_preview(&html, current_url.as_str());
    }

    None
}

#[derive(Default)]
struct MetaAcc {
    og_title: Option<String>,
    twitter_title: Option<String>,
    og_description: Option<String>,
    twitter_description: Option<String>,
    meta_description: Option<String>,
    og_site_name: Option<String>,
}

/// Extracts OpenGraph / Twitter / HTML title metadata from an HTML document.
#[must_use]
pub fn parse_html_preview(html: &str, _url: &str) -> Option<ParsedPreview> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut meta = MetaAcc::default();
    let mut html_title: Option<String> = None;
    let mut no_closing_title = false;
    let mut i = 0usize;

    while i < len {
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel_lt;

        if bytes[i..].starts_with(b"<!--") {
            if let Some(rel_end) = find_bytes(&bytes[i + 4..], b"-->") {
                i += 4 + rel_end + 3;
                continue;
            }
            break;
        }

        if starts_with_ascii_tag(&bytes[i..], b"meta") {
            let tag_start = i + 5;
            let Some(tag_end) = find_tag_end(bytes, tag_start) else {
                break;
            };
            parse_meta_attrs(&html[tag_start..tag_end], &mut meta);
            i = tag_end + 1;
            continue;
        }

        if html_title.is_none() && !no_closing_title && starts_with_ascii_tag(&bytes[i..], b"title")
        {
            let tag_start = i + 6;
            let Some(open_end) = find_tag_end(bytes, tag_start) else {
                break;
            };
            let content_start = open_end + 1;
            if let Some(rel_close) =
                find_ascii_case_insensitive(&bytes[content_start..], b"</title")
            {
                let raw_title = &html[content_start..content_start + rel_close];
                let cleaned = clean_text(raw_title);
                if !cleaned.is_empty() {
                    html_title = Some(cleaned);
                }
                i = content_start + rel_close + 7;
                continue;
            }
            no_closing_title = true;
            i = content_start;
            continue;
        }

        i += 1;
    }

    let title = meta
        .og_title
        .or(meta.twitter_title)
        .or(html_title)
        .and_then(|s| truncate_chars(&s, MAX_TITLE_CHARS));
    let description = meta
        .og_description
        .or(meta.twitter_description)
        .or(meta.meta_description)
        .and_then(|s| truncate_chars(&s, MAX_DESCRIPTION_CHARS));
    let site_name = meta
        .og_site_name
        .and_then(|s| truncate_chars(&s, MAX_SITE_NAME_CHARS));

    if title.is_none() && description.is_none() {
        return None;
    }

    Some(ParsedPreview {
        site_name,
        title,
        description,
    })
}

fn starts_with_ascii_tag(slice: &[u8], tag: &[u8]) -> bool {
    let end = 1 + tag.len();
    if slice.len() <= end || slice[0] != b'<' {
        return false;
    }
    if !slice[1..end].eq_ignore_ascii_case(tag) {
        return false;
    }
    matches!(slice[end], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>')
}

fn find_tag_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn parse_meta_attrs(attrs: &str, meta: &mut MetaAcc) {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut key_prop: Option<String> = None;
    let mut key_name: Option<String> = None;
    let mut content: Option<String> = None;

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let attr_name = &attrs[name_start..i];

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        let attr_val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != q {
                i += 1;
            }
            let val = &attrs[val_start..i];
            if i < len {
                i += 1;
            }
            val
        } else {
            let val_start = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
                i += 1;
            }
            &attrs[val_start..i]
        };

        if attr_name.eq_ignore_ascii_case("property") {
            key_prop = Some(attr_val.trim().to_ascii_lowercase());
        } else if attr_name.eq_ignore_ascii_case("name") {
            key_name = Some(attr_val.trim().to_ascii_lowercase());
        } else if attr_name.eq_ignore_ascii_case("content") {
            content = Some(clean_text(attr_val));
        }
    }

    let Some(val) = content.filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(key) = key_prop.or(key_name) else {
        return;
    };

    match key.as_str() {
        "og:title" if meta.og_title.is_none() => meta.og_title = Some(val),
        "twitter:title" if meta.twitter_title.is_none() => meta.twitter_title = Some(val),
        "og:description" if meta.og_description.is_none() => meta.og_description = Some(val),
        "twitter:description" if meta.twitter_description.is_none() => {
            meta.twitter_description = Some(val);
        }
        "description" if meta.meta_description.is_none() => meta.meta_description = Some(val),
        "og:site_name" if meta.og_site_name.is_none() => meta.og_site_name = Some(val),
        _ => {}
    }
}

fn clean_text(raw: &str) -> String {
    let decoded = decode_html_entities(raw);
    let mut out = String::with_capacity(decoded.len());
    for word in decoded.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp
            .as_bytes()
            .iter()
            .take(13)
            .position(|&b| b == b';')
        {
            let entity = &after_amp[..semi_idx];
            if let Some(decoded_char) = decode_single_entity(entity) {
                out.push(decoded_char);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" | "AMP" => Some('&'),
        "lt" | "LT" => Some('<'),
        "gt" | "GT" => Some('>'),
        "quot" | "QUOT" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let num = entity.strip_prefix('#')?;
            let codepoint =
                if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    num.parse::<u32>().ok()?
                };
            if codepoint == 0 {
                return None;
            }
            char::from_u32(codepoint)
        }
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(max_chars).collect();
    let final_trimmed = truncated.trim();
    if final_trimmed.is_empty() {
        None
    } else {
        Some(final_trimmed.to_owned())
    }
}

fn sha256_hex(input: &str) -> String {
    let bytes = sha256_bytes(input);
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_public_ip_rejects_private_special_and_mapped_ranges() {
        let non_public = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::1",
        ];
        for raw in non_public {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_public_ip(ip), "expected non-public IP: {raw}");
        }

        let public = [
            "93.184.216.34",
            "1.1.1.1",
            "8.8.8.8",
            "172.32.0.1",
            "100.63.255.255",
            "2606:2800:220:1::",
            "::ffff:93.184.216.34",
        ];
        for raw in public {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_public_ip(ip), "expected public IP: {raw}");
        }
    }

    #[test]
    fn validate_url_rejects_disallowed_schemes_userinfo_ports_and_local_hosts() {
        assert!(validate_and_normalize_url("https://example.com/path?a=1#frag").is_some());
        assert!(validate_and_normalize_url("http://example.com:80/test").is_some());
        assert!(validate_and_normalize_url("https://example.com:443/test").is_some());

        let rejected = [
            "",
            "   ",
            "file:///etc/passwd",
            "ftp://example.com/file",
            "javascript:alert(1)",
            "http://user:pass@example.com/",
            "https://user@example.com/",
            "http://example.com:8080/",
            "http://127.0.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://localhost/",
            "http://sub.localhost/",
        ];
        for raw in rejected {
            assert!(
                validate_and_normalize_url(raw).is_none(),
                "expected URL to be rejected: {raw}"
            );
        }

        let oversized = format!("https://example.com/{}", "a".repeat(MAX_URL_LEN));
        assert!(validate_and_normalize_url(&oversized).is_none());
    }

    #[test]
    fn parse_html_preview_handles_og_fallback_entities_attr_order_and_utf8_truncation() {
        let html = r#"
            <!doctype html>
            <html>
            <head>
                <!-- <meta property="og:title" content="Ignored Comment"> -->
                <title>Fallback Title</title>
                <meta content="Example &amp; Co &#39;Site&#39;" property="og:site_name" />
                <meta content="Hello &lt;World&gt; &quot;OG&quot; &#x2014; Test" property='og:title'>
                <meta name="description" content="   Multi   line
                    description &nbsp; here   ">
            </head>
            <body></body>
            </html>
        "#;
        let parsed = parse_html_preview(html, "https://example.com").unwrap();
        assert_eq!(parsed.site_name.as_deref(), Some("Example & Co 'Site'"));
        assert_eq!(
            parsed.title.as_deref(),
            Some("Hello <World> \"OG\" \u{2014} Test")
        );
        assert_eq!(
            parsed.description.as_deref(),
            Some("Multi line description here")
        );

        // Fallback to <title> when no og:title / twitter:title.
        let title_only = "<html><head><TITLE>  Только &amp; Заголовок  </TITLE></head></html>";
        let fallback = parse_html_preview(title_only, "https://example.com").unwrap();
        assert_eq!(fallback.title.as_deref(), Some("Только & Заголовок"));
        assert_eq!(fallback.description, None);
        assert_eq!(fallback.site_name, None);

        // Long Cyrillic truncation stays valid UTF-8 and respects char caps.
        let long_title = "Ж".repeat(200);
        let long_desc = "Я".repeat(300);
        let long_site = "Б".repeat(100);
        let long_html = format!(
            r#"<meta property="og:site_name" content="{long_site}"><meta property="og:title" content="{long_title}"><meta property="og:description" content="{long_desc}">"#
        );
        let truncated = parse_html_preview(&long_html, "https://example.com").unwrap();
        assert_eq!(
            truncated.site_name.as_deref().map(|s| s.chars().count()),
            Some(MAX_SITE_NAME_CHARS)
        );
        assert_eq!(
            truncated.title.as_deref().map(|s| s.chars().count()),
            Some(MAX_TITLE_CHARS)
        );
        assert_eq!(
            truncated.description.as_deref().map(|s| s.chars().count()),
            Some(MAX_DESCRIPTION_CHARS)
        );

        // Empty or metadata-free HTML returns None.
        assert!(parse_html_preview("", "https://example.com").is_none());
        assert!(
            parse_html_preview("<html><body>No head</body></html>", "https://example.com")
                .is_none()
        );
    }

    #[test]
    fn html_parsing_and_entity_decoding_stay_linear_on_pathological_inputs() {
        let many_amps = "&".repeat(100_000);
        let decoded = decode_html_entities(&many_amps);
        assert_eq!(decoded.len(), 100_000);

        let unclosed_titles = "<title>".repeat(10_000);
        assert!(parse_html_preview(&unclosed_titles, "https://example.com").is_none());

        let with_meta =
            format!("{unclosed_titles}<meta property=\"og:title\" content=\"Recovered\">");
        let parsed = parse_html_preview(&with_meta, "https://example.com").unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Recovered"));
    }

    #[test]
    fn group_batch_targets_preserves_distinct_fragments_under_single_fetch() {
        let targets = group_batch_targets(vec![
            "https://example.com/page#one".to_owned(),
            "https://example.com/page#two".to_owned(),
            "https://example.com/page#one".to_owned(),
            "https://example.com/other".to_owned(),
        ]);
        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets[0].requested_urls,
            vec![
                "https://example.com/page#one".to_owned(),
                "https://example.com/page#two".to_owned(),
            ]
        );
        assert_eq!(
            targets[1].requested_urls,
            vec!["https://example.com/other".to_owned()]
        );
    }

    #[test]
    fn sliding_window_evicts_oldest_unblocked_without_resetting_blocked_keys() {
        let map: Mutex<HashMap<u32, VecDeque<Instant>>> = Mutex::new(HashMap::new());
        let base = Instant::now();
        let max_keys = 8;
        let max_rpm = 3;

        // Exhaust k0 = 0.
        for _ in 0..max_rpm {
            assert!(check_sliding_window_with_limits(
                &map, 0, base, max_keys, max_rpm
            ));
        }
        assert!(
            !check_sliding_window_with_limits(&map, 0, base, max_keys, max_rpm),
            "k0 must be blocked once it hits max_rpm"
        );

        // Fill up to max_keys and then flood with 16 more distinct fresh keys.
        for k in 1u32..24 {
            let ts = base + Duration::from_millis(u64::from(k));
            assert!(check_sliding_window_with_limits(
                &map, k, ts, max_keys, max_rpm
            ));
        }

        // k0 must still be blocked and map size must remain bounded by max_keys.
        let check_ts = base + Duration::from_millis(25);
        assert!(
            !check_sliding_window_with_limits(&map, 0, check_ts, max_keys, max_rpm),
            "key flood past max_keys must not clear or reset blocked key k0"
        );
        assert!(map.lock().unwrap().len() <= max_keys);

        // Once the rate window expires, k0 is allowed again.
        assert!(check_sliding_window_with_limits(
            &map,
            0,
            base + RATE_WINDOW,
            max_keys,
            max_rpm,
        ));
    }

    #[test]
    fn sliding_window_fails_closed_when_all_keys_are_blocked() {
        let map: Mutex<HashMap<u32, VecDeque<Instant>>> = Mutex::new(HashMap::new());
        let base = Instant::now();
        let max_keys = 4;
        let max_rpm = 2;

        for k in 0u32..4 {
            for _ in 0..max_rpm {
                assert!(check_sliding_window_with_limits(
                    &map, k, base, max_keys, max_rpm
                ));
            }
            assert!(!check_sliding_window_with_limits(
                &map, k, base, max_keys, max_rpm
            ));
        }

        // All tracked keys are saturated: a new key must be rejected without evicting any blocked key.
        assert!(!check_sliding_window_with_limits(
            &map, 99, base, max_keys, max_rpm
        ));
        assert_eq!(map.lock().unwrap().len(), max_keys);
        assert!(!check_sliding_window_with_limits(
            &map, 0, base, max_keys, max_rpm
        ));
    }
}
