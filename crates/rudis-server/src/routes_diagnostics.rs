//! Client diagnostic report ingestion (`POST /api/v1/diagnostics/report`),
//! admin listing/detail endpoints (`GET /api/v1/admin/diagnostics`,
//! `GET /api/v1/admin/diagnostics/{id}`), server-side secret redaction,
//! and 30-day retention pruning.

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::{Duration, Utc};
use rudis_proto::{
    AdminDiagnosticReportDetailDto, AdminDiagnosticReportSummaryDto,
    AdminDiagnosticReportsResponse, DiagnosticReportKind, DiagnosticReportRequest,
    DiagnosticReportResponse, ErrorCode, MAX_TELEMETRY_META_LEN, MAX_TELEMETRY_OS_VERSION_LEN,
    validate_diagnostic_report,
};
use serde::Deserialize;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AdminUser, ApiJson, AppError, AuthUser, UserRateScope};

/// Strict HTTP body limit for `POST /api/v1/diagnostics/report` (256 KiB).
pub const MAX_DIAGNOSTIC_REPORT_BODY_BYTES: usize = 256 * 1024;

const DEFAULT_DIAGNOSTICS_WINDOW_HOURS: i64 = 168;
const MIN_DIAGNOSTICS_WINDOW_HOURS: i64 = 1;
const MAX_DIAGNOSTICS_WINDOW_HOURS: i64 = 720;
const DEFAULT_DIAGNOSTICS_LIMIT: i64 = 50;
const MIN_DIAGNOSTICS_LIMIT: i64 = 1;
const MAX_DIAGNOSTICS_LIMIT: i64 = 200;

const REDACTED: &str = "[REDACTED]";

/// Secret key names matched case-insensitively before `=` or `:`.
/// Ordered longest-first so compound names match before shorter suffixes.
const SECRET_KEYS: [&str; 10] = [
    "rudis_master_secret",
    "livekit_api_secret",
    "refresh_token",
    "access_token",
    "authorization",
    "password",
    "api_key",
    "secret",
    "ticket",
    "token",
];

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AdminDiagnosticReportsQuery {
    #[serde(default)]
    pub hours: Option<i64>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub user_id: Option<Uuid>,
    #[serde(default)]
    pub call_id: Option<Uuid>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub cursor: Option<i64>,
}

/// Redacts credentials, tokens, JWTs, tickets, and secrets from diagnostic text
/// (`Bearer ...`, `eyJ...`, `refresh_token`, `access_token`, `token`, `password`, `ticket`,
/// `secret`, `authorization`, `api_key`, `RUDIS_MASTER_SECRET`).
#[must_use]
pub fn sanitize_diagnostic_text(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if let Some(next_i) = try_redact_key_value(input, i, &mut out) {
            i = next_i;
            continue;
        }
        if let Some(next_i) = try_redact_bearer(input, i, &mut out) {
            i = next_i;
            continue;
        }
        if let Some(next_i) = try_redact_jwt(input, i, &mut out) {
            i = next_i;
            continue;
        }

        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

/// Sanitizes a text value and clamps it to at most `max_chars` Unicode scalar values.
#[must_use]
pub(crate) fn sanitize_diagnostic_bounded(input: &str, max_chars: usize) -> String {
    sanitize_diagnostic_text(input)
        .chars()
        .take(max_chars)
        .collect()
}

/// Recursively sanitizes all string values and object keys inside a JSON value
/// and replaces values under sensitive object keys with `"[REDACTED]"`.
#[must_use]
pub fn sanitize_diagnostic_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(sanitize_diagnostic_text(&s)),
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(sanitize_diagnostic_json).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let sensitive = is_sensitive_json_key(&k);
                let clean_key = sanitize_diagnostic_text(&k);
                let cleaned = if sensitive || is_sensitive_json_key(&clean_key) {
                    serde_json::Value::String(REDACTED.to_owned())
                } else {
                    sanitize_diagnostic_json(v)
                };
                out.insert(clean_key, cleaned);
            }
            serde_json::Value::Object(out)
        }
        other => other,
    }
}

fn is_sensitive_json_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    let head = lower
        .split(['=', ':'])
        .next()
        .unwrap_or(&lower)
        .trim()
        .trim_matches(['"', '\'']);
    SECRET_KEYS.iter().any(|&secret| {
        if secret == "token" {
            head == "token" || head.ends_with("_token") || head.ends_with("-token")
        } else {
            lower.contains(secret)
        }
    })
}

