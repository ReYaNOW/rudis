//! Input canonicalization, protocol limits, and emoji cluster validation.

use thiserror::Error;

use crate::models::TelemetryBatchRequest;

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
                end += c.len_utf8();
                if let Some(n) = s[end..].chars().next() {
                    end += n.len_utf8();
                }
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

fn validate_telemetry_opt_str(
    idx: usize,
    field: &str,
    value: Option<&str>,
    max_len: usize,
) -> Result<(), String> {
    if let Some(s) = value {
        if s.chars().any(char::is_control) {
            return Err(format!("events[{idx}].{field} contains control characters"));
        }
        let len = s.chars().count();
        if len > max_len {
            return Err(format!(
                "events[{idx}].{field} length {len} exceeds maximum of {max_len}"
            ));
        }
    }
    Ok(())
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
        if let Some(ms) = ev.rtt_ms
            && ms > MAX_TELEMETRY_MS
        {
            return Err(format!(
                "events[{idx}].rtt_ms {ms} exceeds maximum of {MAX_TELEMETRY_MS}"
            ));
        }
        if let Some(ms) = ev.jitter_ms
            && ms > MAX_TELEMETRY_MS
        {
            return Err(format!(
                "events[{idx}].jitter_ms {ms} exceeds maximum of {MAX_TELEMETRY_MS}"
            ));
        }
        if let Some(ms) = ev.message_e2e_ms
            && ms > MAX_TELEMETRY_MS
        {
            return Err(format!(
                "events[{idx}].message_e2e_ms {ms} exceeds maximum of {MAX_TELEMETRY_MS}"
            ));
        }
        if let Some(pct) = ev.packet_loss_pct
            && (!pct.is_finite() || !(0.0..=100.0).contains(&pct))
        {
            return Err(format!(
                "events[{idx}].packet_loss_pct must be finite and within 0.0..=100.0"
            ));
        }

        validate_telemetry_opt_str(
            idx,
            "error_code",
            ev.error_code.as_deref(),
            MAX_TELEMETRY_ERROR_CODE_LEN,
        )?;
        validate_telemetry_opt_str(
            idx,
            "client_version",
            ev.client_version.as_deref(),
            MAX_TELEMETRY_META_LEN,
        )?;
        validate_telemetry_opt_str(
            idx,
            "platform",
            ev.platform.as_deref(),
            MAX_TELEMETRY_META_LEN,
        )?;
    }

    Ok(())
}
