//! Input canonicalization, protocol limits, and emoji cluster validation.

use thiserror::Error;

use crate::models::{DiagnosticReportRequest, TelemetryBatchRequest, TelemetryEventInput};

/// Frozen Stage 1 protocol version advertised by `GET /api/v1/server/info`.
pub const PROTO_VERSION: u32 = 1;

pub const MIN_USERNAME_LEN: usize = 3;
pub const MAX_USERNAME_LEN: usize = 32;
pub const MIN_DISPLAY_NAME_LEN: usize = 1;
pub const MAX_DISPLAY_NAME_LEN: usize = 48;
pub const MIN_PASSWORD_BYTES: usize = 8;
pub const MAX_PASSWORD_BYTES: usize = 128;
pub const MAX_DEVICE_LABEL_LEN: usize = 64;
pub const MIN_GROUP_TITLE_LEN: usize = 1;
pub const MAX_GROUP_TITLE_LEN: usize = 80;

pub const MAX_MESSAGE_LEN: usize = 4000;
pub const MAX_ATTACHMENTS_PER_MSG: usize = 10;
pub const MAX_REACTIONS_PER_MSG: usize = 20;
pub const MAX_GROUP_MEMBERS: usize = 64;
pub const MAX_FILENAME_LEN: usize = 255;
pub const MAX_EMOJI_LEN: usize = 32;

pub const MIN_INVITE_CODE_LEN: usize = 4;
pub const MAX_INVITE_CODE_LEN: usize = 64;

pub const DEFAULT_MESSAGES_LIMIT: u32 = 50;
pub const MAX_MESSAGES_LIMIT: u32 = 100;
pub const DEFAULT_SEARCH_LIMIT: u32 = 30;
pub const MAX_SEARCH_LIMIT: u32 = 100;
pub const MAX_SEARCH_QUERY_LEN: usize = 256;

pub const MIN_ATTACHMENT_BYTES_SETTING: i64 = 1_048_576;
pub const DEFAULT_MAX_ATTACHMENT_BYTES: i64 = 104_857_600;
pub const MAX_ATTACHMENT_BYTES_SETTING: i64 = 1_073_741_824;

pub const MAX_IMAGE_UPLOAD_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_UPLOAD_IMAGE_DIM: u32 = 12_000;
pub const MAX_UPLOAD_IMAGE_PIXELS: u64 = 50_000_000;

pub const MAX_TELEMETRY_BATCH_EVENTS: usize = 100;
pub const MAX_TELEMETRY_ERROR_CODE_LEN: usize = 64;
pub const MAX_TELEMETRY_META_LEN: usize = 32;
pub const MAX_TELEMETRY_MS: u32 = 600_000;
pub const MAX_TELEMETRY_SESSION_ID_LEN: usize = 64;
pub const MAX_TELEMETRY_OS_VERSION_LEN: usize = 64;
pub const MAX_TELEMETRY_DETAIL_LEN: usize = 512;
pub const MAX_TELEMETRY_METRICS_JSON_BYTES: usize = 2048;
pub const MAX_TELEMETRY_METRICS_JSON_KEYS: usize = 32;

pub const MAX_DIAGNOSTIC_SUMMARY_LEN: usize = 256;
pub const MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES: usize = 131_072;
pub const MAX_DIAGNOSTIC_METADATA_JSON_BYTES: usize = 4096;

