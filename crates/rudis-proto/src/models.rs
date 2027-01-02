//! Frozen Stage 1 REST DTOs and query models.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::validation::{
    DEFAULT_MESSAGES_LIMIT, DEFAULT_SEARCH_LIMIT, MAX_MESSAGES_LIMIT, MAX_SEARCH_LIMIT,
    MAX_SEARCH_QUERY_LEN, ValidationError,
};

// ---------------------------------------------------------------------------
// Health & server info
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyStatus {
    Ok,
    Degraded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyResponse {
    pub postgres: DependencyStatus,
    pub livekit: DependencyStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfoDto {
    pub server_name: String,
    pub require_invite_code: bool,
    pub allow_guest_join: bool,
    pub max_attachment_bytes: i64,
    pub proto_version: u32,
}

// ---------------------------------------------------------------------------
// Domain enums
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserKind {
    Registered,
    Guest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    Dm,
    Group,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatMemberRole {
    Owner,
    Member,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentUploadMode {
    Image,
    #[default]
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallKind {
    Dm,
    Group,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    Ringing,
    Active,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallParticipantState {
    Ringing,
    Joined,
    Declined,
    Left,
}

// ---------------------------------------------------------------------------
// Auth & users
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserDto {
    pub id: Uuid,
    pub username: Option<String>,
    pub display_name: String,
    pub kind: UserKind,
    pub is_admin: bool,
    pub disabled_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSummaryDto {
    pub id: Uuid,
    pub username: Option<String>,
    pub display_name: String,
    pub kind: UserKind,
    pub online: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthTokensDto {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in_secs: u64,
    pub session_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResponse {
    pub user: UserDto,
    pub tokens: AuthTokensDto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub display_name: String,
    pub password: String,
    pub device_label: String,
    #[serde(default)]
    pub invite_code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestLoginRequest {
    pub display_name: String,
    pub device_label: String,
    #[serde(default)]
    pub invite_code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    pub device_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogoutRequest {
    #[serde(default)]
    pub refresh_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsTicketResponse {
    pub ticket: String,
    pub expires_in_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProfileRequest {
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeGuestRequest {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub display_name: Option<String>,
}

// ---------------------------------------------------------------------------
// Chats & members
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMemberDto {
    pub user_id: Uuid,
    pub username: Option<String>,
    pub display_name: String,
    pub kind: UserKind,
    pub role: ChatMemberRole,
    pub online: bool,
    pub joined_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDto {
    pub id: Uuid,
    pub kind: ChatKind,
    pub title: Option<String>,
    pub members: Vec<ChatMemberDto>,
    pub last_msg_seq: i64,
    pub last_event_seq: i64,
    pub last_read_seq: i64,
    pub unread_count: u64,
    pub muted_until: Option<DateTime<Utc>>,
    pub last_message: Option<MessageDto>,
    pub active_call: Option<CallSummaryDto>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateDmRequest {
    pub peer_user_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateGroupRequest {
    pub title: String,
    #[serde(default)]
    pub member_ids: Vec<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateChatRequest {
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddChatMemberRequest {
    pub user_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkReadRequest {
    pub last_read_seq: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkReadResponse {
    pub chat_id: Uuid,
    pub last_read_seq: i64,
    pub unread_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuteChatRequest {
    pub muted_until: Option<DateTime<Utc>>,
}

// ---------------------------------------------------------------------------
// Messages, attachments, reactions, pagination, search
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDto {
    pub id: Uuid,
    pub chat_id: Uuid,
    pub uploader_id: Uuid,
    pub kind: AttachmentKind,
    pub original_filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbhash: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_gif_key: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentUploadQuery {
    #[serde(default)]
    pub mode: AttachmentUploadMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionDto {
    pub emoji: String,
    pub user_ids: Vec<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDto {
    pub id: Uuid,
    pub chat_id: Uuid,
    pub seq: i64,
    pub sender_id: Uuid,
    pub client_msg_id: Uuid,
    pub reply_to_id: Option<Uuid>,
    pub body: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentDto>,
    #[serde(default)]
    pub reactions: Vec<ReactionDto>,
    pub created_at: DateTime<Utc>,
    pub edited_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Pagination query for `GET /api/v1/chats/{chat_id}/messages`.
///
/// `before_seq`, `after_seq`, and `around_seq` are mutually exclusive.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesQuery {
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub around_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

impl MessagesQuery {
    /// Validates mutual exclusivity of cursor parameters, cursor positivity,
    /// and limit bounds, returning the effective limit (`1..=100`, default 50).
    pub fn validate(&self) -> Result<u32, ValidationError> {
        let cursor_count = usize::from(self.before_seq.is_some())
            + usize::from(self.after_seq.is_some())
            + usize::from(self.around_seq.is_some());
        if cursor_count > 1 {
            return Err(ValidationError::MultipleCursors);
        }
        for (field, value) in [
            ("before_seq", self.before_seq),
            ("after_seq", self.after_seq),
            ("around_seq", self.around_seq),
        ] {
            if let Some(seq) = value
                && seq <= 0
            {
                return Err(ValidationError::OutOfRangeI64 {
                    field,
                    min: 1,
                    max: i64::MAX,
                    actual: seq,
                });
            }
        }
        let limit = self.limit.unwrap_or(DEFAULT_MESSAGES_LIMIT);
        if !(1..=MAX_MESSAGES_LIMIT).contains(&limit) {
            return Err(ValidationError::LimitOutOfRange {
                min: 1,
                max: MAX_MESSAGES_LIMIT,
                actual: limit,
            });
        }
        Ok(limit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesPageResponse {
    pub messages: Vec<MessageDto>,
    pub has_more_before: bool,
    pub has_more_after: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub client_msg_id: Uuid,
    pub body: String,
    #[serde(default)]
    pub reply_to_id: Option<Uuid>,
    #[serde(default)]
    pub attachment_ids: Vec<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditMessageRequest {
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMessagesQuery {
    pub q: String,
    #[serde(default)]
    pub limit: Option<u32>,
}

impl SearchMessagesQuery {
    /// Validates search query text and limit bounds, returning the effective limit.
    pub fn validate(&self) -> Result<u32, ValidationError> {
        if self.q.contains('\0') {
            return Err(ValidationError::InvalidCharacters {
                field: "q",
                detail: "NUL byte is not allowed",
            });
        }
        if self.q.trim().is_empty() {
            return Err(ValidationError::EmptyField("q"));
        }
        let char_len = self.q.chars().count();
        if char_len > MAX_SEARCH_QUERY_LEN {
            return Err(ValidationError::InvalidLength {
                field: "q",
                min: 1,
                max: MAX_SEARCH_QUERY_LEN,
                actual: char_len,
            });
        }
        let limit = self.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
        if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
            return Err(ValidationError::LimitOutOfRange {
                min: 1,
                max: MAX_SEARCH_LIMIT,
                actual: limit,
            });
        }
        Ok(limit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMessagesResponse {
    pub messages: Vec<MessageDto>,
}

// ---------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallParticipantDto {
    pub user_id: Uuid,
    pub state: CallParticipantState,
    pub muted: bool,
    pub deafened: bool,
    pub camera_on: bool,
    pub joined_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSummaryDto {
    pub id: Uuid,
    pub chat_id: Uuid,
    pub kind: CallKind,
    pub status: CallStatus,
    pub started_by: Uuid,
    pub started_at: DateTime<Utc>,
    pub participants: Vec<CallParticipantDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallDto {
    pub id: Uuid,
    pub chat_id: Uuid,
    pub kind: CallKind,
    pub status: CallStatus,
    pub livekit_room: String,
    pub started_by: Uuid,
    pub started_at: DateTime<Utc>,
    pub activated_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<String>,
    pub participants: Vec<CallParticipantDto>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartCallRequest {
    #[serde(default)]
    pub with_video: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallTokenResponse {
    pub call_id: Uuid,
    pub livekit_url: String,
    pub token: String,
    pub expires_in_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartCallResponse {
    pub call: CallDto,
    pub livekit_url: String,
    pub token: String,
    pub expires_in_secs: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCallStateRequest {
    #[serde(default)]
    pub muted: Option<bool>,
    #[serde(default)]
    pub deafened: Option<bool>,
    #[serde(default)]
    pub camera_on: Option<bool>,
}

/// Maximum valid WebRTC RTT reported in call peer telemetry (milliseconds).
pub const CALL_TELEMETRY_MAX_RTT_MS: u32 = 60_000;
/// Minimum allowed VAD threshold in dBFS.
pub const VAD_THRESHOLD_MIN_DB: f32 = -60.0;
/// Maximum allowed VAD threshold in dBFS.
pub const VAD_THRESHOLD_MAX_DB: f32 = -10.0;
/// Minimum allowed VAD threshold in tenths of dBFS (`-60.0 dBFS`).
pub const VAD_THRESHOLD_MIN_TENTHS: i16 = -600;
/// Maximum allowed VAD threshold in tenths of dBFS (`-10.0 dBFS`).
pub const VAD_THRESHOLD_MAX_TENTHS: i16 = -100;
/// Minimum allowed microphone input gain multiplier.
pub const MIC_GAIN_MIN: f32 = 0.0;
/// Maximum allowed microphone input gain multiplier.
pub const MIC_GAIN_MAX: f32 = 2.0;
/// Maximum allowed microphone input gain in permille (`2.0`).
pub const MIC_GAIN_MAX_PERMILLE: u16 = 2000;

/// Converts a VAD threshold in dBFS (`-60.0..=-10.0`) to tenths of dBFS (`-600..=-100`).
/// Returns `None` for non-finite or out-of-range values.
#[must_use]
pub fn vad_db_to_tenths(db: f32) -> Option<i16> {
    if !db.is_finite() || !(VAD_THRESHOLD_MIN_DB..=VAD_THRESHOLD_MAX_DB).contains(&db) {
        return None;
    }
    let tenths = (db * 10.0).round() as i16;
    if !(VAD_THRESHOLD_MIN_TENTHS..=VAD_THRESHOLD_MAX_TENTHS).contains(&tenths) {
        return None;
    }
    Some(tenths)
}

/// Converts a VAD threshold in tenths of dBFS (`-600..=-100`) to dBFS (`-60.0..=-10.0`).
/// Returns `None` for out-of-range values.
#[must_use]
pub fn vad_tenths_to_db(tenths: i16) -> Option<f32> {
    if !(VAD_THRESHOLD_MIN_TENTHS..=VAD_THRESHOLD_MAX_TENTHS).contains(&tenths) {
        return None;
    }
    Some(f32::from(tenths) / 10.0)
}

/// Converts a microphone gain multiplier (`0.0..=2.0`) to permille (`0..=2000`).
/// Returns `None` for non-finite or out-of-range values.
#[must_use]
pub fn mic_gain_to_permille(gain: f32) -> Option<u16> {
    if !gain.is_finite() || !(MIC_GAIN_MIN..=MIC_GAIN_MAX).contains(&gain) {
        return None;
    }
    let permille = (gain * 1000.0).round() as u16;
    if permille > MIC_GAIN_MAX_PERMILLE {
        return None;
    }
    Some(permille)
}

/// Converts a microphone gain in permille (`0..=2000`) to a gain multiplier (`0.0..=2.0`).
/// Returns `None` for out-of-range values.
#[must_use]
pub fn mic_gain_permille_to_f32(permille: u16) -> Option<f32> {
    if permille > MIC_GAIN_MAX_PERMILLE {
        return None;
    }
    Some(f32::from(permille) / 1000.0)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpdateRemoteAudioRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vad_threshold_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_gain: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpdateRemoteAudioResponse {
    pub call_id: Uuid,
    pub target_user_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vad_threshold_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_gain: Option<f32>,
}

// ---------------------------------------------------------------------------
// Admin
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminSettingsDto {
    pub require_invite_code: bool,
    pub allow_guest_join: bool,
    pub max_attachment_bytes: i64,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminOverviewDto {
    pub settings: AdminSettingsDto,
    pub static_invite_code: String,
    pub total_users: u64,
    pub active_users: u64,
    pub online_users: u64,
    pub active_calls: u64,
    pub storage_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotateStaticInviteResponse {
    pub static_invite_code: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteDto {
    pub id: Uuid,
    pub code_preview: String,
    pub created_by: Uuid,
    pub max_uses: Option<i32>,
    pub uses_count: i32,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateInviteRequest {
    #[serde(default)]
    pub max_uses: Option<i32>,
    #[serde(default)]
    pub expires_in_hours: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateInviteResponse {
    pub invite: InviteDto,
    pub plaintext_code: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAdminSettingsRequest {
    #[serde(default)]
    pub require_invite_code: Option<bool>,
    #[serde(default)]
    pub allow_guest_join: Option<bool>,
    #[serde(default)]
    pub max_attachment_bytes: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAdminUserRequest {
    #[serde(default)]
    pub is_admin: Option<bool>,
    #[serde(default)]
    pub disabled: Option<bool>,
}

// ---------------------------------------------------------------------------
// GIF catalog, favorites, and chat import
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GifItemDto {
    pub id: String,
    pub title: String,
    pub gif_url: String,
    pub preview_url: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GifSearchResponse {
    pub configured: bool,
    pub items: Vec<GifItemDto>,
    pub has_next: bool,
    pub next_page: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GifCategoryDto {
    pub name: String,
    pub query: String,
    pub preview_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GifCategoriesResponse {
    pub configured: bool,
    pub categories: Vec<GifCategoryDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteGifDto {
    pub gif_key: String,
    pub title: String,
    pub attachment_id: Option<Uuid>,
    pub gif_url: String,
    pub preview_url: String,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddFavoriteGifRequest {
    pub gif_key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub attachment_id: Option<Uuid>,
    #[serde(default)]
    pub gif_url: String,
    #[serde(default)]
    pub preview_url: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportGifRequest {
    #[serde(default)]
    pub gif_url: Option<String>,
    #[serde(default)]
    pub attachment_id: Option<Uuid>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub gif_key: Option<String>,
}

// ---------------------------------------------------------------------------
// Stickers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StickerItemDto {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub sticker_url: String,
    #[serde(default)]
    pub preview_url: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StickerSearchResponse {
    pub configured: bool,
    pub items: Vec<StickerItemDto>,
    #[serde(default)]
    pub has_next: bool,
    #[serde(default)]
    pub next_page: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportStickerRequest {
    pub sticker_url: String,
    #[serde(default)]
    pub title: Option<String>,
}

// ---------------------------------------------------------------------------
// Telemetry
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryEventKind {
    CallSample,
    CallEnded,
    MessageE2e,
    WsError,
    RtcError,
    UploadError,
    AuthError,
    UpdateError,
    AudioGlitch,
    ScreenShareEvent,
    AppLifecycle,
}

impl TelemetryEventKind {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::CallSample => "call_sample",
            Self::CallEnded => "call_ended",
            Self::MessageE2e => "message_e2e",
            Self::WsError => "ws_error",
            Self::RtcError => "rtc_error",
            Self::UploadError => "upload_error",
            Self::AuthError => "auth_error",
            Self::UpdateError => "update_error",
            Self::AudioGlitch => "audio_glitch",
            Self::ScreenShareEvent => "screen_share_event",
            Self::AppLifecycle => "app_lifecycle",
        }
    }

    #[must_use]
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "call_sample" => Some(Self::CallSample),
            "call_ended" => Some(Self::CallEnded),
            "message_e2e" => Some(Self::MessageE2e),
            "ws_error" => Some(Self::WsError),
            "rtc_error" => Some(Self::RtcError),
            "upload_error" => Some(Self::UploadError),
            "auth_error" => Some(Self::AuthError),
            "update_error" => Some(Self::UpdateError),
            "audio_glitch" => Some(Self::AudioGlitch),
            "screen_share_event" => Some(Self::ScreenShareEvent),
            "app_lifecycle" => Some(Self::AppLifecycle),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_error(self) -> bool {
        matches!(
            self,
            Self::WsError
                | Self::RtcError
                | Self::UploadError
                | Self::AuthError
                | Self::UpdateError
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryEventInput {
    pub kind: TelemetryEventKind,
    pub occurred_at: DateTime<Utc>,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub jitter_ms: Option<u32>,
    #[serde(default)]
    pub packet_loss_pct: Option<f32>,
    #[serde(default)]
    pub message_e2e_ms: Option<u32>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_json: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryBatchRequest {
    pub events: Vec<TelemetryEventInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryBatchResponse {
    pub accepted: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminTelemetryErrorItemDto {
    pub occurred_at: DateTime<Utc>,
    pub kind: TelemetryEventKind,
    pub error_code: Option<String>,
    pub platform: Option<String>,
    pub client_version: Option<String>,
    pub username: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdminTelemetrySummaryDto {
    pub window_hours: u32,
    pub total_events: i64,
    pub active_reporters: i64,
    pub call_samples: i64,
    pub avg_rtt_ms: Option<f64>,
    pub p95_rtt_ms: Option<f64>,
    pub avg_jitter_ms: Option<f64>,
    pub p95_jitter_ms: Option<f64>,
    pub avg_packet_loss_pct: Option<f64>,
    pub p95_packet_loss_pct: Option<f64>,
    pub message_samples: i64,
    pub avg_message_e2e_ms: Option<f64>,
    pub p95_message_e2e_ms: Option<f64>,
    pub ws_errors: i64,
    pub rtc_errors: i64,
    pub upload_errors: i64,
    pub recent_errors: Vec<AdminTelemetryErrorItemDto>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdminTelemetryEventDto {
    pub id: i64,
    pub user_id: Uuid,
    pub username: String,
    pub kind: String,
    pub occurred_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    #[serde(default)]
    pub rtt_ms: Option<i32>,
    #[serde(default)]
    pub jitter_ms: Option<i32>,
    #[serde(default)]
    pub packet_loss_pct: Option<f32>,
    #[serde(default)]
    pub message_e2e_ms: Option<i32>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub call_id: Option<Uuid>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub os_version: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub metrics_json: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdminTelemetryEventsResponse {
    pub events: Vec<AdminTelemetryEventDto>,
    pub next_cursor: Option<i64>,
}

// ---------------------------------------------------------------------------
// Diagnostic reports
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticReportKind {
    Crash,
    ManualBundle,
}

impl DiagnosticReportKind {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::ManualBundle => "manual_bundle",
        }
    }

    #[must_use]
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "crash" => Some(Self::Crash),
            "manual_bundle" => Some(Self::ManualBundle),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticReportRequest {
    pub kind: DiagnosticReportKind,
    pub occurred_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<Uuid>,
    pub summary: String,
    pub log_excerpt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticReportResponse {
    pub id: i64,
    pub received_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminDiagnosticReportSummaryDto {
    pub id: i64,
    pub user_id: Uuid,
    pub username: String,
    pub kind: DiagnosticReportKind,
    pub occurred_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub os_version: Option<String>,
    #[serde(default)]
    pub call_id: Option<Uuid>,
    pub summary: String,
    pub log_excerpt_bytes: usize,
    #[serde(default)]
    pub metadata_json: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminDiagnosticReportsResponse {
    pub reports: Vec<AdminDiagnosticReportSummaryDto>,
    pub next_cursor: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminDiagnosticReportDetailDto {
    pub id: i64,
    pub user_id: Uuid,
    pub username: String,
    pub kind: DiagnosticReportKind,
    pub occurred_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub os_version: Option<String>,
    #[serde(default)]
    pub call_id: Option<Uuid>,
    pub summary: String,
    pub log_excerpt: String,
    #[serde(default)]
    pub metadata_json: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Link previews
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreviewBatchRequest {
    pub urls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreviewDto {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreviewBatchResponse {
    pub previews: Vec<LinkPreviewDto>,
}

// ---------------------------------------------------------------------------
// Network mode & low-bandwidth settings
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkModePreference {
    #[default]
    Auto,
    Normal,
    LowBandwidth,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkTransportClass {
    #[default]
    Unknown,
    WifiOrEthernet,
    Cellular,
    Offline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveNetworkMode {
    #[default]
    Normal,
    Survival,
}

// ---------------------------------------------------------------------------
// Resumable chunked attachment uploads
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumableUploadStatus {
    Uploading,
    Completed,
    Aborted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableUploadInitRequest {
    pub client_upload_id: Uuid,
    #[serde(default)]
    pub mode: AttachmentUploadMode,
    pub filename: String,
    pub mime_type: String,
    pub total_bytes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_expected: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableUploadInitResponse {
    pub upload_id: Uuid,
    pub chunk_size: u32,
    pub received_bytes: i64,
    pub status: ResumableUploadStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableUploadChunkResponse {
    pub upload_id: Uuid,
    pub received_bytes: i64,
    pub total_bytes: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableUploadConflict {
    pub received_bytes: i64,
}
