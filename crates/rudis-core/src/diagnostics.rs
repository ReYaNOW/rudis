//! Client-side diagnostics helpers: OS version detection, secret sanitization,
//! tail log reading, and pending crash marker serialization.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use chrono::{DateTime, Utc};
use rudis_proto::{
    DiagnosticReportKind, DiagnosticReportRequest, MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES,
    MAX_DIAGNOSTIC_SUMMARY_LEN, MAX_TELEMETRY_META_LEN, MAX_TELEMETRY_OS_VERSION_LEN,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Relative directory under `StateStorage` where pending crash markers are stored.
pub const PENDING_CRASH_DIR: &str = "diagnostics";
/// Legacy single-file relative path under `StateStorage` where crash markers were stored.
pub const PENDING_CRASH_STORAGE_PATH: &str = "diagnostics/pending_crash.json";
/// Legacy global relative path under `StateStorage` where unsent telemetry events were persisted.
pub const TELEMETRY_QUEUE_STORAGE_PATH: &str = "telemetry/pending_queue.json";
/// Default number of trailing log lines included in crash and manual diagnostic bundles.
pub const DEFAULT_DIAGNOSTIC_LOG_LINES: usize = 150;
/// Default maximum UTF-8 byte size of a diagnostic log excerpt (within protocol 128 KiB limit).
pub const DEFAULT_DIAGNOSTIC_LOG_BYTES: usize = 120 * 1024;

const REDACTED: &str = "[REDACTED]";
const REDACTED_USER: &str = "<USER>";
const MAX_CRASH_EXTRA_CONTEXT_BYTES: usize = 32 * 1024;
const SENSITIVE_KEYS: &[&str] = &[
    "rudis_master_secret",
    "refresh_token",
    "authorization",
    "access_token",
    "password",
    "api_key",
    "ticket",
    "secret",
];

static OS_VERSION_CACHE: OnceLock<String> = OnceLock::new();
static OS_VERSION_OVERRIDE: OnceLock<RwLock<Option<String>>> = OnceLock::new();
static ACTIVE_DIAGNOSTIC_CONTEXT: OnceLock<RwLock<Option<DiagnosticContext>>> = OnceLock::new();

/// Active authenticated `(server_url, user_id)` context attached to newly created crash markers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticContext {
    pub server_url: String,
    pub user_id: Option<Uuid>,
}

/// Normalizes a server URL for consistent diagnostic and telemetry scoping comparisons.
#[must_use]
pub fn normalize_diagnostic_server_url(server_url: &str) -> String {
    server_url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Updates the process-global active diagnostic context used by panic hooks and crash marker
/// builders. Passing `None` (or an empty/whitespace URL) clears the active context.
pub fn set_active_diagnostic_context(server_url: Option<String>, user_id: Option<Uuid>) {
    let next = server_url.and_then(|raw| {
        let normalized = normalize_diagnostic_server_url(&raw);
        (!normalized.is_empty()).then_some(DiagnosticContext {
            server_url: normalized,
            user_id,
        })
    });
    let lock = ACTIVE_DIAGNOSTIC_CONTEXT.get_or_init(|| RwLock::new(None));
    let old = {
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, next)
    };
    drop(old);
}

/// Returns a snapshot of the active diagnostic context, if set.
#[must_use]
pub fn current_diagnostic_context() -> Option<DiagnosticContext> {
    let lock = ACTIVE_DIAGNOSTIC_CONTEXT.get_or_init(|| RwLock::new(None));
    let guard = lock.read().unwrap_or_else(|e| e.into_inner());
    guard.clone()
}

/// Returns a unique relative storage path for a pending crash marker under [`PENDING_CRASH_DIR`].
#[must_use]
pub fn pending_crash_storage_path(id: Uuid) -> String {
    format!("{PENDING_CRASH_DIR}/pending_crash_{id}.json")
}

/// Returns `true` if `rel_path` matches either the legacy pending crash marker path or a
/// unique per-crash marker path under [`PENDING_CRASH_DIR`].
#[must_use]
pub fn is_pending_crash_path(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed == PENDING_CRASH_STORAGE_PATH {
        return true;
    }
    trimmed
        .strip_prefix("diagnostics/pending_crash_")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|stem| !stem.is_empty() && !stem.contains('/'))
}

/// Returns a deterministic relative storage path for the telemetry queue scoped to
/// `(server_url, user_id)` using a 16-hex-character SHA-256 prefix.
#[must_use]
pub fn telemetry_queue_storage_path(server_url: &str, user_id: Uuid) -> String {
    let normalized = normalize_diagnostic_server_url(server_url);
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hasher.update(b"\n");
    hasher.update(user_id.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut hex16 = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(&mut hex16, "{byte:02x}");
    }
    format!("telemetry/pending_queue_{hex16}.json")
}

/// Persisted crash marker written atomically by the panic hook or media worker crash handler
/// and uploaded automatically on the next authenticated session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCrashMarker {
    pub occurred_at: DateTime<Utc>,
    pub client_version: String,
    pub platform: String,
    pub os_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<Uuid>,
    pub summary: String,
    pub log_excerpt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<serde_json::Value>,
}