/// Domain input validation error.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("{0} must not be empty")]
    EmptyField(&'static str),

    #[error("{field} length {actual} is outside allowed range {min}..={max}")]
    InvalidLength {
        field: &'static str,
        min: usize,
        max: usize,
        actual: usize,
    },

    #[error("{field} contains invalid characters: {detail}")]
    InvalidCharacters {
        field: &'static str,
        detail: &'static str,
    },

    #[error("reaction must be a single emoji cluster")]
    InvalidEmoji,

    #[error("invalid filename: {0}")]
    InvalidFilename(&'static str),

    #[error("only one of before_seq, after_seq, or around_seq may be specified")]
    MultipleCursors,

    #[error("limit {actual} is outside allowed range {min}..={max}")]
    LimitOutOfRange { min: u32, max: u32, actual: u32 },

    #[error("{field} value {actual} is outside allowed range {min}..={max}")]
    OutOfRangeI64 {
        field: &'static str,
        min: i64,
        max: i64,
        actual: i64,
    },

    #[error("{field} is invalid JSON: {detail}")]
    InvalidJson {
        field: &'static str,
        detail: &'static str,
    },
}

/// Trims and lowercases a username, verifying `^[a-z0-9_.-]{3,32}$`.
pub fn canonicalize_username(raw: &str) -> Result<String, ValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ValidationError::EmptyField("username"));
    }
    let lower = trimmed.to_ascii_lowercase();
    let len = lower.len();
    if !(MIN_USERNAME_LEN..=MAX_USERNAME_LEN).contains(&len) {
        return Err(ValidationError::InvalidLength {
            field: "username",
            min: MIN_USERNAME_LEN,
            max: MAX_USERNAME_LEN,
            actual: len,
        });
    }
    if !lower
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(ValidationError::InvalidCharacters {
            field: "username",
            detail: "allowed characters are a-z, 0-9, '_', '.', '-'",
        });
    }
    Ok(lower)
}

/// Trims and uppercases an invite code, verifying ASCII `[A-Z0-9_-]{4,64}`.
pub fn canonicalize_invite_code(raw: &str) -> Result<String, ValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ValidationError::EmptyField("invite_code"));
    }
    let upper = trimmed.to_ascii_uppercase();
    let len = upper.len();
    if !(MIN_INVITE_CODE_LEN..=MAX_INVITE_CODE_LEN).contains(&len) {
        return Err(ValidationError::InvalidLength {
            field: "invite_code",
            min: MIN_INVITE_CODE_LEN,
            max: MAX_INVITE_CODE_LEN,
            actual: len,
        });
    }
    if !upper
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(ValidationError::InvalidCharacters {
            field: "invite_code",
            detail: "allowed characters are A-Z, 0-9, '-', '_'",
        });
    }
    Ok(upper)
}

/// Trims and validates a display name (`1..=48` chars, no control characters).
pub fn validate_display_name(raw: &str) -> Result<String, ValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ValidationError::EmptyField("display_name"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ValidationError::InvalidCharacters {
            field: "display_name",
            detail: "control characters are not allowed",
        });
    }
    let count = trimmed.chars().count();
    if !(MIN_DISPLAY_NAME_LEN..=MAX_DISPLAY_NAME_LEN).contains(&count) {
        return Err(ValidationError::InvalidLength {
            field: "display_name",
            min: MIN_DISPLAY_NAME_LEN,
            max: MAX_DISPLAY_NAME_LEN,
            actual: count,
        });
    }
    Ok(trimmed.to_owned())
}

/// Validates password UTF-8 byte length (`8..=128` bytes) before hashing.
pub fn validate_password(raw: &str) -> Result<(), ValidationError> {
    let byte_len = raw.len();
    if !(MIN_PASSWORD_BYTES..=MAX_PASSWORD_BYTES).contains(&byte_len) {
        return Err(ValidationError::InvalidLength {
            field: "password",
            min: MIN_PASSWORD_BYTES,
            max: MAX_PASSWORD_BYTES,
            actual: byte_len,
        });
    }
    Ok(())
}

/// Trims and validates a device label (`0..=64` chars, no control characters).
pub fn validate_device_label(raw: &str) -> Result<String, ValidationError> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        return Err(ValidationError::InvalidCharacters {
            field: "device_label",
            detail: "control characters are not allowed",
        });
    }
    let count = trimmed.chars().count();
    if count > MAX_DEVICE_LABEL_LEN {
        return Err(ValidationError::InvalidLength {
            field: "device_label",
            min: 0,
            max: MAX_DEVICE_LABEL_LEN,
            actual: count,
        });
    }
    Ok(trimmed.to_owned())
}

