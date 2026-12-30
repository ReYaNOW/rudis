//! Shared API error envelope and machine-readable error codes.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Machine-readable error codes returned by `rudis-server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    BadRequest,
    ValidationError,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    PayloadTooLarge,
    RateLimited,
    InternalError,
    ServiceUnavailable,
    InvalidCredentials,
    UsernameTaken,
    InviteRequired,
    InviteInvalid,
    GuestDisabled,
    UserDisabled,
    SessionRevoked,
    LastAdmin,
    AlreadyMember,
    NotMember,
    MessageDeleted,
    AttachmentInvalid,
    CallAlreadyExists,
    CallNotActive,
    LivekitUnavailable,
    UpdatesNotConfigured,
    UpdateManifestInvalid,
}

impl ErrorCode {
    /// Canonical HTTP status code associated with this error code.
    #[must_use]
    pub const fn http_status(self) -> u16 {
        match self {
            Self::BadRequest | Self::ValidationError | Self::AttachmentInvalid => 400,
            Self::Unauthorized | Self::InvalidCredentials | Self::SessionRevoked => 401,
            Self::Forbidden
            | Self::InviteRequired
            | Self::InviteInvalid
            | Self::GuestDisabled
            | Self::UserDisabled
            | Self::NotMember => 403,
            Self::NotFound | Self::UpdatesNotConfigured => 404,
            Self::Conflict
            | Self::UsernameTaken
            | Self::LastAdmin
            | Self::AlreadyMember
            | Self::MessageDeleted
            | Self::CallAlreadyExists
            | Self::CallNotActive => 409,
            Self::PayloadTooLarge => 413,
            Self::RateLimited => 429,
            Self::InternalError => 500,
            Self::ServiceUnavailable | Self::LivekitUnavailable | Self::UpdateManifestInvalid => {
                503
            }
        }
    }

    /// All variants of `ErrorCode` for exhaustive contract testing.
    pub const ALL: &'static [Self] = &[
        Self::BadRequest,
        Self::ValidationError,
        Self::Unauthorized,
        Self::Forbidden,
        Self::NotFound,
        Self::Conflict,
        Self::PayloadTooLarge,
        Self::RateLimited,
        Self::InternalError,
        Self::ServiceUnavailable,
        Self::InvalidCredentials,
        Self::UsernameTaken,
        Self::InviteRequired,
        Self::InviteInvalid,
        Self::GuestDisabled,
        Self::UserDisabled,
        Self::SessionRevoked,
        Self::LastAdmin,
        Self::AlreadyMember,
        Self::NotMember,
        Self::MessageDeleted,
        Self::AttachmentInvalid,
        Self::CallAlreadyExists,
        Self::CallNotActive,
        Self::LivekitUnavailable,
        Self::UpdatesNotConfigured,
        Self::UpdateManifestInvalid,
    ];
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::BadRequest => "BAD_REQUEST",
            Self::ValidationError => "VALIDATION_ERROR",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::Forbidden => "FORBIDDEN",
            Self::NotFound => "NOT_FOUND",
            Self::Conflict => "CONFLICT",
            Self::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            Self::RateLimited => "RATE_LIMITED",
            Self::InternalError => "INTERNAL_ERROR",
            Self::ServiceUnavailable => "SERVICE_UNAVAILABLE",
            Self::InvalidCredentials => "INVALID_CREDENTIALS",
            Self::UsernameTaken => "USERNAME_TAKEN",
            Self::InviteRequired => "INVITE_REQUIRED",
            Self::InviteInvalid => "INVITE_INVALID",
            Self::GuestDisabled => "GUEST_DISABLED",
            Self::UserDisabled => "USER_DISABLED",
            Self::SessionRevoked => "SESSION_REVOKED",
            Self::LastAdmin => "LAST_ADMIN",
            Self::AlreadyMember => "ALREADY_MEMBER",
            Self::NotMember => "NOT_MEMBER",
            Self::MessageDeleted => "MESSAGE_DELETED",
            Self::AttachmentInvalid => "ATTACHMENT_INVALID",
            Self::CallAlreadyExists => "CALL_ALREADY_EXISTS",
            Self::CallNotActive => "CALL_NOT_ACTIVE",
            Self::LivekitUnavailable => "LIVEKIT_UNAVAILABLE",
            Self::UpdatesNotConfigured => "UPDATES_NOT_CONFIGURED",
            Self::UpdateManifestInvalid => "UPDATE_MANIFEST_INVALID",
        };
        f.write_str(s)
    }
}

/// Uniform JSON error envelope returned on HTTP errors and WS `Error` frames.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_call_id: Option<Uuid>,
}

impl ApiError {
    /// Creates an `ApiError` without an `active_call_id`.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            active_call_id: None,
        }
    }

    /// Creates a `409 CALL_ALREADY_EXISTS` error carrying the existing call ID
    /// for DM call glare resolution.
    #[must_use]
    pub fn call_already_exists(message: impl Into<String>, active_call_id: Uuid) -> Self {
        Self {
            code: ErrorCode::CallAlreadyExists,
            message: message.into(),
            active_call_id: Some(active_call_id),
        }
    }
}