/// Overrides the process-global OS version string returned by [`detect_os_version`].
///
/// Used on platforms such as Android where the host passes the formatted version
/// (for example `"Android 15 (API 35)"`). Empty, whitespace-only, or control-only values
/// are ignored without clearing an existing override.
pub fn set_os_version_override(version: String) {
    let cleaned = sanitize_meta_chars(&version, MAX_TELEMETRY_OS_VERSION_LEN);
    if cleaned.is_empty() {
        return;
    }
    let lock = OS_VERSION_OVERRIDE.get_or_init(|| RwLock::new(None));
    let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
    *guard = Some(cleaned);
}

/// Detects a compact, control-character-free OS version string (at most 64 chars).
#[must_use]
pub fn detect_os_version() -> String {
    if let Some(lock) = OS_VERSION_OVERRIDE.get()
        && let Some(overridden) = lock.read().unwrap_or_else(|e| e.into_inner()).clone()
    {
        return overridden;
    }
    OS_VERSION_CACHE
        .get_or_init(detect_os_version_uncached)
        .clone()
}

fn detect_os_version_uncached() -> String {
    let fallback = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    #[cfg(target_os = "linux")]
    let raw = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|contents| parse_os_release_pretty_name(&contents))
        .unwrap_or_else(|| fallback.clone());
    #[cfg(not(target_os = "linux"))]
    let raw = fallback.clone();

    let cleaned = sanitize_meta_chars(&raw, MAX_TELEMETRY_OS_VERSION_LEN);
    if cleaned.is_empty() {
        sanitize_meta_chars(&fallback, MAX_TELEMETRY_OS_VERSION_LEN)
    } else {
        cleaned
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_os_release_pretty_name(contents: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("PRETTY_NAME=") else {
            continue;
        };
        let unquoted = rest
            .trim()
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| {
                rest.trim()
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
            })
            .unwrap_or_else(|| rest.trim());
        let value = unquoted.trim();
        if !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    None
}

fn sanitize_meta_chars(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Sanitizes diagnostic text by stripping NUL bytes and redacting bearer tokens, JWTs,
/// sensitive key/value pairs (`refresh_token`, `access_token`, `ticket`, `password`,
/// `secret`, `authorization`, `api_key`, `rudis_master_secret`), and OS user home paths.
#[must_use]
pub fn sanitize_diagnostic_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let no_nul: Cow<'_, str> = if input.contains('\0') {
        Cow::Owned(input.replace('\0', ""))
    } else {
        Cow::Borrowed(input)
    };
    let step1 = redact_sensitive_key_values(&no_nul);
    let step2 = redact_bearer_tokens(&step1);
    let step3 = redact_jwt_tokens(&step2);
    redact_user_home_paths(&step3)
}

fn is_unquoted_value_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '&' | ',' | ';' | '}' | ']' | ')' | '"' | '\'' | '<' | '>'
        )
}

fn is_base64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_escaped_quote_at(bytes: &[u8], pos: usize) -> bool {
    pos + 1 < bytes.len() && bytes[pos] == b'\\' && matches!(bytes[pos + 1], b'"' | b'\'')
}

/// Scans a regular quoted value starting at `start` (`"` or `'`).
/// Returns `(val_start, val_end, next_i)` where `input[val_end..next_i]` is the closing quote
/// if present.
fn scan_quoted_value(input: &str, start: usize) -> (usize, usize, usize) {
    let quote_ch = input.as_bytes()[start] as char;
    let val_start = start + 1;
    let mut k = val_start;
    let mut escaped = false;
    let mut found_closing = false;

    for (rel, ch) in input[val_start..].char_indices() {
        if escaped {
            escaped = false;
            k = val_start + rel + ch.len_utf8();
            continue;
        }
        if ch == '\\' {
            escaped = true;
            k = val_start + rel + ch.len_utf8();
            continue;
        }
        if ch == '\n' || ch == '\r' {
            k = val_start + rel;
            break;
        }
        if ch == quote_ch {
            k = val_start + rel;
            found_closing = true;
            break;
        }
        k = val_start + rel + ch.len_utf8();
    }

    let next_i = if found_closing { k + 1 } else { k };
    (val_start, k, next_i)
}

/// Scans an escaped-quoted value starting at `start` (`\"` or `\'`).
/// Returns `(val_start, val_end, next_i)` where `input[val_end..next_i]` is the closing
/// `\"` / `\'` if present.
fn scan_escaped_quoted_value(input: &str, start: usize) -> (usize, usize, usize) {
    let bytes = input.as_bytes();
    let quote = bytes[start + 1];
    let val_start = start + 2;
    let mut pos = val_start;

    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'\r' || b == b'\n' || b == quote {
            return (val_start, pos, pos);
        }
        if b == b'\\' {
            let mut slash_end = pos;
            while slash_end < bytes.len() && bytes[slash_end] == b'\\' {
                slash_end += 1;
            }
            let slash_count = slash_end - pos;
            if slash_end < bytes.len() && bytes[slash_end] == quote {
                if slash_count == 1 {
                    return (val_start, pos, slash_end + 1);
                }
                if slash_count.is_multiple_of(2) {
                    return (val_start, slash_end, slash_end);
                }
                pos = slash_end + 1;
                continue;
            }
            pos = slash_end;
            continue;
        }
        if let Some(ch) = input[pos..].chars().next() {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }

    (val_start, pos, pos)
}