/// Trims and validates a group chat title (`1..=80` chars, no control characters).
pub fn validate_group_title(raw: &str) -> Result<String, ValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ValidationError::EmptyField("title"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ValidationError::InvalidCharacters {
            field: "title",
            detail: "control characters are not allowed",
        });
    }
    let count = trimmed.chars().count();
    if !(MIN_GROUP_TITLE_LEN..=MAX_GROUP_TITLE_LEN).contains(&count) {
        return Err(ValidationError::InvalidLength {
            field: "title",
            min: MIN_GROUP_TITLE_LEN,
            max: MAX_GROUP_TITLE_LEN,
            actual: count,
        });
    }
    Ok(trimmed.to_owned())
}

/// Validates a message body and attachment count against Stage 1 limits.
pub fn validate_message_body(body: &str, attachment_count: usize) -> Result<(), ValidationError> {
    if body.contains('\0') {
        return Err(ValidationError::InvalidCharacters {
            field: "body",
            detail: "NUL byte is not allowed",
        });
    }
    let char_len = body.chars().count();
    if char_len > MAX_MESSAGE_LEN {
        return Err(ValidationError::InvalidLength {
            field: "body",
            min: 0,
            max: MAX_MESSAGE_LEN,
            actual: char_len,
        });
    }
    if attachment_count > MAX_ATTACHMENTS_PER_MSG {
        return Err(ValidationError::InvalidLength {
            field: "attachment_ids",
            min: 0,
            max: MAX_ATTACHMENTS_PER_MSG,
            actual: attachment_count,
        });
    }
    if body.trim().is_empty() && attachment_count == 0 {
        return Err(ValidationError::EmptyField("body"));
    }
    Ok(())
}

/// Validates `max_attachment_bytes` server setting (`1 MiB..=1 GiB`).
pub fn validate_max_attachment_bytes(bytes: i64) -> Result<(), ValidationError> {
    if !(MIN_ATTACHMENT_BYTES_SETTING..=MAX_ATTACHMENT_BYTES_SETTING).contains(&bytes) {
        return Err(ValidationError::OutOfRangeI64 {
            field: "max_attachment_bytes",
            min: MIN_ATTACHMENT_BYTES_SETTING,
            max: MAX_ATTACHMENT_BYTES_SETTING,
            actual: bytes,
        });
    }
    Ok(())
}

/// Sanitizes an uploaded filename by stripping NUL/control characters,
/// directory separators (`/` and `\`), and path traversal sequences (`..`),
/// clamping the result to [`MAX_FILENAME_LEN`] characters.
pub fn sanitize_filename(raw: &str) -> Result<String, ValidationError> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let basename = cleaned
        .split(['/', '\\'])
        .rfind(|seg| !seg.trim().is_empty())
        .unwrap_or("");

    let mut collapsed = basename.to_owned();
    while collapsed.contains("..") {
        collapsed = collapsed.replace("..", ".");
    }

    let trimmed = collapsed.trim().trim_matches('.');
    if trimmed.is_empty() {
        return Err(ValidationError::InvalidFilename(
            "filename is empty after sanitization",
        ));
    }

    let limited: String = trimmed.chars().take(MAX_FILENAME_LEN).collect();
    let final_name = limited.trim().trim_matches('.');
    if final_name.is_empty() {
        return Err(ValidationError::InvalidFilename(
            "filename is empty after clamping",
        ));
    }
    Ok(final_name.to_owned())
}

const VS15: char = '\u{FE0E}';
const VS16: char = '\u{FE0F}';
const ZWJ: char = '\u{200D}';
const KEYCAP: char = '\u{20E3}';