fn escaped_quote_at(bytes: &[u8], pos: usize) -> Option<u8> {
    if bytes.get(pos) == Some(&b'\\') {
        match bytes.get(pos + 1) {
            Some(&q @ (b'"' | b'\'')) => Some(q),
            _ => None,
        }
    } else {
        None
    }
}

fn try_redact_key_value(input: &str, start: usize, out: &mut String) -> Option<usize> {
    let bytes = input.as_bytes();
    let matched_key = SECRET_KEYS.iter().copied().find(|key| {
        bytes
            .get(start..start + key.len())
            .is_some_and(|slice| slice.eq_ignore_ascii_case(key.as_bytes()))
    })?;

    // Avoid matching mid-word like `mysecretkey` while still allowing snake_case suffixes
    // such as `client_secret` or `user_password`.
    if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        return None;
    }

    let mut pos = start + matched_key.len();
    if escaped_quote_at(bytes, pos).is_some() {
        pos += 2;
    } else if matches!(bytes.get(pos), Some(b'"' | b'\'')) {
        pos += 1;
    }
    while matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }
    if !matches!(bytes.get(pos), Some(b'=' | b':')) {
        return None;
    }
    pos += 1;
    while matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }

    out.push_str(&input[start..pos]);

    if input[pos..].starts_with(REDACTED) {
        out.push_str(REDACTED);
        return Some(pos + REDACTED.len());
    }

    // Rust Debug `Some("...")`, `Some('...')`, or escaped `Some(\"...\")` / `Some(\'...\')` form.
    if let Some(rest) = input[pos..].strip_prefix("Some(") {
        if let Some(quote) = escaped_quote_at(rest.as_bytes(), 0) {
            let content_start = pos + 7;
            let end_quote = find_escaped_quote_end(input, content_start, quote);
            out.push_str("Some(\\");
            out.push(char::from(quote));
            out.push_str(REDACTED);
            let after_quote = if escaped_quote_at(bytes, end_quote) == Some(quote) {
                out.push('\\');
                out.push(char::from(quote));
                end_quote + 2
            } else {
                end_quote
            };
            let after_paren = if bytes.get(after_quote) == Some(&b')') {
                out.push(')');
                after_quote + 1
            } else {
                after_quote
            };
            return Some(after_paren);
        }
        if let Some(&quote) = rest.as_bytes().first()
            && matches!(quote, b'"' | b'\'')
        {
            let content_start = pos + 6;
            let end_quote = find_quoted_end(input, content_start, quote);
            out.push_str("Some(");
            out.push(char::from(quote));
            out.push_str(REDACTED);
            let after_quote = if bytes.get(end_quote) == Some(&quote) {
                out.push(char::from(quote));
                end_quote + 1
            } else {
                end_quote
            };
            let after_paren = if bytes.get(after_quote) == Some(&b')') {
                out.push(')');
                after_quote + 1
            } else {
                after_quote
            };
            return Some(after_paren);
        }
    }

    // Escaped quoted value: `\"...\"` or `\'...\'`.
    if let Some(quote) = escaped_quote_at(bytes, pos) {
        let content_start = pos + 2;
        let end_quote = find_escaped_quote_end(input, content_start, quote);
        out.push('\\');
        out.push(char::from(quote));
        out.push_str(REDACTED);
        if escaped_quote_at(bytes, end_quote) == Some(quote) {
            out.push('\\');
            out.push(char::from(quote));
            return Some(end_quote + 2);
        }
        return Some(end_quote);
    }

    // Quoted value: `"..."` or `'...'`.
    if let Some(&quote) = bytes.get(pos)
        && matches!(quote, b'"' | b'\'')
    {
        let content_start = pos + 1;
        let end_quote = find_quoted_end(input, content_start, quote);
        out.push(char::from(quote));
        out.push_str(REDACTED);
        if bytes.get(end_quote) == Some(&quote) {
            out.push(char::from(quote));
            return Some(end_quote + 1);
        }
        return Some(end_quote);
    }

    // Unquoted value (including `Authorization: Bearer <tok>` or `Basic <tok>`).
    let mut val_pos = pos;
    if let Some(after_scheme) = match_auth_scheme_prefix(input, val_pos) {
        val_pos = after_scheme;
    }
    if input[val_pos..].starts_with(REDACTED) {
        out.push_str(REDACTED);
        return Some(val_pos + REDACTED.len());
    }
    if let Some(quote) = escaped_quote_at(bytes, val_pos) {
        let end_quote = find_escaped_quote_end(input, val_pos + 2, quote);
        out.push_str(REDACTED);
        return Some(if escaped_quote_at(bytes, end_quote) == Some(quote) {
            end_quote + 2
        } else {
            end_quote
        });
    }
    if let Some(&quote) = bytes.get(val_pos)
        && matches!(quote, b'"' | b'\'')
    {
        let end_quote = find_quoted_end(input, val_pos + 1, quote);
        out.push_str(REDACTED);
        return Some(if bytes.get(end_quote) == Some(&quote) {
            end_quote + 1
        } else {
            end_quote
        });
    }
    let val_end = scan_unquoted_token_end(input, val_pos);
    if val_end > val_pos {
        out.push_str(REDACTED);
        Some(val_end)
    } else {
        Some(pos)
    }
}