/// Scans an unquoted value starting at `start`, stopping at unquoted delimiters or an escaped
/// closing quote (`\"` / `\'`).
fn scan_unquoted_value(input: &str, start: usize) -> (usize, usize, usize) {
    let bytes = input.as_bytes();
    let mut k = start;
    for (rel, ch) in input[start..].char_indices() {
        let abs = start + rel;
        if is_unquoted_value_delimiter(ch) || (ch == '\\' && is_escaped_quote_at(bytes, abs)) {
            break;
        }
        k = abs + ch.len_utf8();
    }
    (start, k, k)
}

/// Scans a single value token starting at `start` (escaped-quoted, quoted, or unquoted).
/// Returns `(val_start, val_end, next_i)`.
fn scan_value_token(input: &str, start: usize) -> Option<(usize, usize, usize)> {
    let bytes = input.as_bytes();
    if start >= bytes.len() || matches!(bytes[start], b'\r' | b'\n') {
        return None;
    }
    if is_escaped_quote_at(bytes, start) {
        Some(scan_escaped_quoted_value(input, start))
    } else if matches!(bytes[start], b'"' | b'\'') {
        Some(scan_quoted_value(input, start))
    } else {
        let (val_start, val_end, next_i) = scan_unquoted_value(input, start);
        (val_end > val_start).then_some((val_start, val_end, next_i))
    }
}

fn push_redacted_span(
    out: &mut String,
    input: &str,
    prefix_start: usize,
    val_start: usize,
    val_end: usize,
    next_i: usize,
) {
    out.push_str(&input[prefix_start..val_start]);
    if val_end > val_start {
        out.push_str(REDACTED);
    }
    out.push_str(&input[val_end..next_i]);
}