fn is_regional(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

/// Default emoji presentation (matches `rudis-text::emoji::cluster_len`).
fn is_presentation(c: char) -> bool {
    matches!(
        c as u32,
        0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F201
            | 0x1F21A
            | 0x1F22F
            | 0x1F232..=0x1F236
            | 0x1F238..=0x1F23A
            | 0x1F250..=0x1F251
            | 0x1F300..=0x1F320
            | 0x1F32D..=0x1F335
            | 0x1F337..=0x1F37C
            | 0x1F37E..=0x1F393
            | 0x1F3A0..=0x1F3CA
            | 0x1F3CF..=0x1F3D3
            | 0x1F3E0..=0x1F3F0
            | 0x1F3F4
            | 0x1F3F8..=0x1F43E
            | 0x1F440
            | 0x1F442..=0x1F4FC
            | 0x1F4FF..=0x1F53D
            | 0x1F54B..=0x1F54E
            | 0x1F550..=0x1F567
            | 0x1F57A
            | 0x1F595..=0x1F596
            | 0x1F5A4
            | 0x1F5FB..=0x1F64F
            | 0x1F680..=0x1F6C5
            | 0x1F6CC
            | 0x1F6D0..=0x1F6D2
            | 0x1F6D5..=0x1F6D7
            | 0x1F6DC..=0x1F6DF
            | 0x1F6EB..=0x1F6EC
            | 0x1F6F4..=0x1F6FC
            | 0x1F7E0..=0x1F7EB
            | 0x1F7F0
            | 0x1F90C..=0x1F93A
            | 0x1F93C..=0x1F945
            | 0x1F947..=0x1F9FF
            | 0x1FA70..=0x1FAFF
            | 0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
    )
}

/// Returns `true` if `c` (with lookahead `next`) can legally follow a ZWJ (`\u{200D}`)
/// in an emoji ZWJ sequence.
fn is_valid_zwj_component(c: char, next: Option<char>) -> bool {
    if next == Some(VS15) || matches!(c, '\u{1F3FB}'..='\u{1F3FF}') {
        return false;
    }
    if is_presentation(c) {
        return true;
    }
    let is_text_emoji_symbol = matches!(
        c as u32,
        0x2194..=0x2199
            | 0x2600..=0x27BF
            | 0x2B05..=0x2B07
            | 0x1F300..=0x1F3FA
            | 0x1F400..=0x1FAFF
    );
    is_text_emoji_symbol && (next == Some(VS16) || matches!(c as u32, 0x2640 | 0x2642))
}

/// Byte length of the emoji cluster at the start of `s`, matching
/// `rudis-text::emoji::cluster_len`.
fn emoji_cluster_len(s: &str) -> Option<usize> {
    let mut chars = s.chars();
    let c0 = chars.next()?;
    let next = chars.next();
    if is_regional(c0) {
        return Some(match next {
            Some(n) if is_regional(n) => c0.len_utf8() + n.len_utf8(),
            _ => c0.len_utf8(),
        });
    }
    if next == Some(VS15) || !(is_presentation(c0) || next == Some(VS16)) {
        return None;
    }
    let mut end = c0.len_utf8();
    while let Some(c) = s[end..].chars().next() {
        match c {
            VS16 | KEYCAP | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0020}'..='\u{E007F}' => {
                end += c.len_utf8();
            }
            ZWJ => {
                let after_zwj = end + c.len_utf8();
                let mut rest = s[after_zwj..].chars();
                let Some(n) = rest.next() else {
                    break;
                };
                if !is_valid_zwj_component(n, rest.next()) {
                    break;
                }
                end = after_zwj + n.len_utf8();
            }
            _ => break,
        }
    }
    Some(end)
}

/// Returns `true` if `s` consists of exactly one emoji cluster within
/// [`MAX_EMOJI_LEN`] characters, consistent with `rudis-text::emoji::cluster_len`.
#[must_use]
pub fn is_single_emoji_cluster(s: &str) -> bool {
    if s.is_empty()
        || s.ends_with(ZWJ)
        || s.chars().any(char::is_control)
        || s.chars().count() > MAX_EMOJI_LEN
    {
        return false;
    }
    emoji_cluster_len(s) == Some(s.len())
}