fn match_auth_scheme_prefix(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    for scheme in ["bearer", "basic"] {
        if bytes
            .get(start..start + scheme.len())
            .is_some_and(|slice| slice.eq_ignore_ascii_case(scheme.as_bytes()))
        {
            let mut pos = start + scheme.len();
            let ws_start = pos;
            while matches!(bytes.get(pos), Some(b' ' | b'\t')) {
                pos += 1;
            }
            if pos > ws_start {
                return Some(pos);
            }
        }
    }
    None
}

fn try_redact_bearer(input: &str, start: usize, out: &mut String) -> Option<usize> {
    let bytes = input.as_bytes();
    if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        return None;
    }
    let (scheme_len, canonical_prefix) = if bytes
        .get(start..start + 6)
        .is_some_and(|slice| slice.eq_ignore_ascii_case(b"bearer"))
    {
        (6, "Bearer ")
    } else if bytes
        .get(start..start + 5)
        .is_some_and(|slice| slice.eq_ignore_ascii_case(b"basic"))
    {
        (5, "Basic ")
    } else {
        return None;
    };
    let mut pos = start + scheme_len;
    if !matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        return None;
    }
    while matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }
    if input[pos..].starts_with(REDACTED) {
        out.push_str(canonical_prefix);
        out.push_str(REDACTED);
        return Some(pos + REDACTED.len());
    }
    if let Some(quote) = escaped_quote_at(bytes, pos) {
        let end_quote = find_escaped_quote_end(input, pos + 2, quote);
        out.push_str(canonical_prefix);
        out.push('\\');
        out.push(char::from(quote));
        out.push_str(REDACTED);
        if escaped_quote_at(bytes, end_quote) == Some(quote) {
            out.push('\\');
            out.push(char::from(quote));
            return Some(end_quote + 2);
        }
        return Some(end_quote);
    }
    if let Some(&quote) = bytes.get(pos)
        && matches!(quote, b'"' | b'\'')
    {
        let end_quote = find_quoted_end(input, pos + 1, quote);
        out.push_str(canonical_prefix);
        out.push(char::from(quote));
        out.push_str(REDACTED);
        if bytes.get(end_quote) == Some(&quote) {
            out.push(char::from(quote));
            return Some(end_quote + 1);
        }
        return Some(end_quote);
    }
    let token_end = scan_unquoted_token_end(input, pos);
    if token_end == pos {
        return None;
    }
    out.push_str(canonical_prefix);
    out.push_str(REDACTED);
    Some(token_end)
}

fn try_redact_jwt(input: &str, start: usize, out: &mut String) -> Option<usize> {
    let bytes = input.as_bytes();
    if start > 0 && is_base64url_byte(bytes[start - 1]) {
        return None;
    }
    if !input[start..].starts_with("eyJ") {
        return None;
    }

    let seg1_end = scan_base64url_end(bytes, start);
    if seg1_end - start < 4 || bytes.get(seg1_end) != Some(&b'.') {
        return None;
    }
    let seg2_start = seg1_end + 1;
    let seg2_end = scan_base64url_end(bytes, seg2_start);
    if seg2_end == seg2_start || bytes.get(seg2_end) != Some(&b'.') {
        return None;
    }
    let seg3_start = seg2_end + 1;
    let seg3_end = scan_base64url_end(bytes, seg3_start);
    if seg3_end == seg3_start {
        return None;
    }

    out.push_str(REDACTED);
    Some(seg3_end)
}