fn redact_sensitive_key_values(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphabetic();
        let mut matched = false;

        if at_boundary {
            for key in SENSITIVE_KEYS {
                if !lower_bytes[i..].starts_with(key.as_bytes()) {
                    continue;
                }
                let mut j = i + key.len();
                if is_escaped_quote_at(bytes, j) {
                    j += 2;
                } else if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                    j += 1;
                }
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j >= bytes.len() || !matches!(bytes[j], b'=' | b':') {
                    continue;
                }
                let sep = bytes[j];
                j += 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j >= bytes.len() || matches!(bytes[j], b'\r' | b'\n') {
                    continue;
                }

                // Rust Debug `Some(...)` wrapper (e.g. `Some("opaque")`, `Some('opaque')`,
                // `Some(\"opaque\")`, or `Some(opaque)`).
                if input[j..].starts_with("Some(") {
                    let mut inner = j + "Some(".len();
                    while inner < bytes.len() && matches!(bytes[inner], b' ' | b'\t') {
                        inner += 1;
                    }
                    if inner < bytes.len() && input[inner..].starts_with(REDACTED) {
                        let end = inner + REDACTED.len();
                        out.push_str(&input[i..end]);
                        i = end;
                        matched = true;
                        break;
                    }
                    if let Some((val_start, val_end, next_i)) = scan_value_token(input, inner) {
                        push_redacted_span(&mut out, input, i, val_start, val_end, next_i);
                        i = next_i;
                        matched = true;
                        break;
                    }
                }

                // Escaped-quoted (`\"...\"` / `\'...\'`) and regular quoted (`"..."` / `'...'`).
                if is_escaped_quote_at(bytes, j) {
                    let (val_start, val_end, next_i) = scan_escaped_quoted_value(input, j);
                    push_redacted_span(&mut out, input, i, val_start, val_end, next_i);
                    i = next_i;
                    matched = true;
                    break;
                }
                if matches!(bytes[j], b'"' | b'\'') {
                    let (val_start, val_end, next_i) = scan_quoted_value(input, j);
                    push_redacted_span(&mut out, input, i, val_start, val_end, next_i);
                    i = next_i;
                    matched = true;
                    break;
                }

                // Already redacted unquoted placeholder (idempotent re-sanitization).
                if input[j..].starts_with(REDACTED) {
                    let end = j + REDACTED.len();
                    out.push_str(&input[i..end]);
                    i = end;
                    matched = true;
                    break;
                }

                let (val_start, mut k, _) = scan_unquoted_value(input, j);
                if k > val_start {
                    let first_tok = &lower[val_start..k];
                    if matches!(sep, b':' | b'=') && (first_tok == "bearer" || first_tok == "basic")
                    {
                        let mut after_scheme = k;
                        while after_scheme < bytes.len()
                            && matches!(bytes[after_scheme], b' ' | b'\t')
                        {
                            after_scheme += 1;
                        }
                        if after_scheme > k && after_scheme < bytes.len() {
                            if input[after_scheme..].starts_with(REDACTED) {
                                let end = after_scheme + REDACTED.len();
                                out.push_str(&input[i..end]);
                                i = end;
                                matched = true;
                                break;
                            }
                            if is_escaped_quote_at(bytes, after_scheme)
                                || matches!(bytes[after_scheme], b'"' | b'\'')
                            {
                                if let Some((tok_val_start, tok_val_end, tok_next)) =
                                    scan_value_token(input, after_scheme)
                                {
                                    push_redacted_span(
                                        &mut out,
                                        input,
                                        i,
                                        tok_val_start,
                                        tok_val_end,
                                        tok_next,
                                    );
                                    i = tok_next;
                                    matched = true;
                                    break;
                                }
                            } else {
                                let (_, tok_end, _) = scan_unquoted_value(input, after_scheme);
                                if tok_end > after_scheme {
                                    k = tok_end;
                                }
                            }
                        }
                    }
                    out.push_str(&input[i..val_start]);
                    out.push_str(REDACTED);
                    i = k;
                    matched = true;
                    break;
                }
            }
        }

        if !matched {
            if let Some(ch) = input[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let scheme_len = if at_boundary && lower_bytes[i..].starts_with(b"bearer") {
            Some(6)
        } else if at_boundary && lower_bytes[i..].starts_with(b"basic") {
            Some(5)
        } else {
            None
        };
        if let Some(len) = scheme_len {
            let after_word = i + len;
            if after_word < bytes.len() && matches!(bytes[after_word], b' ' | b'\t') {
                let mut tok_start = after_word;
                while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
                    tok_start += 1;
                }
                if tok_start < bytes.len() {
                    if input[tok_start..].starts_with(REDACTED) {
                        let end = tok_start + REDACTED.len();
                        out.push_str(&input[i..end]);
                        i = end;
                        continue;
                    }
                    if let Some((val_start, val_end, next_i)) = scan_value_token(input, tok_start) {
                        push_redacted_span(&mut out, input, i, val_start, val_end, next_i);
                        i = next_i;
                        continue;
                    }
                }
            }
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

fn redact_jwt_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let at_boundary = i == 0 || !is_base64url_byte(bytes[i - 1]);
        if at_boundary && bytes[i..].starts_with(b"eyJ") {
            let mut k = i + 3;
            while k < bytes.len() && is_base64url_byte(bytes[k]) {
                k += 1;
            }
            if k < bytes.len() && bytes[k] == b'.' {
                let seg2_start = k + 1;
                let mut seg2_end = seg2_start;
                while seg2_end < bytes.len() && is_base64url_byte(bytes[seg2_end]) {
                    seg2_end += 1;
                }
                if seg2_end > seg2_start && seg2_end < bytes.len() && bytes[seg2_end] == b'.' {
                    let seg3_start = seg2_end + 1;
                    let mut seg3_end = seg3_start;
                    while seg3_end < bytes.len() && is_base64url_byte(bytes[seg3_end]) {
                        seg3_end += 1;
                    }
                    if seg3_end > seg3_start {
                        out.push_str(REDACTED);
                        i = seg3_end;
                        continue;
                    }
                }
            }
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

fn is_user_segment_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '/' | '\\'
                | '"'
                | '\''
                | ')'
                | ']'
                | '}'
                | ','
                | ';'
                | '<'
                | '>'
                | '|'
                | '*'
                | '?'
                | ':'
                | '`'
        )
}

fn match_path_sep(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos >= bytes.len() {
        return None;
    }
    if bytes[pos] == b'/' {
        Some(pos + 1)
    } else if bytes[pos] == b'\\' {
        if pos + 1 < bytes.len() && bytes[pos + 1] == b'\\' {
            Some(pos + 2)
        } else {
            Some(pos + 1)
        }
    } else {
        None
    }
}

fn match_unix_home_prefix(bytes: &[u8], i: usize) -> Option<usize> {
    let at_boundary = i == 0
        || (!bytes[i - 1].is_ascii_alphanumeric()
            && !matches!(bytes[i - 1], b'_' | b'-' | b'.' | b'/'))
        || (i >= 7 && bytes[i - 7..i].eq_ignore_ascii_case(b"file://"));
    if !at_boundary {
        return None;
    }
    if bytes[i..].starts_with(b"/home/") {
        Some(i + b"/home/".len())
    } else if bytes[i..].starts_with(b"/Users/") {
        Some(i + b"/Users/".len())
    } else {
        None
    }
}

fn match_windows_users_prefix(bytes: &[u8], i: usize) -> Option<usize> {
    let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
    if !at_boundary {
        return None;
    }
    if i + 2 >= bytes.len() || !bytes[i].is_ascii_alphabetic() || bytes[i + 1] != b':' {
        return None;
    }
    let after_sep1 = match_path_sep(bytes, i + 2)?;
    if after_sep1 + 5 > bytes.len()
        || !bytes[after_sep1..after_sep1 + 5].eq_ignore_ascii_case(b"users")
    {
        return None;
    }
    match_path_sep(bytes, after_sep1 + 5)
}

fn scan_user_segment_end(input: &str, user_start: usize) -> Option<usize> {
    if user_start >= input.len() {
        return None;
    }
    let mut end = user_start;
    for (rel, ch) in input[user_start..].char_indices() {
        if is_user_segment_delimiter(ch) {
            break;
        }
        end = user_start + rel + ch.len_utf8();
    }
    let segment = &input[user_start..end];
    if segment.is_empty() || segment == "." || segment == ".." {
        return None;
    }
    Some(end)
}

fn redact_user_home_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let user_start =
            match_unix_home_prefix(bytes, i).or_else(|| match_windows_users_prefix(bytes, i));
        if let Some(user_start) = user_start
            && let Some(user_end) = scan_user_segment_end(input, user_start)
        {
            out.push_str(&input[i..user_start]);
            out.push_str(REDACTED_USER);
            i = user_end;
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

/// Returns the largest valid UTF-8 suffix of `text` whose byte length is at most `max_bytes`.
#[must_use]
pub fn truncate_utf8_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Returns the largest valid UTF-8 prefix of `text` whose byte length is at most `max_bytes`.
#[must_use]
pub fn truncate_utf8_head(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Sanitizes and clamps a diagnostic report summary to protocol limits.
#[must_use]
pub fn sanitize_diagnostic_summary(raw: &str, fallback: &str) -> String {
    let cleaned = sanitize_diagnostic_text(raw);
    let single_line: String = cleaned
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = single_line.split_whitespace().collect::<Vec<_>>().join(" ");
    let chosen = if collapsed.is_empty() {
        fallback.trim().to_owned()
    } else {
        collapsed
    };
    chosen
        .chars()
        .take(MAX_DIAGNOSTIC_SUMMARY_LEN)
        .collect::<String>()
}

fn read_file_tail_lines(path: &Path, max_lines: usize, read_byte_cap: usize) -> Vec<String> {
    if max_lines == 0 || read_byte_cap == 0 {
        return Vec::new();
    }
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut truncated_head = false;
    if file_len > read_byte_cap as u64 {
        let offset = i64::try_from(read_byte_cap).unwrap_or(i64::MAX);
        if file.seek(SeekFrom::End(-offset)).is_ok() {
            truncated_head = true;
        }
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if truncated_head && lines.len() > 1 {
        lines.remove(0);
    }
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].iter().map(|s| (*s).to_owned()).collect()
}

/// Safely reads up to the last `max_lines` lines from `path` (falling back to `<path>.1`
/// if `path` has fewer than `max_lines` lines), sanitizes secrets, and truncates to
/// `max_bytes` on a UTF-8 boundary. Returns an empty string if unreadable.
#[must_use]
pub fn read_tail_sanitized_log(path: &Path, max_lines: usize, max_bytes: usize) -> String {
    if max_lines == 0 || max_bytes == 0 {
        return String::new();
    }
    let read_cap = max_bytes.saturating_mul(2).max(64 * 1024);
    let mut lines = read_file_tail_lines(path, max_lines, read_cap);
    if lines.len() < max_lines {
        let mut archived_os = path.as_os_str().to_os_string();
        archived_os.push(".1");
        let archived_path = PathBuf::from(archived_os);
        let missing = max_lines - lines.len();
        let mut older = read_file_tail_lines(&archived_path, missing, read_cap);
        older.append(&mut lines);
        lines = older;
    }
    if lines.is_empty() {
        return String::new();
    }
    let sanitized = sanitize_diagnostic_text(&lines.join("\n"));
    truncate_utf8_tail(&sanitized, max_bytes).to_owned()
}

/// Builds a [`PendingCrashMarker`] with sanitized summary, trailing log excerpt, and optional
/// extra crash context (such as panic location/backtrace), strictly bounded to protocol limits.
#[must_use]
pub fn build_pending_crash_marker(
    summary: &str,
    log_path: Option<&Path>,
    call_id: Option<Uuid>,
    extra_context: Option<&str>,
) -> PendingCrashMarker {
    let clean_summary = sanitize_diagnostic_summary(summary, "Client crash");
    let clean_extra = extra_context
        .map(sanitize_diagnostic_text)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(|s| truncate_utf8_head(&s, MAX_CRASH_EXTRA_CONTEXT_BYTES).to_owned());

    let log_budget = match clean_extra.as_ref() {
        Some(extra) => DEFAULT_DIAGNOSTIC_LOG_BYTES.saturating_sub(extra.len() + 2),
        None => DEFAULT_DIAGNOSTIC_LOG_BYTES,
    };
    let tail = log_path
        .map(|p| read_tail_sanitized_log(p, DEFAULT_DIAGNOSTIC_LOG_LINES, log_budget))
        .unwrap_or_default();

    let combined_excerpt = match (tail.is_empty(), clean_extra) {
        (true, Some(extra)) => extra,
        (false, Some(extra)) => format!("{tail}\n\n{extra}"),
        (_, None) => tail,
    };
    let log_excerpt =
        truncate_utf8_tail(&combined_excerpt, MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES).to_owned();

    let ctx = current_diagnostic_context();
    let server_url = ctx.as_ref().map(|c| c.server_url.clone());
    let user_id = ctx.and_then(|c| c.user_id);

    PendingCrashMarker {
        occurred_at: Utc::now(),
        client_version: sanitize_meta_chars(env!("CARGO_PKG_VERSION"), MAX_TELEMETRY_META_LEN),
        platform: sanitize_meta_chars(std::env::consts::OS, MAX_TELEMETRY_META_LEN),
        os_version: detect_os_version(),
        server_url,
        user_id,
        call_id,
        summary: clean_summary,
        log_excerpt,
        metadata_json: Some(serde_json::json!({
            "arch": std::env::consts::ARCH,
        })),
    }
}

/// Serializes a [`PendingCrashMarker`] as JSON bytes for atomic storage persistence.
pub fn encode_pending_crash_marker(
    marker: &PendingCrashMarker,
) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(marker)
}

/// Deserializes a [`PendingCrashMarker`] from JSON bytes, returning `None` on malformed input.
#[must_use]
pub fn decode_pending_crash_marker(bytes: &[u8]) -> Option<PendingCrashMarker> {
    serde_json::from_slice(bytes).ok()
}

/// Converts a [`PendingCrashMarker`] into a validated [`DiagnosticReportRequest`].
#[must_use]
pub fn pending_crash_to_report_request(marker: PendingCrashMarker) -> DiagnosticReportRequest {
    let client_version = sanitize_meta_chars(&marker.client_version, MAX_TELEMETRY_META_LEN);
    let platform = sanitize_meta_chars(&marker.platform, MAX_TELEMETRY_META_LEN);
    let os_version = sanitize_meta_chars(&marker.os_version, MAX_TELEMETRY_OS_VERSION_LEN);
    let summary = sanitize_diagnostic_summary(&marker.summary, "Client crash");
    let sanitized_log = sanitize_diagnostic_text(&marker.log_excerpt);
    let log_excerpt =
        truncate_utf8_tail(&sanitized_log, MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES).to_owned();

    DiagnosticReportRequest {
        kind: DiagnosticReportKind::Crash,
        occurred_at: marker.occurred_at,
        client_version: (!client_version.is_empty()).then_some(client_version),
        platform: (!platform.is_empty()).then_some(platform),
        os_version: (!os_version.is_empty()).then_some(os_version),
        call_id: marker.call_id,
        summary,
        log_excerpt,
        metadata_json: marker.metadata_json,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;

    use rudis_proto::validate_diagnostic_report;

    use super::*;

    static TEST_CTX_LOCK: Mutex<()> = Mutex::new(());

    struct TempDiagDir(PathBuf);

    impl TempDiagDir {
        fn new(label: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("rudis-core-diag-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp diag dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDiagDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sanitize_diagnostic_text_redacts_tokens_secrets_and_jwt() {
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyLTEyMyJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let input = format!(
            "Authorization: Bearer tok_live_123\n\
             GET /ws?ticket=ws_tik_999&v=1 HTTP/1.1\n\
             {{\"refresh_token\": \"rt_secret_val\", \"access_token\":\"at_987\", \"password\":\"p@ss!word\"}}\n\
             RUDIS_MASTER_SECRET=master_key_val api_key: sk-live-777\n\
             jwt={jwt} standalone Bearer another_tok\n\
             Кириллица сохраняется без искажений\0!"
        );
        let out = sanitize_diagnostic_text(&input);

        for leaked in [
            "tok_live_123",
            "ws_tik_999",
            "rt_secret_val",
            "at_987",
            "p@ss!word",
            "master_key_val",
            "sk-live-777",
            "eyJhbGci",
            "another_tok",
        ] {
            assert!(
                !out.contains(leaked),
                "expected secret '{leaked}' to be redacted in: {out}"
            );
        }
        assert!(!out.contains('\0'));
        assert!(out.contains("Кириллица сохраняется без искажений!"));
        assert!(out.contains("ticket=[REDACTED]&v=1"));
        assert!(out.contains("\"refresh_token\": \"[REDACTED]\""));
        assert!(out.contains("\"access_token\":\"[REDACTED]\""));
        assert!(out.contains("\"password\":\"[REDACTED]\""));
        assert!(out.contains("Bearer [REDACTED]"));
    }

    #[test]
    fn read_tail_sanitized_log_respects_line_and_utf8_byte_caps_and_archive() {
        let dir = TempDiagDir::new("tail");
        let active = dir.path().join("rudis-desktop.log");
        let archived = dir.path().join("rudis-desktop.log.1");

        fs::write(&archived, "old-1\nold-2 ticket=secret_old\nold-3\n")
            .expect("write archived log");
        fs::write(&active, "cur-1 Bearer tok_abc\ncur-2 Привет мир\n").expect("write active log");

        // Request 4 lines -> 2 from active + 2 from archived (.1)
        let tail = read_tail_sanitized_log(&active, 4, 4096);
        assert!(!tail.contains("old-1"));
        assert!(tail.contains("old-2 ticket=[REDACTED]"));
        assert!(tail.contains("old-3"));
        assert!(tail.contains("cur-1 Bearer [REDACTED]"));
        assert!(tail.contains("cur-2 Привет мир"));
        assert!(!tail.contains("secret_old"));
        assert!(!tail.contains("tok_abc"));

        // Tight byte cap cuts cleanly on a UTF-8 boundary without panicking.
        let capped = read_tail_sanitized_log(&active, 10, 15);
        assert!(capped.len() <= 15);
        assert!(capped.ends_with("мир"));

        // Missing file returns empty string without panicking.
        let missing = read_tail_sanitized_log(&dir.path().join("does-not-exist.log"), 50, 1024);
        assert!(missing.is_empty());
    }

    #[test]
    fn pending_crash_marker_roundtrip_and_protocol_validation() {
        let dir = TempDiagDir::new("crash");
        let log_path = dir.path().join("rudis-desktop.log");
        fs::write(&log_path, "INFO starting\nERROR access_token=leaked_tok\n")
            .expect("write crash log");

        let call_id = Uuid::new_v4();
        let marker = build_pending_crash_marker(
            "panic at main.rs:42 password=supersecret",
            Some(&log_path),
            Some(call_id),
            Some("stack backtrace:\n  0: rudis_desktop::main"),
        );

        let encoded = encode_pending_crash_marker(&marker).expect("encode crash marker");
        let decoded = decode_pending_crash_marker(&encoded).expect("decode crash marker");
        assert_eq!(decoded, marker);
        assert!(!decoded.summary.contains("supersecret"));
        assert!(!decoded.log_excerpt.contains("leaked_tok"));
        assert!(decoded.log_excerpt.contains("stack backtrace:"));
        assert_eq!(decoded.call_id, Some(call_id));

        let req = pending_crash_to_report_request(decoded);
        assert_eq!(req.kind, DiagnosticReportKind::Crash);
        assert!(validate_diagnostic_report(&req).is_ok());

        assert!(decode_pending_crash_marker(b"not-valid-json").is_none());
    }

    #[test]
    fn parse_os_release_extracts_pretty_name() {
        let sample = "NAME=\"Arch Linux\"\nPRETTY_NAME=\"Arch Linux\"\nID=arch\n";
        assert_eq!(
            parse_os_release_pretty_name(sample).as_deref(),
            Some("Arch Linux")
        );
        assert!(!detect_os_version().is_empty());
        assert!(detect_os_version().chars().count() <= MAX_TELEMETRY_OS_VERSION_LEN);
    }

    #[test]
    fn sanitize_diagnostic_text_redacts_rust_debug_some_escaped_json_and_auth_schemes() {
        let input = concat!(
            "Session { refresh_token: Some(\"opaque_rt_1\"), access_token: Some('opaque_at_2'), ",
            "ticket: Some(\\\"opaque_tik_3\\\"), password: Some(opaque_pw_4) }\n",
            "payload=\"{\\\"refresh_token\\\":\\\"rt_escaped_5\\\",\\\"api_key\\\":\\\"sk_esc_6\\\"}\"\n",
            "refresh_token=\\\"rt_eq_7\\\" secret=\\\"sec_eq_8\\\"\n",
            "Bearer \"quoted_bearer_9\" Bearer \\\"escaped_bearer_10\\\" Bearer unquoted_bearer_11\n",
            "Basic dXNlcjpwYXNz_12 Basic \"quoted_basic_13\" Basic \\\"escaped_basic_14\\\"\n",
            "Authorization: Bearer \"hdr_bearer_15\" Authorization: Basic hdr_basic_16"
        );
        let out = sanitize_diagnostic_text(input);

        for leaked in [
            "opaque_rt_1",
            "opaque_at_2",
            "opaque_tik_3",
            "opaque_pw_4",
            "rt_escaped_5",
            "sk_esc_6",
            "rt_eq_7",
            "sec_eq_8",
            "quoted_bearer_9",
            "escaped_bearer_10",
            "unquoted_bearer_11",
            "dXNlcjpwYXNz_12",
            "quoted_basic_13",
            "escaped_basic_14",
            "hdr_bearer_15",
            "hdr_basic_16",
        ] {
            assert!(
                !out.contains(leaked),
                "expected secret '{leaked}' to be redacted in: {out}"
            );
        }

        assert!(out.contains("refresh_token: Some(\"[REDACTED]\")"));
        assert!(out.contains("access_token: Some('[REDACTED]')"));
        assert!(out.contains("ticket: Some(\\\"[REDACTED]\\\")"));
        assert!(out.contains("password: Some([REDACTED])"));
        assert!(out.contains("\\\"refresh_token\\\":\\\"[REDACTED]\\\""));
        assert!(out.contains("refresh_token=\\\"[REDACTED]\\\""));
        assert!(out.contains("Bearer \"[REDACTED]\""));
        assert!(out.contains("Bearer \\\"[REDACTED]\\\""));
        assert!(out.contains("Bearer [REDACTED]"));
        assert!(out.contains("Basic [REDACTED]"));
        assert!(out.contains("Basic \"[REDACTED]\""));
        assert!(out.contains("Basic \\\"[REDACTED]\\\""));

        // Sanitization is idempotent (no `[REDACTED]]` corruption on re-sanitizing).
        assert_eq!(sanitize_diagnostic_text(&out), out);
    }

    #[test]
    fn diagnostic_context_and_scoped_paths_work_consistently() {
        let _guard = TEST_CTX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();

        set_active_diagnostic_context(
            Some("  HTTPS://Rudis.Example.COM/// ".to_owned()),
            Some(user_a),
        );
        let ctx = current_diagnostic_context().expect("context should be set");
        assert_eq!(ctx.server_url, "https://rudis.example.com");
        assert_eq!(ctx.user_id, Some(user_a));

        let marker = build_pending_crash_marker("boom", None, None, None);
        assert_eq!(
            marker.server_url.as_deref(),
            Some("https://rudis.example.com")
        );
        assert_eq!(marker.user_id, Some(user_a));

        set_active_diagnostic_context(None, None);
        assert!(current_diagnostic_context().is_none());

        let id = Uuid::new_v4();
        let crash_path = pending_crash_storage_path(id);
        assert!(is_pending_crash_path(&crash_path));
        assert!(is_pending_crash_path(PENDING_CRASH_STORAGE_PATH));
        assert!(!is_pending_crash_path("diagnostics/other.json"));
        assert!(!is_pending_crash_path("diagnostics/pending_crash_.json"));
        assert!(!is_pending_crash_path("diagnostics/pending_crash_a/b.json"));

        let q1 = telemetry_queue_storage_path("HTTPS://Rudis.Example.COM/", user_a);
        let q2 = telemetry_queue_storage_path("https://rudis.example.com", user_a);
        let q_other_user = telemetry_queue_storage_path("https://rudis.example.com", user_b);
        let q_other_server = telemetry_queue_storage_path("https://other.example.com", user_a);
        assert_eq!(q1, q2);
        assert_ne!(q1, q_other_user);
        assert_ne!(q1, q_other_server);
        assert!(q1.starts_with("telemetry/pending_queue_"));
        assert!(q1.ends_with(".json"));
        assert_eq!(
            q1.len(),
            "telemetry/pending_queue_".len() + 16 + ".json".len()
        );
    }

    #[test]
    fn sanitize_diagnostic_text_redacts_cross_os_user_home_paths() {
        let input = concat!(
            "linux=/home/alice/projects/rudis/src/main.rs:42\n",
            "macos=\"/Users/bob/Library/Application Support/Rudis/config.json\"\n",
            "win=C:\\Users\\Charlie\\AppData\\Roaming\\Rudis\\rudis.log\n",
            "win_fwd=D:/Users/dave/Documents/crash.txt\n",
            "win_json={\"path\":\"E:\\\\Users\\\\Eve\\\\AppData\\\\Local\\\\Rudis\\\\log.txt\"}\n",
            "file_uri=file:///home/frank/notes.txt\n",
            "unicode=/home/иван/file.txt\n",
            "empty_linux=/home/ empty_macos=/Users/ empty_win=C:\\Users\\ empty_json=C:\\\\Users\\\\\n",
            "bare=/home /Users C:\\Users dot=/home/. dotdot=/home/..\n",
            "url=https://example.com/home/about https://example.com/Users/profile nested=/var/home/svc"
        );
        let out = sanitize_diagnostic_text(input);

        for leaked in ["alice", "bob", "Charlie", "dave", "Eve", "frank", "иван"] {
            assert!(
                !out.contains(leaked),
                "expected username '{leaked}' to be redacted in: {out}"
            );
        }

        assert!(out.contains("linux=/home/<USER>/projects/rudis/src/main.rs:42"));
        assert!(
            out.contains("macos=\"/Users/<USER>/Library/Application Support/Rudis/config.json\"")
        );
        assert!(out.contains("win=C:\\Users\\<USER>\\AppData\\Roaming\\Rudis\\rudis.log"));
        assert!(out.contains("win_fwd=D:/Users/<USER>/Documents/crash.txt"));
        assert!(out.contains(
            "win_json={\"path\":\"E:\\\\Users\\\\<USER>\\\\AppData\\\\Local\\\\Rudis\\\\log.txt\"}"
        ));
        assert!(out.contains("file_uri=file:///home/<USER>/notes.txt"));
        assert!(out.contains("unicode=/home/<USER>/file.txt"));

        // Paths without a username or non-home paths must remain intact.
        assert!(out.contains("empty_linux=/home/ empty_macos=/Users/ empty_win=C:\\Users\\ empty_json=C:\\\\Users\\\\"));
        assert!(out.contains("bare=/home /Users C:\\Users dot=/home/. dotdot=/home/.."));
        assert!(out.contains("url=https://example.com/home/about https://example.com/Users/profile nested=/var/home/svc"));

        // Idempotent on re-sanitization.
        assert_eq!(sanitize_diagnostic_text(&out), out);
    }
}