/// Validates a reaction emoji string using [`is_single_emoji_cluster`].
pub fn validate_reaction_emoji(s: &str) -> Result<(), ValidationError> {
    if is_single_emoji_cluster(s) {
        Ok(())
    } else {
        Err(ValidationError::InvalidEmoji)
    }
}

fn is_json_primitive(value: &serde_json::Value) -> bool {
    matches!(
        value,
        serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_)
    )
}

fn json_value_contains_nul(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => s.contains('\0'),
        serde_json::Value::Array(items) => items.iter().any(json_value_contains_nul),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains('\0') || json_value_contains_nul(v)),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            false
        }
    }
}

fn validate_shallow_json_object(
    field: &'static str,
    value: &serde_json::Value,
    max_keys: usize,
    max_bytes: usize,
) -> Result<(), ValidationError> {
    let Some(map) = value.as_object() else {
        return Err(ValidationError::InvalidJson {
            field,
            detail: "must be a JSON object",
        });
    };
    if map.len() > max_keys {
        return Err(ValidationError::InvalidLength {
            field,
            min: 0,
            max: max_keys,
            actual: map.len(),
        });
    }
    for v in map.values() {
        let valid_depth = match v {
            serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_) => true,
            serde_json::Value::Array(items) => items.iter().all(is_json_primitive),
            serde_json::Value::Object(nested) => nested.values().all(is_json_primitive),
        };
        if !valid_depth {
            return Err(ValidationError::InvalidJson {
                field,
                detail: "nesting depth exceeds maximum of 2",
            });
        }
    }
    if json_value_contains_nul(value) {
        return Err(ValidationError::InvalidCharacters {
            field,
            detail: "NUL byte is not allowed",
        });
    }
    let bytes = serde_json::to_vec(value)
        .map_err(|_| ValidationError::InvalidJson {
            field,
            detail: "failed to serialize JSON",
        })?
        .len();
    if bytes > max_bytes {
        return Err(ValidationError::InvalidLength {
            field,
            min: 0,
            max: max_bytes,
            actual: bytes,
        });
    }
    Ok(())
}

fn validate_telemetry_opt_str(
    prefix: &str,
    field: &str,
    value: Option<&str>,
    max_len: usize,
) -> Result<(), String> {
    if let Some(s) = value {
        if s.chars().any(char::is_control) {
            return Err(format!("{prefix}{field} contains control characters"));
        }
        let len = s.chars().count();
        if len > max_len {
            return Err(format!(
                "{prefix}{field} length {len} exceeds maximum of {max_len}"
            ));
        }
    }
    Ok(())
}

fn validate_telemetry_event_with_prefix(
    prefix: &str,
    ev: &TelemetryEventInput,
) -> Result<(), String> {
    if let Some(ms) = ev.rtt_ms
        && ms > MAX_TELEMETRY_MS
    {
        return Err(format!(
            "{prefix}rtt_ms {ms} exceeds maximum of {MAX_TELEMETRY_MS}"
        ));
    }
    if let Some(ms) = ev.jitter_ms
        && ms > MAX_TELEMETRY_MS
    {
        return Err(format!(
            "{prefix}jitter_ms {ms} exceeds maximum of {MAX_TELEMETRY_MS}"
        ));
    }
    if let Some(ms) = ev.message_e2e_ms
        && ms > MAX_TELEMETRY_MS
    {
        return Err(format!(
            "{prefix}message_e2e_ms {ms} exceeds maximum of {MAX_TELEMETRY_MS}"
        ));
    }
    if let Some(pct) = ev.packet_loss_pct
        && (!pct.is_finite() || !(0.0..=100.0).contains(&pct))
    {
        return Err(format!(
            "{prefix}packet_loss_pct must be finite and within 0.0..=100.0"
        ));
    }

    validate_telemetry_opt_str(
        prefix,
        "error_code",
        ev.error_code.as_deref(),
        MAX_TELEMETRY_ERROR_CODE_LEN,
    )?;
    validate_telemetry_opt_str(
        prefix,
        "client_version",
        ev.client_version.as_deref(),
        MAX_TELEMETRY_META_LEN,
    )?;
    validate_telemetry_opt_str(
        prefix,
        "platform",
        ev.platform.as_deref(),
        MAX_TELEMETRY_META_LEN,
    )?;
    validate_telemetry_opt_str(
        prefix,
        "session_id",
        ev.session_id.as_deref(),
        MAX_TELEMETRY_SESSION_ID_LEN,
    )?;
    validate_telemetry_opt_str(
        prefix,
        "os_version",
        ev.os_version.as_deref(),
        MAX_TELEMETRY_OS_VERSION_LEN,
    )?;

    if let Some(detail) = ev.detail.as_deref() {
        if detail.contains('\0') {
            return Err(format!("{prefix}detail contains NUL byte"));
        }
        let len = detail.chars().count();
        if len > MAX_TELEMETRY_DETAIL_LEN {
            return Err(format!(
                "{prefix}detail length {len} exceeds maximum of {MAX_TELEMETRY_DETAIL_LEN}"
            ));
        }
    }

    if let Some(metrics) = ev.metrics_json.as_ref() {
        validate_shallow_json_object(
            "metrics_json",
            metrics,
            MAX_TELEMETRY_METRICS_JSON_KEYS,
            MAX_TELEMETRY_METRICS_JSON_BYTES,
        )
        .map_err(|err| format!("{prefix}{err}"))?;
    }

    Ok(())
}