fn find_quoted_end(input: &str, start: usize, quote: u8) -> usize {
    let quote_char = char::from(quote);
    let mut escaped = false;
    for (off, ch) in input[start..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote_char || ch == '\n' || ch == '\r' {
            return start + off;
        }
    }
    input.len()
}

fn find_escaped_quote_end(input: &str, start: usize, quote: u8) -> usize {
    let bytes = input.as_bytes();
    let mut pos = start;
    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'\n' || b == b'\r' {
            return pos;
        }
        if b == b'\\' {
            let run_start = pos;
            while pos < bytes.len() && bytes[pos] == b'\\' {
                pos += 1;
            }
            let count = pos - run_start;
            if bytes.get(pos) == Some(&quote) {
                // `\"` (1 backslash) or `\\\\\"` (5 backslashes, i.e. escaped `\` + closing `\"`)
                // closes the 1-level escaped quoted value, whereas `\\\"` (3 backslashes) is an
                // escaped quote inside the value.
                if count % 4 == 1 {
                    return pos - 1;
                }
                pos += 1;
            }
            continue;
        }
        pos += 1;
    }
    input.len()
}

fn scan_unquoted_token_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    for (off, ch) in input[start..].char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '&' | ';' | ',' | '"' | '\'' | ')' | '}' | ']' | '>' | '<'
            )
            || (ch == '\\'
                && matches!(
                    bytes.get(start + off + 1),
                    Some(b'"' | b'\'' | b'n' | b'r' | b't')
                ))
        {
            return start + off;
        }
    }
    input.len()
}

const fn is_base64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn scan_base64url_end(bytes: &[u8], mut pos: usize) -> usize {
    while let Some(&b) = bytes.get(pos) {
        if !is_base64url_byte(b) {
            break;
        }
        pos += 1;
    }
    pos
}

fn clean_opt_str(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// `POST /api/v1/diagnostics/report` — ingests a validated, server-sanitized client
/// crash or manual diagnostic report.
pub async fn submit_diagnostic_report(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiJson(body): ApiJson<DiagnosticReportRequest>,
) -> Result<Json<DiagnosticReportResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::DiagnosticReport)?;

    validate_diagnostic_report(&body)?;

    let now = Utc::now();
    let occurred_at = body
        .occurred_at
        .clamp(now - Duration::days(7), now + Duration::minutes(5));

    let client_version = body
        .client_version
        .as_deref()
        .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_META_LEN));
    let platform = body
        .platform
        .as_deref()
        .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_META_LEN));
    let os_version = body
        .os_version
        .as_deref()
        .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_OS_VERSION_LEN));
    let summary = sanitize_diagnostic_text(&body.summary);
    let log_excerpt = sanitize_diagnostic_text(&body.log_excerpt);
    let metadata_json = body.metadata_json.map(sanitize_diagnostic_json);

    let row = sqlx::query(
        "INSERT INTO client_diagnostic_reports \
         (user_id, kind, occurred_at, client_version, platform, os_version, \
          call_id, summary, log_excerpt, metadata_json) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         RETURNING id, received_at",
    )
    .bind(auth.user_id)
    .bind(body.kind.as_str())
    .bind(occurred_at)
    .bind(client_version)
    .bind(platform)
    .bind(os_version)
    .bind(body.call_id)
    .bind(summary)
    .bind(log_excerpt)
    .bind(metadata_json)
    .fetch_one(&state.pool)
    .await?;

    Ok(Json(DiagnosticReportResponse {
        id: row.try_get("id")?,
        received_at: row.try_get("received_at")?,
    }))
}