/// Validates a single client telemetry event against protocol size, range, and character limits.
pub fn validate_telemetry_event(ev: &TelemetryEventInput) -> Result<(), String> {
    validate_telemetry_event_with_prefix("", ev)
}

/// Validates a client telemetry batch against protocol size, range, and character limits.
pub fn validate_telemetry_batch(batch: &TelemetryBatchRequest) -> Result<(), String> {
    if batch.events.is_empty() {
        return Err("telemetry batch must not be empty".to_owned());
    }
    if batch.events.len() > MAX_TELEMETRY_BATCH_EVENTS {
        return Err(format!(
            "telemetry batch size {} exceeds maximum of {MAX_TELEMETRY_BATCH_EVENTS}",
            batch.events.len()
        ));
    }

    for (idx, ev) in batch.events.iter().enumerate() {
        let prefix = format!("events[{idx}].");
        validate_telemetry_event_with_prefix(&prefix, ev)?;
    }

    Ok(())
}

fn validate_opt_meta_str(
    field: &'static str,
    value: Option<&str>,
    max_len: usize,
) -> Result<(), ValidationError> {
    if let Some(s) = value {
        if s.chars().any(char::is_control) {
            return Err(ValidationError::InvalidCharacters {
                field,
                detail: "control characters are not allowed",
            });
        }
        let len = s.chars().count();
        if len > max_len {
            return Err(ValidationError::InvalidLength {
                field,
                min: 0,
                max: max_len,
                actual: len,
            });
        }
    }
    Ok(())
}

/// Validates a client diagnostic report request against protocol limits.
pub fn validate_diagnostic_report(req: &DiagnosticReportRequest) -> Result<(), ValidationError> {
    if req.summary.contains('\0') {
        return Err(ValidationError::InvalidCharacters {
            field: "summary",
            detail: "NUL byte is not allowed",
        });
    }
    if req.summary.trim().is_empty() {
        return Err(ValidationError::EmptyField("summary"));
    }
    let summary_len = req.summary.chars().count();
    if summary_len > MAX_DIAGNOSTIC_SUMMARY_LEN {
        return Err(ValidationError::InvalidLength {
            field: "summary",
            min: 1,
            max: MAX_DIAGNOSTIC_SUMMARY_LEN,
            actual: summary_len,
        });
    }

    if req.log_excerpt.contains('\0') {
        return Err(ValidationError::InvalidCharacters {
            field: "log_excerpt",
            detail: "NUL byte is not allowed",
        });
    }
    let log_bytes = req.log_excerpt.len();
    if log_bytes > MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES {
        return Err(ValidationError::InvalidLength {
            field: "log_excerpt",
            min: 0,
            max: MAX_DIAGNOSTIC_LOG_EXCERPT_BYTES,
            actual: log_bytes,
        });
    }

    validate_opt_meta_str(
        "client_version",
        req.client_version.as_deref(),
        MAX_TELEMETRY_META_LEN,
    )?;
    validate_opt_meta_str("platform", req.platform.as_deref(), MAX_TELEMETRY_META_LEN)?;
    validate_opt_meta_str(
        "os_version",
        req.os_version.as_deref(),
        MAX_TELEMETRY_OS_VERSION_LEN,
    )?;

    if let Some(metadata) = req.metadata_json.as_ref() {
        validate_shallow_json_object(
            "metadata_json",
            metadata,
            MAX_TELEMETRY_METRICS_JSON_KEYS,
            MAX_DIAGNOSTIC_METADATA_JSON_BYTES,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zwj_emoji_accepts_valid_sequences() {
        let valid = [
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}", // 👨‍👩‍👧‍👦
            "\u{1F469}\u{200D}\u{1F4BB}",                                   // 👩‍💻
            "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}",                           // 🏳️‍🌈
            "\u{2764}\u{FE0F}\u{200D}\u{1F525}",                            // ❤️‍🔥
            "\u{1F3C3}\u{200D}\u{2640}\u{FE0F}",                            // 🏃‍♀️
            "\u{1F469}\u{200D}\u{2764}\u{FE0F}\u{200D}\u{1F468}",           // 👩‍❤️‍👨
            "\u{1F636}\u{200D}\u{1F32B}\u{FE0F}",                           // 😶‍🌫️
            "\u{1F3F4}\u{200D}\u{2620}\u{FE0F}",                            // 🏴‍☠️
            "\u{1F642}\u{200D}\u{2194}\u{FE0F}",                            // 🙂‍↔️
        ];
        for emoji in valid {
            assert!(
                is_single_emoji_cluster(emoji),
                "expected valid ZWJ emoji to pass: {emoji:?}"
            );
            assert!(
                validate_reaction_emoji(emoji).is_ok(),
                "expected validate_reaction_emoji to accept: {emoji:?}"
            );
        }
    }

    #[test]
    fn zwj_emoji_rejects_non_emoji_and_dangling_suffixes() {
        let invalid = [
            "\u{1F469}\u{200D}A",                 // Latin letter after ZWJ
            "\u{1F469}\u{200D}A\u{FE0F}",         // Latin letter + VS16 after ZWJ
            "\u{1F600}\u{200D}\u{0301}",          // combining mark after ZWJ
            "\u{1F469}\u{200D}",                  // trailing ZWJ
            "\u{1F600}\u{200D}\u{200D}\u{1F600}", // double ZWJ
            "\u{1F600}\u{200D}\u{FE0F}",          // ZWJ + VS16 without emoji component
            "\u{1F600}\u{200D}\u{1F3FB}",         // ZWJ + skin tone modifier
            "\u{1F600}\u{200D}\u{2764}\u{FE0E}",  // ZWJ + text presentation VS15
        ];
        for bad in invalid {
            assert!(
                !is_single_emoji_cluster(bad),
                "expected invalid ZWJ sequence to fail: {bad:?}"
            );
            assert_eq!(
                validate_reaction_emoji(bad),
                Err(ValidationError::InvalidEmoji),
                "expected InvalidEmoji for: {bad:?}"
            );
        }

        // Verify emoji_cluster_len itself stops before an invalid or trailing ZWJ.
        assert_eq!(
            emoji_cluster_len("\u{1F469}\u{200D}"),
            Some('\u{1F469}'.len_utf8())
        );
        assert_eq!(
            emoji_cluster_len("\u{1F469}\u{200D}A"),
            Some('\u{1F469}'.len_utf8())
        );
        assert_eq!(
            emoji_cluster_len("\u{1F600}\u{200D}\u{0301}"),
            Some('\u{1F600}'.len_utf8())
        );
    }
}