/// `GET /api/v1/admin/diagnostics` — lists diagnostic reports (summary metadata only,
/// without full `log_excerpt` payload) with keyset pagination.
pub async fn list_admin_diagnostic_reports(
    State(state): State<AppState>,
    _admin: AdminUser,
    Query(query): Query<AdminDiagnosticReportsQuery>,
) -> Result<Json<AdminDiagnosticReportsResponse>, AppError> {
    let window_hours = query
        .hours
        .unwrap_or(DEFAULT_DIAGNOSTICS_WINDOW_HOURS)
        .clamp(MIN_DIAGNOSTICS_WINDOW_HOURS, MAX_DIAGNOSTICS_WINDOW_HOURS);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_DIAGNOSTICS_LIMIT)
        .clamp(MIN_DIAGNOSTICS_LIMIT, MAX_DIAGNOSTICS_LIMIT);
    let since = Utc::now() - Duration::hours(window_hours);

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(
        "SELECT r.id, r.user_id, COALESCE(u.username, u.display_name) AS username, \
                r.kind, r.occurred_at, r.received_at, r.client_version, r.platform, \
                r.os_version, r.call_id, r.summary, \
                OCTET_LENGTH(r.log_excerpt)::BIGINT AS log_excerpt_bytes, \
                r.metadata_json \
         FROM client_diagnostic_reports r \
         JOIN users u ON u.id = r.user_id \
         WHERE r.received_at >= ",
    );
    qb.push_bind(since);

    if let Some(kind) = clean_opt_str(query.kind) {
        qb.push(" AND r.kind = ");
        qb.push_bind(kind);
    }
    if let Some(username) = clean_opt_str(query.username) {
        qb.push(" AND LOWER(COALESCE(u.username, u.display_name)) = LOWER(");
        qb.push_bind(username);
        qb.push(")");
    }
    if let Some(user_id) = query.user_id {
        qb.push(" AND r.user_id = ");
        qb.push_bind(user_id);
    }
    if let Some(call_id) = query.call_id {
        qb.push(" AND r.call_id = ");
        qb.push_bind(call_id);
    }
    if let Some(cursor) = query.cursor {
        qb.push(" AND r.id < ");
        qb.push_bind(cursor);
    }

    qb.push(" ORDER BY r.id DESC LIMIT ");
    qb.push_bind(limit + 1);

    let rows = qb.build().fetch_all(&state.pool).await?;
    let limit_usize = usize::try_from(limit).unwrap_or(50);
    let has_more = rows.len() > limit_usize;
    let take_len = rows.len().min(limit_usize);

    let mut reports = Vec::with_capacity(take_len);
    for row in rows.into_iter().take(take_len) {
        let kind_str: String = row.try_get("kind")?;
        let kind = DiagnosticReportKind::from_str_opt(&kind_str).ok_or_else(|| {
            AppError::new(
                ErrorCode::InternalError,
                "invalid diagnostic report kind in database",
            )
        })?;
        let log_excerpt_bytes_i64: i64 = row.try_get("log_excerpt_bytes")?;
        reports.push(AdminDiagnosticReportSummaryDto {
            id: row.try_get("id")?,
            user_id: row.try_get("user_id")?,
            username: row.try_get("username")?,
            kind,
            occurred_at: row.try_get("occurred_at")?,
            received_at: row.try_get("received_at")?,
            client_version: row.try_get("client_version")?,
            platform: row.try_get("platform")?,
            os_version: row.try_get("os_version")?,
            call_id: row.try_get("call_id")?,
            summary: row.try_get("summary")?,
            log_excerpt_bytes: usize::try_from(log_excerpt_bytes_i64).unwrap_or(0),
            metadata_json: row.try_get("metadata_json")?,
        });
    }

    let next_cursor = if has_more {
        reports.last().map(|r| r.id)
    } else {
        None
    };

    Ok(Json(AdminDiagnosticReportsResponse {
        reports,
        next_cursor,
    }))
}

/// `GET /api/v1/admin/diagnostics/{id}` — returns the full diagnostic report including `log_excerpt`.
pub async fn get_admin_diagnostic_report(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(id): Path<i64>,
) -> Result<Json<AdminDiagnosticReportDetailDto>, AppError> {
    let row = sqlx::query(
        "SELECT r.id, r.user_id, COALESCE(u.username, u.display_name) AS username, \
                r.kind, r.occurred_at, r.received_at, r.client_version, r.platform, \
                r.os_version, r.call_id, r.summary, r.log_excerpt, r.metadata_json \
         FROM client_diagnostic_reports r \
         JOIN users u ON u.id = r.user_id \
         WHERE r.id = $1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;

    let Some(row) = row else {
        return Err(AppError::new(
            ErrorCode::NotFound,
            "diagnostic report not found",
        ));
    };

    let kind_str: String = row.try_get("kind")?;
    let kind = DiagnosticReportKind::from_str_opt(&kind_str).ok_or_else(|| {
        AppError::new(
            ErrorCode::InternalError,
            "invalid diagnostic report kind in database",
        )
    })?;

    Ok(Json(AdminDiagnosticReportDetailDto {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        username: row.try_get("username")?,
        kind,
        occurred_at: row.try_get("occurred_at")?,
        received_at: row.try_get("received_at")?,
        client_version: row.try_get("client_version")?,
        platform: row.try_get("platform")?,
        os_version: row.try_get("os_version")?,
        call_id: row.try_get("call_id")?,
        summary: row.try_get("summary")?,
        log_excerpt: row.try_get("log_excerpt")?,
        metadata_json: row.try_get("metadata_json")?,
    }))
}

/// Prunes `client_diagnostic_reports` older than 30 days by `received_at`.
pub async fn prune_old_diagnostic_reports(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "DELETE FROM client_diagnostic_reports WHERE received_at < now() - interval '30 days'",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_diagnostic_text_redacts_common_secret_patterns() {
        let raw = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig123\n\
                   GET /api/v1/ws?ticket=ws_tok_999&v=1\n\
                   {\"refresh_token\":\"rt_abc\",\"access_token\":\"at_def\",\"ok\":true}\n\
                   password=hunter2 api_key: klipy_secret_key RUDIS_MASTER_SECRET=00112233\n\
                   standalone Bearer my_raw_token and jwt eyJhbGciOiJIUzI1NiJ9.eyJhIjoxfQ.xyz_9";
        let cleaned = sanitize_diagnostic_text(raw);

        assert!(!cleaned.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!cleaned.contains("ws_tok_999"));
        assert!(!cleaned.contains("rt_abc"));
        assert!(!cleaned.contains("at_def"));
        assert!(!cleaned.contains("hunter2"));
        assert!(!cleaned.contains("klipy_secret_key"));
        assert!(!cleaned.contains("00112233"));
        assert!(!cleaned.contains("my_raw_token"));
        assert!(cleaned.contains("&v=1"));
        assert!(cleaned.contains("\"ok\":true"));
        assert_eq!(sanitize_diagnostic_text(&cleaned), cleaned);
        assert_eq!(
            sanitize_diagnostic_text("Authorization: Bearer [REDACTED]"),
            "Authorization: [REDACTED]"
        );
    }

    #[test]
    fn sanitize_diagnostic_text_redacts_escaped_quotes_quoted_bearer_basic_and_some() {
        let escaped_json = r#"payload={\"refresh_token\":\"rt_live\",\"ok\":true}"#;
        let cleaned_json = sanitize_diagnostic_text(escaped_json);
        assert_eq!(
            cleaned_json,
            r#"payload={\"refresh_token\":\"[REDACTED]\",\"ok\":true}"#
        );
        assert_eq!(sanitize_diagnostic_text(&cleaned_json), cleaned_json);

        let escaped_kv = r#"refresh_token=\"rt_live\" \"access_token\"=\"at_live\" ok=1"#;
        let cleaned_kv = sanitize_diagnostic_text(escaped_kv);
        assert_eq!(
            cleaned_kv,
            r#"refresh_token=\"[REDACTED]\" \"access_token\"=\"[REDACTED]\" ok=1"#
        );
        assert_eq!(sanitize_diagnostic_text(&cleaned_kv), cleaned_kv);

        let escaped_inner_quote = r#"\"password\":\"p\\\"w_secret\" tail"#;
        let cleaned_inner = sanitize_diagnostic_text(escaped_inner_quote);
        assert_eq!(cleaned_inner, r#"\"password\":\"[REDACTED]\" tail"#);
        assert!(!cleaned_inner.contains("w_secret"));

        let bearer_forms = concat!(
            "Bearer \"tok_123\" Bearer 'tok_456' ",
            r#"Bearer \"tok_789\" Basic dXNlcjpwYXNz "#,
            "Basic \"b64_cred\" Authorization: Basic raw_basic_tok ",
            r#"Authorization: Bearer \"hdr_tok\""#,
        );
        let cleaned_bearer = sanitize_diagnostic_text(bearer_forms);
        for leaked in [
            "tok_123",
            "tok_456",
            "tok_789",
            "dXNlcjpwYXNz",
            "b64_cred",
            "raw_basic_tok",
            "hdr_tok",
        ] {
            assert!(
                !cleaned_bearer.contains(leaked),
                "bearer/basic form leaked {leaked}: {cleaned_bearer}"
            );
        }
        assert!(cleaned_bearer.contains("Bearer \"[REDACTED]\""));
        assert!(cleaned_bearer.contains("Bearer '[REDACTED]'"));
        assert!(cleaned_bearer.contains(r#"Bearer \"[REDACTED]\""#));
        assert!(cleaned_bearer.contains("Basic [REDACTED]"));
        assert!(cleaned_bearer.contains("Basic \"[REDACTED]\""));
        assert_eq!(sanitize_diagnostic_text(&cleaned_bearer), cleaned_bearer);

        let some_forms = concat!(
            "refresh_token=Some(\"rt_dbg\") ",
            "access_token=Some('at_dbg') ",
            r#"password=Some(\"pw_dbg\")"#,
        );
        let cleaned_some = sanitize_diagnostic_text(some_forms);
        assert_eq!(
            cleaned_some,
            concat!(
                "refresh_token=Some(\"[REDACTED]\") ",
                "access_token=Some('[REDACTED]') ",
                r#"password=Some(\"[REDACTED]\")"#,
            )
        );
        assert_eq!(sanitize_diagnostic_text(&cleaned_some), cleaned_some);
    }

    #[test]
    fn sanitize_diagnostic_json_redacts_sensitive_keys_and_nested_strings() {
        let input = serde_json::json!({
            "access_token": "raw-token-value",
            "refresh_token": {"nested": "raw-refresh"},
            "Bearer key_tok_1": "plain-val",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig123": "jwt-key-val",
            "secret=inline_key_secret": "sensitive-key-val",
            "note": "connect failed with ticket=abc123&retry=1",
            "items": ["Bearer secret_tok_1", 42, true]
        });
        let cleaned = sanitize_diagnostic_json(input);
        let serialized = cleaned.to_string();
        for leaked in [
            "raw-token-value",
            "raw-refresh",
            "key_tok_1",
            "eyJhbGciOiJIUzI1NiJ9",
            "sig123",
            "inline_key_secret",
            "sensitive-key-val",
            "abc123",
            "secret_tok_1",
        ] {
            assert!(
                !serialized.contains(leaked),
                "sanitized json leaked {leaked}: {serialized}"
            );
        }
        assert_eq!(cleaned["access_token"], "[REDACTED]");
        assert_eq!(cleaned["refresh_token"], "[REDACTED]");
        assert_eq!(cleaned["Bearer [REDACTED]"], "plain-val");
        assert_eq!(cleaned["[REDACTED]"], "jwt-key-val");
        assert_eq!(cleaned["secret=[REDACTED]"], "[REDACTED]");
        assert_eq!(
            cleaned["note"],
            "connect failed with ticket=[REDACTED]&retry=1"
        );
        assert_eq!(cleaned["items"][0], "Bearer [REDACTED]");
        assert_eq!(cleaned["items"][1], 42);
        assert_eq!(cleaned["items"][2], true);
    }

    #[test]
    fn sanitize_diagnostic_redacts_bare_token_and_preserves_non_secret_counters() {
        let raw = "GET /rtc?token=opaque-secret-123&room=main \
                   access_token=at_secret_456 \
                   {\"token\": \"json-secret-789\", \"token_count\": 5}";
        let cleaned = sanitize_diagnostic_text(raw);

        assert!(!cleaned.contains("opaque-secret-123"));
        assert!(!cleaned.contains("at_secret_456"));
        assert!(!cleaned.contains("json-secret-789"));
        assert!(cleaned.contains("token=[REDACTED]&room=main"));
        assert!(cleaned.contains("access_token=[REDACTED]"));
        assert!(cleaned.contains("\"token\": \"[REDACTED]\""));
        assert!(cleaned.contains("\"token_count\": 5"));
        assert_eq!(sanitize_diagnostic_text(&cleaned), cleaned);

        let json_input = serde_json::json!({
            "token": "secret",
            "access_token": "at_secret",
            "livekit_token": "lk_secret",
            "token_count": 12,
            "token_ttl_secs": 300,
            "room": "general"
        });
        let cleaned_json = sanitize_diagnostic_json(json_input);
        assert_eq!(cleaned_json["token"], "[REDACTED]");
        assert_eq!(cleaned_json["access_token"], "[REDACTED]");
        assert_eq!(cleaned_json["livekit_token"], "[REDACTED]");
        assert_eq!(cleaned_json["token_count"], 12);
        assert_eq!(cleaned_json["token_ttl_secs"], 300);
        assert_eq!(cleaned_json["room"], "general");
    }
}
