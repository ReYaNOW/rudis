//! Asynchronous HTTP REST client for `rudis-server` with single-flight token refresh.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Method, Response, StatusCode};
use rudis_proto::{
    AddChatMemberRequest, AddFavoriteGifRequest, AdminOverviewDto, AdminSettingsDto,
    AdminTelemetrySummaryDto, ApiError, AttachmentDto, AttachmentUploadMode, AuthResponse,
    AuthTokensDto, CallTokenResponse, ChatDto, CreateDmRequest, CreateGroupRequest,
    CreateInviteRequest, CreateInviteResponse, DiagnosticReportRequest, DiagnosticReportResponse,
    EditMessageRequest, ErrorCode, FavoriteGifDto, GifCategoriesResponse, GifSearchResponse,
    GuestLoginRequest, HealthResponse, ImportGifRequest, ImportStickerRequest, InviteDto,
    LinkPreviewBatchRequest, LinkPreviewBatchResponse, LinkPreviewDto, LoginRequest, LogoutRequest,
    MAX_ATTACHMENT_BYTES_SETTING, MarkReadRequest, MarkReadResponse, MessageDto,
    MessagesPageResponse, MessagesQuery, MuteChatRequest, ReadyResponse, RefreshRequest,
    RegisterRequest, ResumableUploadChunkResponse, ResumableUploadConflict,
    ResumableUploadInitRequest, ResumableUploadInitResponse, ResumableUploadStatus,
    RotateStaticInviteResponse, SearchMessagesQuery, SearchMessagesResponse, SendMessageRequest,
    ServerInfoDto, StartCallRequest, StartCallResponse, StickerSearchResponse,
    TelemetryBatchRequest, TelemetryBatchResponse, UpdateAdminSettingsRequest,
    UpdateAdminUserRequest, UpdateCallStateRequest, UpdateChatRequest, UpdateProfileRequest,
    UpdateRemoteAudioRequest, UpdateRemoteAudioResponse, UpgradeGuestRequest, UserDto,
    UserSummaryDto, WsTicketResponse,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, RwLock};
use tokio_util::io::ReaderStream;
use url::Url;
use uuid::Uuid;

use crate::traits::PartFileStorage;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(20);
const ATTACHMENT_TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_ATTACHMENT_DOWNLOAD_BYTES: usize = MAX_ATTACHMENT_BYTES_SETTING as usize;
const MAX_AVATAR_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_PROBE_DOWNLOAD_BYTES: usize = 256 * 1024;
const MAX_RESUMABLE_CHUNK_BYTES: usize = 256 * 1024;
const MAX_UPLOAD_CONFLICT_RESYNCS: usize = 5;
const MAX_UPLOAD_CHUNK_RETRIES: usize = 3;
const MAX_UPLOAD_TOTAL_RETRIES: usize = 8;
const UPLOAD_CHUNK_RETRY_BACKOFFS_MS: [u64; MAX_UPLOAD_CHUNK_RETRIES] = [250, 750, 1500];
const MAX_PICKER_MEDIA_BYTES: usize = 12 * 1024 * 1024;
const MAX_JSON_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Active bandwidth probe measurement returned by [`HttpClient::network_probe`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeMeasurement {
    pub bytes_received: usize,
    pub elapsed: Duration,
    pub throughput_kbps: f64,
}

/// Result of [`HttpClient::download_avatar_conditional`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvatarFetchOutcome {
    NotModified,
    Downloaded {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

/// Parameters for [`HttpClient::download_attachment_resumable`].
#[derive(Clone, Debug)]
pub struct ResumableDownloadSpec<'a> {
    pub attachment_id: Uuid,
    pub part_key: &'a str,
    pub dest_rel_path: &'a str,
    pub expected_sha256: Option<&'a str>,
    pub if_range_etag: Option<&'a str>,
    pub max_allowed_bytes: u64,
}

/// Result of a verified [`HttpClient::download_attachment_resumable`] transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumableDownloadOutcome {
    pub total_bytes: u64,
    pub sha256_hex: String,
    pub resumed_from_bytes: u64,
}

/// Parameters for [`HttpClient::upload_attachment_resumable`].
#[derive(Clone, Debug)]
pub struct ResumableUploadSpec<'a> {
    pub chat_id: Uuid,
    pub client_upload_id: Uuid,
    pub mode: AttachmentUploadMode,
    pub filename: &'a str,
    pub mime_type: &'a str,
    pub sha256_expected: Option<&'a str>,
    pub chunk_size: usize,
}

/// Attachment variant reported by the server via `X-Rudis-Variant` (or known from fallback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentVariant {
    Preview,
    Original,
}

/// Payload and reported variant returned by [`HttpClient::download_attachment_preview_with_variant`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedAttachmentVariant {
    pub bytes: Vec<u8>,
    pub variant: Option<AttachmentVariant>,
}

/// Error returned by [`HttpClient`] operations.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("invalid server url: {0}")]
    InvalidUrl(String),
    #[error("api error ({status}): {error}")]
    Api { status: u16, error: ApiError },
    #[error("http status {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("invalid json response (status {status}): {detail}")]
    InvalidJson { status: u16, detail: String },
    #[error("network transport error: {0}")]
    Transport(String),
    #[error("no active session tokens")]
    NoSession,
    #[error("invalid request parameters: {0}")]
    Validation(String),
}

impl HttpError {
    /// HTTP status code if a response was received from the server.
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. }
            | Self::HttpStatus { status, .. }
            | Self::InvalidJson { status, .. } => Some(*status),
            Self::InvalidUrl(_) | Self::Transport(_) | Self::NoSession | Self::Validation(_) => {
                None
            }
        }
    }

    /// Machine-readable [`ErrorCode`] if the server returned an [`ApiError`] envelope.
    #[must_use]
    pub const fn api_code(&self) -> Option<ErrorCode> {
        match self {
            Self::Api { error, .. } => Some(error.code),
            _ => None,
        }
    }

    /// Returns `true` for HTTP 401 responses or missing session errors.
    #[must_use]
    pub const fn is_unauthorized(&self) -> bool {
        matches!(
            self,
            Self::NoSession | Self::Api { status: 401, .. } | Self::HttpStatus { status: 401, .. }
        )
    }

    /// Returns `true` when the server explicitly reported `SESSION_REVOKED`.
    #[must_use]
    pub const fn is_session_revoked(&self) -> bool {
        matches!(
            self,
            Self::Api {
                error: ApiError {
                    code: ErrorCode::SessionRevoked,
                    ..
                },
                ..
            }
        )
    }
}

/// Active session token pair held in memory by [`HttpClient`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub session_id: Uuid,
    pub expires_in_secs: u64,
}

impl From<AuthTokensDto> for SessionTokens {
    fn from(value: AuthTokensDto) -> Self {
        Self {
            access_token: value.access_token,
            refresh_token: value.refresh_token,
            session_id: value.session_id,
            expires_in_secs: value.expires_in_secs,
        }
    }
}

/// Callback invoked whenever [`HttpClient`] rotates tokens via `POST /auth/refresh`.
pub type TokenRefreshHook = Arc<dyn Fn(&SessionTokens) + Send + Sync>;

#[derive(Deserialize)]
#[serde(untagged)]
enum RefreshResponsePayload {
    Tokens(AuthTokensDto),
    Auth(AuthResponse),
}

struct TokenState {
    epoch: u64,
    tokens: Option<SessionTokens>,
}

/// Thread-safe HTTP client for `rudis-server` with single-flight `POST /auth/refresh`.
#[derive(Clone)]
pub struct HttpClient {
    base_url: Url,
    client: reqwest::Client,
    streaming_client: reqwest::Client,
    stall_timeout: Duration,
    tokens: Arc<RwLock<TokenState>>,
    refresh_lock: Arc<Mutex<()>>,
    on_token_refresh: Arc<RwLock<Option<TokenRefreshHook>>>,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("base_url", &self.base_url.as_str())
            .finish_non_exhaustive()
    }
}

impl HttpClient {
    /// Creates a new [`HttpClient`] targeting `server_url` (`http://` or `https://`).
    pub fn new(server_url: &str) -> Result<Self, HttpError> {
        let base_url = normalize_base_url(server_url)?;
        let mut builder = reqwest::Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .tcp_keepalive(Some(DEFAULT_TCP_KEEPALIVE))
            .tcp_nodelay(true)
            .redirect(reqwest::redirect::Policy::none());
        let mut streaming_builder = reqwest::Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .tcp_keepalive(Some(DEFAULT_TCP_KEEPALIVE))
            .tcp_nodelay(true)
            .redirect(reqwest::redirect::Policy::none());
        if is_loopback_url(&base_url) {
            builder = builder.no_proxy();
            streaming_builder = streaming_builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        let streaming_client = streaming_builder
            .build()
            .map_err(|err| HttpError::Transport(err.to_string()))?;

        Ok(Self {
            base_url,
            client,
            streaming_client,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            tokens: Arc::new(RwLock::new(TokenState {
                epoch: 0,
                tokens: None,
            })),
            refresh_lock: Arc::new(Mutex::new(())),
            on_token_refresh: Arc::new(RwLock::new(None)),
        })
    }

    /// Overrides the per-chunk stall timeout used for streaming downloads and chunk uploads.
    #[must_use]
    pub fn with_stall_timeout(mut self, timeout: Duration) -> Self {
        self.stall_timeout = timeout;
        self
    }

    /// Returns the normalized base server URL.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Builds the WebSocket endpoint URL (`/api/v1/ws`) derived from `base_url`.
    pub fn ws_url(&self) -> Result<Url, HttpError> {
        let mut url = self.endpoint(&["api", "v1", "ws"])?;
        let ws_scheme = match url.scheme() {
            "https" => "wss",
            "http" => "ws",
            other => {
                return Err(HttpError::InvalidUrl(format!(
                    "unsupported scheme: {other}"
                )));
            }
        };
        url.set_scheme(ws_scheme)
            .map_err(|()| HttpError::InvalidUrl("failed to switch scheme to ws/wss".to_string()))?;
        Ok(url)
    }

    /// Installs a hook notified whenever token refresh rotates the session tokens.
    pub async fn set_token_refresh_hook(&self, hook: Option<TokenRefreshHook>) {
        let mut guard = self.on_token_refresh.write().await;
        *guard = hook;
    }

    /// Replaces the in-memory session tokens and advances the session epoch.
    pub async fn set_tokens(&self, tokens: Option<SessionTokens>) {
        let mut guard = self.tokens.write().await;
        guard.epoch = guard.epoch.wrapping_add(1);
        guard.tokens = tokens;
    }

    /// Returns a clone of the current in-memory session tokens, if any.
    pub async fn tokens(&self) -> Option<SessionTokens> {
        self.tokens.read().await.tokens.clone()
    }

    /// Clears the in-memory session tokens and advances the session epoch.
    pub async fn clear_tokens(&self) {
        self.set_tokens(None).await;
    }

    // -----------------------------------------------------------------------
    // Health & server discovery (unauthenticated)
    // -----------------------------------------------------------------------

    pub async fn healthz(&self) -> Result<HealthResponse, HttpError> {
        let url = self.endpoint(&["healthz"])?;
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        parse_json_response(resp).await
    }

    pub async fn readyz(&self) -> Result<ReadyResponse, HttpError> {
        let url = self.endpoint(&["readyz"])?;
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        parse_json_response(resp).await
    }

    pub async fn server_info(&self) -> Result<ServerInfoDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "server", "info"])?;
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        parse_json_response(resp).await
    }

    // -----------------------------------------------------------------------
    // Auth & profile
    // -----------------------------------------------------------------------

    pub async fn register(&self, req: &RegisterRequest) -> Result<AuthResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "auth", "register"])?;
        let resp = self
            .client
            .post(url)
            .json(req)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        let auth: AuthResponse = parse_json_response(resp).await?;
        self.set_tokens(Some(SessionTokens::from(auth.tokens.clone())))
            .await;
        Ok(auth)
    }

    pub async fn guest_login(&self, req: &GuestLoginRequest) -> Result<AuthResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "auth", "guest"])?;
        let resp = self
            .client
            .post(url)
            .json(req)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        let auth: AuthResponse = parse_json_response(resp).await?;
        self.set_tokens(Some(SessionTokens::from(auth.tokens.clone())))
            .await;
        Ok(auth)
    }

    pub async fn login(&self, req: &LoginRequest) -> Result<AuthResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "auth", "login"])?;
        let resp = self
            .client
            .post(url)
            .json(req)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        let auth: AuthResponse = parse_json_response(resp).await?;
        self.set_tokens(Some(SessionTokens::from(auth.tokens.clone())))
            .await;
        Ok(auth)
    }

    /// Explicitly refreshes session tokens using the provided refresh token under the
    /// single-flight mutex (useful on cold start with a stored refresh token).
    pub async fn refresh_with_token(
        &self,
        refresh_token: &str,
    ) -> Result<SessionTokens, HttpError> {
        let _guard = self.refresh_lock.lock().await;
        self.execute_refresh(refresh_token).await
    }

    /// Calls `POST /api/v1/auth/logout` and always clears local in-memory tokens.
    ///
    /// If the access token is expired (`401`) and a refresh token is present, refreshes once
    /// without restoring local in-memory tokens and retries `POST /api/v1/auth/logout`.
    pub async fn logout(&self) -> Result<(), HttpError> {
        let tokens = {
            let mut guard = self.tokens.write().await;
            guard.epoch = guard.epoch.wrapping_add(1);
            guard.tokens.take()
        };
        let Some(tokens) = tokens else {
            return Ok(());
        };
        let url = self.endpoint(&["api", "v1", "auth", "logout"])?;
        let body = LogoutRequest {
            refresh_token: Some(tokens.refresh_token.clone()),
        };
        let resp = self
            .client
            .post(url.clone())
            .bearer_auth(&tokens.access_token)
            .json(&body)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;
        if resp.status() == StatusCode::UNAUTHORIZED && !tokens.refresh_token.is_empty() {
            let refresh_url = self.endpoint(&["api", "v1", "auth", "refresh"])?;
            let refresh_req = RefreshRequest {
                refresh_token: tokens.refresh_token,
            };
            let refresh_resp = self
                .client
                .post(refresh_url)
                .json(&refresh_req)
                .send()
                .await
                .map_err(|err| HttpError::Transport(err.to_string()))?;
            let payload: RefreshResponsePayload = parse_json_response(refresh_resp).await?;
            let dto = match payload {
                RefreshResponsePayload::Tokens(t) => t,
                RefreshResponsePayload::Auth(auth) => auth.tokens,
            };
            let retry_body = LogoutRequest {
                refresh_token: Some(dto.refresh_token),
            };
            let retry_resp = self
                .client
                .post(url)
                .bearer_auth(&dto.access_token)
                .json(&retry_body)
                .send()
                .await
                .map_err(|err| HttpError::Transport(err.to_string()))?;
            return parse_empty_response(retry_resp).await;
        }
        parse_empty_response(resp).await
    }

    pub async fn create_ws_ticket(&self) -> Result<WsTicketResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "ws-ticket"])?;
        self.send_authed_json(Method::POST, url, Option::<&()>::None)
            .await
    }

    pub async fn get_me(&self) -> Result<UserDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "me"])?;
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn update_profile(&self, req: &UpdateProfileRequest) -> Result<UserDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "me"])?;
        self.send_authed_json(Method::PATCH, url, Some(req)).await
    }

    pub async fn upgrade_guest(&self, req: &UpgradeGuestRequest) -> Result<UserDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "me", "upgrade"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn list_users(&self) -> Result<Vec<UserSummaryDto>, HttpError> {
        let url = self.endpoint(&["api", "v1", "users"])?;
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    // -----------------------------------------------------------------------
    // Chats & members
    // -----------------------------------------------------------------------

    pub async fn list_chats(&self) -> Result<Vec<ChatDto>, HttpError> {
        let url = self.endpoint(&["api", "v1", "chats"])?;
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn create_dm(&self, req: &CreateDmRequest) -> Result<ChatDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "chats", "dm"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn create_group(&self, req: &CreateGroupRequest) -> Result<ChatDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "chats", "group"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn update_chat(
        &self,
        chat_id: Uuid,
        req: &UpdateChatRequest,
    ) -> Result<ChatDto, HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg])?;
        self.send_authed_json(Method::PATCH, url, Some(req)).await
    }

    pub async fn add_chat_member(
        &self,
        chat_id: Uuid,
        req: &AddChatMemberRequest,
    ) -> Result<(), HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "members"])?;
        self.send_authed_empty(Method::POST, url, Some(req)).await
    }

    pub async fn remove_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> Result<(), HttpError> {
        let chat_seg = chat_id.to_string();
        let user_seg = user_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "members", &user_seg])?;
        self.send_authed_empty(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    pub async fn mark_read(
        &self,
        chat_id: Uuid,
        req: &MarkReadRequest,
    ) -> Result<MarkReadResponse, HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "read"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn mute_chat(&self, chat_id: Uuid, req: &MuteChatRequest) -> Result<(), HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "mute"])?;
        self.send_authed_empty(Method::PATCH, url, Some(req)).await
    }

    // -----------------------------------------------------------------------
    // Messages, reactions & search
    // -----------------------------------------------------------------------

    pub async fn get_messages(
        &self,
        chat_id: Uuid,
        query: &MessagesQuery,
    ) -> Result<MessagesPageResponse, HttpError> {
        query
            .validate()
            .map_err(|err| HttpError::Validation(err.to_string()))?;
        let chat_seg = chat_id.to_string();
        let mut url = self.endpoint(&["api", "v1", "chats", &chat_seg, "messages"])?;
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(seq) = query.before_seq {
                pairs.append_pair("before_seq", &seq.to_string());
            }
            if let Some(seq) = query.after_seq {
                pairs.append_pair("after_seq", &seq.to_string());
            }
            if let Some(seq) = query.around_seq {
                pairs.append_pair("around_seq", &seq.to_string());
            }
            if let Some(limit) = query.limit {
                pairs.append_pair("limit", &limit.to_string());
            }
        }
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn send_message(
        &self,
        chat_id: Uuid,
        req: &SendMessageRequest,
    ) -> Result<MessageDto, HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "messages"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn edit_message(
        &self,
        chat_id: Uuid,
        message_id: Uuid,
        req: &EditMessageRequest,
    ) -> Result<MessageDto, HttpError> {
        let chat_seg = chat_id.to_string();
        let msg_seg = message_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "messages", &msg_seg])?;
        self.send_authed_json(Method::PATCH, url, Some(req)).await
    }

    pub async fn delete_message(&self, chat_id: Uuid, message_id: Uuid) -> Result<(), HttpError> {
        let chat_seg = chat_id.to_string();
        let msg_seg = message_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "messages", &msg_seg])?;
        self.send_authed_empty(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    pub async fn add_reaction(
        &self,
        chat_id: Uuid,
        message_id: Uuid,
        emoji: &str,
    ) -> Result<(), HttpError> {
        let chat_seg = chat_id.to_string();
        let msg_seg = message_id.to_string();
        let url = self.endpoint(&[
            "api",
            "v1",
            "chats",
            &chat_seg,
            "messages",
            &msg_seg,
            "reactions",
            emoji,
        ])?;
        self.send_authed_empty(Method::PUT, url, Option::<&()>::None)
            .await
    }

    pub async fn remove_reaction(
        &self,
        chat_id: Uuid,
        message_id: Uuid,
        emoji: &str,
    ) -> Result<(), HttpError> {
        let chat_seg = chat_id.to_string();
        let msg_seg = message_id.to_string();
        let url = self.endpoint(&[
            "api",
            "v1",
            "chats",
            &chat_seg,
            "messages",
            &msg_seg,
            "reactions",
            emoji,
        ])?;
        self.send_authed_empty(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    pub async fn search_messages(
        &self,
        chat_id: Uuid,
        query: &SearchMessagesQuery,
    ) -> Result<SearchMessagesResponse, HttpError> {
        query
            .validate()
            .map_err(|err| HttpError::Validation(err.to_string()))?;
        let chat_seg = chat_id.to_string();
        let mut url = self.endpoint(&["api", "v1", "chats", &chat_seg, "search"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", &query.q);
            if let Some(limit) = query.limit {
                pairs.append_pair("limit", &limit.to_string());
            }
        }
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    // -----------------------------------------------------------------------
    // Attachments
    // -----------------------------------------------------------------------

    pub async fn upload_attachment(
        &self,
        chat_id: Uuid,
        filename: &str,
        mime_type: &str,
        bytes: Vec<u8>,
        mode: AttachmentUploadMode,
    ) -> Result<AttachmentDto, HttpError> {
        let chat_seg = chat_id.to_string();
        let mut url = self.endpoint(&["api", "v1", "chats", &chat_seg, "attachments"])?;
        let mode_str = match mode {
            AttachmentUploadMode::Image => "image",
            AttachmentUploadMode::File => "file",
        };
        url.query_pairs_mut().append_pair("mode", mode_str);

        let payload = Arc::new(bytes);
        let filename_owned = filename.to_string();
        let mime_owned = mime_type.to_string();

        let resp = self
            .send_authed_raw(|token| {
                let mut part = reqwest::multipart::Part::bytes((*payload).clone())
                    .file_name(filename_owned.clone());
                if let Ok(typed) = part.mime_str(&mime_owned) {
                    part = typed;
                } else {
                    part = reqwest::multipart::Part::bytes((*payload).clone())
                        .file_name(filename_owned.clone());
                }
                let form = reqwest::multipart::Form::new().part("file", part);
                self.client
                    .post(url.clone())
                    .timeout(ATTACHMENT_TRANSFER_TIMEOUT)
                    .bearer_auth(token)
                    .multipart(form)
            })
            .await?;
        parse_json_response(resp).await
    }

    pub async fn upload_attachment_from_path(
        &self,
        chat_id: Uuid,
        path: &Path,
        filename: &str,
        mime_type: &str,
        mode: AttachmentUploadMode,
    ) -> Result<AttachmentDto, HttpError> {
        let chat_seg = chat_id.to_string();
        let mut url = self.endpoint(&["api", "v1", "chats", &chat_seg, "attachments"])?;
        let mode_str = match mode {
            AttachmentUploadMode::Image => "image",
            AttachmentUploadMode::File => "file",
        };
        url.query_pairs_mut().append_pair("mode", mode_str);

        let filename_owned = filename.to_string();
        let valid_mime = if !mime_type.is_empty()
            && reqwest::multipart::Part::bytes(Vec::new())
                .mime_str(mime_type)
                .is_ok()
        {
            Some(mime_type.to_string())
        } else {
            None
        };

        let resp = self
            .send_authed_raw_async(|token| {
                let url = url.clone();
                let filename_owned = filename_owned.clone();
                let valid_mime = valid_mime.clone();
                async move {
                    let file = tokio::fs::File::open(path).await.map_err(|err| {
                        HttpError::Transport(format!("failed to open attachment file: {err}"))
                    })?;
                    let len = file
                        .metadata()
                        .await
                        .map_err(|err| {
                            HttpError::Transport(format!("failed to stat attachment file: {err}"))
                        })?
                        .len();
                    let body = reqwest::Body::wrap_stream(ReaderStream::new(file));
                    let part = reqwest::multipart::Part::stream_with_length(body, len)
                        .file_name(filename_owned);
                    let part = if let Some(mime) = valid_mime.as_deref() {
                        part.mime_str(mime).map_err(|err| {
                            HttpError::Validation(format!("invalid attachment mime type: {err}"))
                        })?
                    } else {
                        part
                    };
                    let form = reqwest::multipart::Form::new().part("file", part);
                    Ok(self
                        .client
                        .post(url)
                        .timeout(ATTACHMENT_TRANSFER_TIMEOUT)
                        .bearer_auth(token)
                        .multipart(form))
                }
            })
            .await?;
        parse_json_response(resp).await
    }

    pub(crate) fn attachment_url(&self, attachment_id: Uuid) -> Result<Url, HttpError> {
        let att_seg = attachment_id.to_string();
        self.endpoint(&["api", "v1", "attachments", &att_seg])
    }

    pub(crate) fn attachment_preview_url(&self, attachment_id: Uuid) -> Result<Url, HttpError> {
        let mut url = self.attachment_url(attachment_id)?;
        url.query_pairs_mut().append_pair("variant", "preview");
        Ok(url)
    }

    pub async fn download_attachment(&self, attachment_id: Uuid) -> Result<Vec<u8>, HttpError> {
        self.download_attachment_with_limit(attachment_id, MAX_ATTACHMENT_DOWNLOAD_BYTES)
            .await
    }

    /// Downloads an inline preview variant (`GET /api/v1/attachments/{id}?variant=preview`).
    ///
    /// Falls back to the original endpoint if an older server rejects the `variant` query
    /// parameter with `400 Bad Request`.
    pub async fn download_attachment_preview(
        &self,
        attachment_id: Uuid,
    ) -> Result<Vec<u8>, HttpError> {
        self.download_attachment_preview_with_variant(attachment_id)
            .await
            .map(|downloaded| downloaded.bytes)
    }

    /// Downloads an inline preview variant (`GET /api/v1/attachments/{id}?variant=preview`)
    /// and reports the `X-Rudis-Variant` response header when present.
    ///
    /// Falls back to the original endpoint if an older server rejects the `variant` query
    /// parameter with `400 Bad Request` (reporting `Some(AttachmentVariant::Original)`).
    pub async fn download_attachment_preview_with_variant(
        &self,
        attachment_id: Uuid,
    ) -> Result<DownloadedAttachmentVariant, HttpError> {
        let url = self.attachment_preview_url(attachment_id)?;
        let resp = self
            .send_authed_raw(|token| self.streaming_client.get(url.clone()).bearer_auth(token))
            .await?;
        let variant = parse_rudis_variant_header(resp.headers());
        match parse_bytes_response_capped_with_stall_timeout(
            resp,
            MAX_ATTACHMENT_DOWNLOAD_BYTES,
            self.stall_timeout,
        )
        .await
        {
            Ok(bytes) => Ok(DownloadedAttachmentVariant { bytes, variant }),
            Err(err) if err.status() == Some(400) => {
                let bytes = self.download_attachment(attachment_id).await?;
                Ok(DownloadedAttachmentVariant {
                    bytes,
                    variant: Some(AttachmentVariant::Original),
                })
            }
            Err(err) => Err(err),
        }
    }

    async fn download_attachment_with_limit(
        &self,
        attachment_id: Uuid,
        max_bytes: usize,
    ) -> Result<Vec<u8>, HttpError> {
        let url = self.attachment_url(attachment_id)?;
        let resp = self
            .send_authed_raw(|token| self.streaming_client.get(url.clone()).bearer_auth(token))
            .await?;
        parse_bytes_response_capped_with_stall_timeout(resp, max_bytes, self.stall_timeout).await
    }

    /// Streams `GET /api/v1/attachments/{id}` directly to `dest_path` without buffering the whole
    /// payload in memory, enforcing per-chunk stall timeout instead of a total transfer timeout.
    /// Removes `dest_path` if an I/O or transport error occurs mid-transfer.
    pub async fn download_attachment_to_path(
        &self,
        attachment_id: Uuid,
        dest_path: &Path,
    ) -> Result<u64, HttpError> {
        let att_seg = attachment_id.to_string();
        let url = self.endpoint(&["api", "v1", "attachments", &att_seg])?;
        let mut resp = self
            .send_authed_raw(|token| self.streaming_client.get(url.clone()).bearer_auth(token))
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let err_buf = read_error_body_capped(&mut resp, self.stall_timeout).await?;
            return Err(decode_error_body(status, &err_buf));
        }

        if let Some(parent) = dest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await.map_err(|err| {
                HttpError::Transport(format!("failed to create download dir: {err}"))
            })?;
        }
        let mut file = tokio::fs::File::create(dest_path).await.map_err(|err| {
            HttpError::Transport(format!("failed to create download file: {err}"))
        })?;

        let mut total_bytes = 0u64;
        let stream_res: Result<(), HttpError> = async {
            while let Some(chunk) =
                next_chunk_with_stall_timeout(&mut resp, self.stall_timeout).await?
            {
                let slice = chunk.as_ref();
                file.write_all(slice).await.map_err(|err| {
                    HttpError::Transport(format!("failed to write download file: {err}"))
                })?;
                total_bytes = total_bytes.saturating_add(slice.len() as u64);
            }
            file.flush().await.map_err(|err| {
                HttpError::Transport(format!("failed to flush download file: {err}"))
            })?;
            Ok(())
        }
        .await;

        if let Err(err) = stream_res {
            drop(file);
            let _ = tokio::fs::remove_file(dest_path).await;
            return Err(err);
        }
        Ok(total_bytes)
    }

    /// Streams `GET /api/v1/attachments/{id}` into [`PartFileStorage`] with `HTTP Range` resume,
    /// `If-Range` validation, per-chunk `20s` stall timeout, `Content-Range` verification,
    /// SHA-256 verification, and atomic commit.
    pub async fn download_attachment_resumable<F>(
        &self,
        spec: &ResumableDownloadSpec<'_>,
        part_storage: &dyn PartFileStorage,
        mut on_progress: F,
    ) -> Result<ResumableDownloadOutcome, HttpError>
    where
        F: FnMut(u64, Option<u64>),
    {
        let mut written_bytes = part_storage
            .file_len(spec.part_key)
            .map_err(|err| HttpError::Transport(format!("part storage file_len failed: {err}")))?;
        if written_bytes > spec.max_allowed_bytes {
            part_storage.truncate(spec.part_key, 0).map_err(|err| {
                HttpError::Transport(format!("part storage truncate failed: {err}"))
            })?;
            written_bytes = 0;
        }

        let stored_etag = if written_bytes > 0 {
            part_storage
                .read_meta(spec.part_key)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let if_range_val: Option<String> = if let Some(etag) = spec.if_range_etag {
            Some(etag.to_string())
        } else if let Some(sha) = spec.expected_sha256 {
            let trimmed = sha.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                stored_etag
            } else if trimmed.starts_with('"') {
                Some(trimmed)
            } else {
                Some(format!("\"{trimmed}\""))
            }
        } else {
            stored_etag
        };

        let att_seg = spec.attachment_id.to_string();
        let url = self.endpoint(&["api", "v1", "attachments", &att_seg])?;
        let mut resp = self
            .send_authed_raw(|token| {
                let mut req = self.streaming_client.get(url.clone()).bearer_auth(token);
                if written_bytes > 0 {
                    req = req.header(reqwest::header::RANGE, format!("bytes={written_bytes}-"));
                    if let Some(ref if_range) = if_range_val {
                        req = req.header(reqwest::header::IF_RANGE, if_range);
                    }
                }
                req
            })
            .await?;

        let status = resp.status();
        let mut resumed_from_bytes = written_bytes;
        let expected_total: Option<u64>;

        match status {
            StatusCode::OK => {
                if written_bytes > 0 {
                    part_storage.truncate(spec.part_key, 0).map_err(|err| {
                        HttpError::Transport(format!("part storage truncate failed: {err}"))
                    })?;
                    written_bytes = 0;
                    resumed_from_bytes = 0;
                }
                if let Some(len) = resp.content_length()
                    && len > spec.max_allowed_bytes
                {
                    return Err(HttpError::Transport(format!(
                        "response body ({len} bytes) exceeds maximum allowed size of {} bytes",
                        spec.max_allowed_bytes
                    )));
                }
                if let Some(etag) = resp
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                {
                    let _ = part_storage.write_meta(spec.part_key, etag.as_bytes());
                }
                expected_total = resp.content_length();
            }
            StatusCode::PARTIAL_CONTENT => {
                let raw_cr = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        HttpError::Transport(
                            "206 Partial Content missing Content-Range header".to_string(),
                        )
                    })?;
                let Some((start, end, total)) = parse_content_range_header(raw_cr) else {
                    return Err(HttpError::Transport(format!(
                        "invalid Content-Range header: {raw_cr}"
                    )));
                };
                if start != written_bytes {
                    return Err(HttpError::Transport(format!(
                        "Content-Range start {start} does not match written_bytes {written_bytes}"
                    )));
                }
                if total > spec.max_allowed_bytes {
                    return Err(HttpError::Transport(format!(
                        "Content-Range total {total} exceeds max_allowed_bytes {}",
                        spec.max_allowed_bytes
                    )));
                }
                if end >= total {
                    return Err(HttpError::Transport(format!(
                        "Content-Range end {end} out of bounds for total {total}"
                    )));
                }
                expected_total = Some(total);
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                let raw_cr = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if written_bytes > 0
                    && parse_content_range_unsatisfied(raw_cr) == Some(written_bytes)
                {
                    expected_total = Some(written_bytes);
                } else {
                    let _ = part_storage.truncate(spec.part_key, 0);
                    let err_buf = read_error_body_capped(&mut resp, self.stall_timeout).await?;
                    return Err(decode_error_body(status, &err_buf));
                }
            }
            _ => {
                let err_buf = read_error_body_capped(&mut resp, self.stall_timeout).await?;
                return Err(decode_error_body(status, &err_buf));
            }
        }

        if status != StatusCode::RANGE_NOT_SATISFIABLE {
            while let Some(chunk) =
                next_chunk_with_stall_timeout(&mut resp, self.stall_timeout).await?
            {
                let slice = chunk.as_ref();
                let next_len = written_bytes.saturating_add(slice.len() as u64);
                if next_len > spec.max_allowed_bytes {
                    return Err(HttpError::Transport(format!(
                        "download exceeded max_allowed_bytes ({})",
                        spec.max_allowed_bytes
                    )));
                }
                written_bytes = part_storage
                    .append_chunk(spec.part_key, slice)
                    .map_err(|err| {
                        HttpError::Transport(format!("part storage append_chunk failed: {err}"))
                    })?;
                on_progress(written_bytes, expected_total);
            }
        }

        if let Some(total) = expected_total
            && written_bytes != total
        {
            if written_bytes > total {
                let _ = part_storage.delete_part(spec.part_key);
            }
            return Err(HttpError::Transport(format!(
                "incomplete download: received {written_bytes} of {total} bytes"
            )));
        }

        let actual_sha256 = compute_part_sha256_hex(part_storage, spec.part_key)?;
        if let Some(expected) = spec.expected_sha256 {
            let expected_clean = expected.trim().trim_matches('"');
            if !actual_sha256.eq_ignore_ascii_case(expected_clean) {
                let _ = part_storage.delete_part(spec.part_key);
                return Err(HttpError::Transport(format!(
                    "attachment sha256 mismatch: expected {expected_clean}, got {actual_sha256}"
                )));
            }
        }

        part_storage
            .commit_atomic(spec.part_key, spec.dest_rel_path)
            .map_err(|err| {
                HttpError::Transport(format!("part storage commit_atomic failed: {err}"))
            })?;

        Ok(ResumableDownloadOutcome {
            total_bytes: written_bytes,
            sha256_hex: actual_sha256,
            resumed_from_bytes,
        })
    }

    /// Uploads an attachment using the resumable chunked protocol (`uploads/init` ->
    /// `uploads/{id}/chunk?offset=N` -> `uploads/{id}/complete`), recovering from `409 Conflict`
    /// offset mismatches and calling `DELETE /api/v1/uploads/{id}` on fatal errors.
    pub async fn upload_attachment_resumable<F>(
        &self,
        spec: &ResumableUploadSpec<'_>,
        data: &[u8],
        on_progress: F,
    ) -> Result<AttachmentDto, HttpError>
    where
        F: FnMut(u64, u64),
    {
        self.upload_attachment_resumable_tracked(spec, data, on_progress, |_| {})
            .await
    }

    /// Uploads an attachment using the resumable chunked protocol while invoking `on_upload_id`
    /// whenever the active server-side upload ID is created/rotated (`Some(id)`) or released
    /// on completion/terminal abort (`None`).
    pub async fn upload_attachment_resumable_tracked<F, G>(
        &self,
        spec: &ResumableUploadSpec<'_>,
        data: &[u8],
        on_progress: F,
        on_upload_id: G,
    ) -> Result<AttachmentDto, HttpError>
    where
        F: FnMut(u64, u64),
        G: FnMut(Option<Uuid>),
    {
        self.upload_attachment_resumable_source(
            spec,
            ResumableUploadSource::Bytes(data),
            on_progress,
            on_upload_id,
        )
        .await
    }

    /// Streams an attachment directly from `path` using the resumable chunked protocol
    /// (`uploads/init` -> `uploads/{id}/chunk?offset=N` -> `uploads/{id}/complete`), computing
    /// `total_bytes` and SHA-256 in a blocking streaming pass and reading only one chunk at a time
    /// from disk.
    pub async fn upload_attachment_resumable_from_file<F, G>(
        &self,
        spec: &ResumableUploadSpec<'_>,
        path: &Path,
        on_progress: F,
        on_upload_id: G,
    ) -> Result<AttachmentDto, HttpError>
    where
        F: FnMut(u64, u64),
        G: FnMut(Option<Uuid>),
    {
        let path_owned = path.to_path_buf();
        let (total_bytes, computed_sha256) =
            tokio::task::spawn_blocking(move || compute_file_size_and_sha256_hex(&path_owned))
                .await
                .map_err(|err| {
                    HttpError::Transport(format!("failed to hash upload file: {err}"))
                })??;

        if total_bytes == 0 {
            return Err(HttpError::Validation(
                "resumable upload payload must not be empty".to_string(),
            ));
        }

        let file = tokio::fs::File::open(path)
            .await
            .map_err(|err| HttpError::Transport(format!("failed to open upload file: {err}")))?;

        let effective_spec = ResumableUploadSpec {
            chat_id: spec.chat_id,
            client_upload_id: spec.client_upload_id,
            mode: spec.mode,
            filename: spec.filename,
            mime_type: spec.mime_type,
            sha256_expected: Some(spec.sha256_expected.unwrap_or(computed_sha256.as_str())),
            chunk_size: spec.chunk_size,
        };

        self.upload_attachment_resumable_source(
            &effective_spec,
            ResumableUploadSource::File { file, total_bytes },
            on_progress,
            on_upload_id,
        )
        .await
    }

    async fn upload_attachment_resumable_source<F, G>(
        &self,
        spec: &ResumableUploadSpec<'_>,
        mut source: ResumableUploadSource<'_>,
        mut on_progress: F,
        mut on_upload_id: G,
    ) -> Result<AttachmentDto, HttpError>
    where
        F: FnMut(u64, u64),
        G: FnMut(Option<Uuid>),
    {
        let total_bytes_u64 = source.len();
        if total_bytes_u64 == 0 {
            return Err(HttpError::Validation(
                "resumable upload payload must not be empty".to_string(),
            ));
        }
        let total_bytes_i64 = i64::try_from(total_bytes_u64)
            .map_err(|_| HttpError::Validation("upload size overflows i64".to_string()))?;

        let chat_seg = spec.chat_id.to_string();
        let init_url = self.endpoint(&["api", "v1", "chats", &chat_seg, "uploads", "init"])?;
        let init_req = ResumableUploadInitRequest {
            client_upload_id: spec.client_upload_id,
            mode: spec.mode,
            filename: spec.filename.to_string(),
            mime_type: spec.mime_type.to_string(),
            total_bytes: total_bytes_i64,
            sha256_expected: spec.sha256_expected.map(ToOwned::to_owned),
        };
        let init_resp: ResumableUploadInitResponse = self
            .send_authed_json(Method::POST, init_url.clone(), Some(&init_req))
            .await?;

        if init_resp.status == ResumableUploadStatus::Completed
            && let Some(attachment) = init_resp.attachment
        {
            on_progress(total_bytes_u64, total_bytes_u64);
            return Ok(attachment);
        }

        let mut upload_id = init_resp.upload_id;
        on_upload_id(Some(upload_id));
        let server_chunk_size = usize::try_from(init_resp.chunk_size)
            .unwrap_or(MAX_RESUMABLE_CHUNK_BYTES)
            .max(1);
        let requested_chunk = spec.chunk_size.max(1);
        let effective_chunk_size = requested_chunk
            .min(server_chunk_size)
            .min(MAX_RESUMABLE_CHUNK_BYTES);

        let mut offset = u64::try_from(init_resp.received_bytes).map_err(|_| {
            HttpError::Transport(format!(
                "invalid negative received_bytes from upload init: {}",
                init_resp.received_bytes
            ))
        })?;
        if offset > total_bytes_u64 {
            let _ = self.abort_resumable_upload(upload_id).await;
            on_upload_id(None);
            return Err(HttpError::Transport(format!(
                "server received_bytes {offset} exceeds local payload length {total_bytes_u64}"
            )));
        }

        on_progress(offset, total_bytes_u64);

        let mut upload_seg = upload_id.to_string();
        let mut conflict_resyncs = 0usize;
        let mut consecutive_retries = 0usize;
        let mut total_retries = 0usize;

        while offset < total_bytes_u64 {
            let remaining = total_bytes_u64.saturating_sub(offset);
            let chunk_len = usize::try_from(remaining.min(effective_chunk_size as u64))
                .unwrap_or(effective_chunk_size);
            let chunk = source.read_chunk(offset, chunk_len).await?;
            let mut chunk_url = self.endpoint(&["api", "v1", "uploads", &upload_seg, "chunk"])?;
            chunk_url
                .query_pairs_mut()
                .append_pair("offset", &offset.to_string());

            let send_fut = self.send_authed_raw(|token| {
                self.streaming_client
                    .put(chunk_url.clone())
                    .bearer_auth(token)
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .body(chunk.clone())
            });
            let chunk_err = match tokio::time::timeout(self.stall_timeout, send_fut).await {
                Ok(Ok(mut resp)) => {
                    let status = resp.status();
                    if status.is_success() {
                        match parse_json_response::<ResumableUploadChunkResponse>(resp).await {
                            Ok(parsed) => {
                                let next_offset =
                                    u64::try_from(parsed.received_bytes).map_err(|_| {
                                        HttpError::Transport(format!(
                                            "invalid received_bytes in chunk response: {}",
                                            parsed.received_bytes
                                        ))
                                    })?;
                                if next_offset <= offset || next_offset > total_bytes_u64 {
                                    return Err(HttpError::Transport(format!(
                                        "server returned out-of-range received_bytes {next_offset} (prev {offset}, total {total_bytes_u64})"
                                    )));
                                }
                                offset = next_offset;
                                consecutive_retries = 0;
                                on_progress(offset, total_bytes_u64);
                                continue;
                            }
                            Err(err) => err,
                        }
                    } else if status == StatusCode::CONFLICT {
                        match read_error_body_capped(&mut resp, self.stall_timeout).await {
                            Ok(err_bytes) => {
                                if let Ok(conflict) =
                                    serde_json::from_slice::<ResumableUploadConflict>(&err_bytes)
                                    && let Ok(valid_offset) = u64::try_from(conflict.received_bytes)
                                    && valid_offset <= total_bytes_u64
                                    && conflict_resyncs < MAX_UPLOAD_CONFLICT_RESYNCS
                                {
                                    conflict_resyncs += 1;
                                    if valid_offset > offset {
                                        consecutive_retries = 0;
                                    }
                                    offset = valid_offset;
                                    on_progress(offset, total_bytes_u64);
                                    continue;
                                }
                                return Err(decode_error_body(status, &err_bytes));
                            }
                            Err(err) => err,
                        }
                    } else {
                        match read_error_body_capped(&mut resp, self.stall_timeout).await {
                            Ok(err_bytes) => {
                                let err = decode_error_body(status, &err_bytes);
                                if !is_retryable_upload_chunk_error(&err) {
                                    if status.is_client_error()
                                        && status != StatusCode::GONE
                                        && status != StatusCode::NOT_FOUND
                                        && status != StatusCode::TOO_MANY_REQUESTS
                                        && status != StatusCode::REQUEST_TIMEOUT
                                    {
                                        let _ = self.abort_resumable_upload(upload_id).await;
                                        on_upload_id(None);
                                    }
                                    return Err(err);
                                }
                                err
                            }
                            Err(err) => err,
                        }
                    }
                }
                Ok(Err(err)) => err,
                Err(_) => HttpError::Transport(format!(
                    "upload chunk stalled after {}s",
                    self.stall_timeout.as_secs()
                )),
            };

            if !is_retryable_upload_chunk_error(&chunk_err)
                || consecutive_retries >= MAX_UPLOAD_CHUNK_RETRIES
                || total_retries >= MAX_UPLOAD_TOTAL_RETRIES
            {
                return Err(chunk_err);
            }

            let backoff_ms = UPLOAD_CHUNK_RETRY_BACKOFFS_MS
                .get(consecutive_retries)
                .copied()
                .unwrap_or(1500);
            consecutive_retries += 1;
            total_retries += 1;
            tracing::warn!(
                %upload_id,
                offset,
                attempt = consecutive_retries,
                backoff_ms,
                error = %chunk_err,
                "resumable upload chunk failed transiently; backing off and resyncing offset"
            );
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;

            match self
                .send_authed_json::<_, ResumableUploadInitResponse>(
                    Method::POST,
                    init_url.clone(),
                    Some(&init_req),
                )
                .await
            {
                Ok(resumed) => {
                    if resumed.status == ResumableUploadStatus::Completed
                        && let Some(attachment) = resumed.attachment
                    {
                        on_upload_id(None);
                        on_progress(total_bytes_u64, total_bytes_u64);
                        return Ok(attachment);
                    }
                    let server_offset = u64::try_from(resumed.received_bytes).map_err(|_| {
                        HttpError::Transport(format!(
                            "invalid negative received_bytes from upload resume init: {}",
                            resumed.received_bytes
                        ))
                    })?;
                    if server_offset > total_bytes_u64 {
                        let _ = self.abort_resumable_upload(resumed.upload_id).await;
                        on_upload_id(None);
                        return Err(HttpError::Transport(format!(
                            "server received_bytes {server_offset} exceeds local payload length {total_bytes_u64}"
                        )));
                    }
                    if resumed.upload_id != upload_id {
                        upload_id = resumed.upload_id;
                        upload_seg = upload_id.to_string();
                        on_upload_id(Some(upload_id));
                    }
                    if server_offset > offset {
                        consecutive_retries = 0;
                    }
                    offset = server_offset;
                    on_progress(offset, total_bytes_u64);
                }
                Err(resync_err) if !is_retryable_upload_chunk_error(&resync_err) => {
                    return Err(resync_err);
                }
                Err(resync_err) => {
                    tracing::warn!(
                        %upload_id,
                        offset,
                        error = %resync_err,
                        "resumable upload offset resync failed transiently; retrying chunk at last known offset"
                    );
                }
            }
        }

        let complete_url = self.endpoint(&["api", "v1", "uploads", &upload_seg, "complete"])?;
        match self
            .send_authed_json(Method::POST, complete_url, Option::<&()>::None)
            .await
        {
            Ok(attachment) => {
                on_upload_id(None);
                Ok(attachment)
            }
            Err(err) => {
                let should_abort = match &err {
                    HttpError::Api { error, .. } => matches!(
                        error.code,
                        ErrorCode::AttachmentInvalid
                            | ErrorCode::PayloadTooLarge
                            | ErrorCode::ValidationError
                    ),
                    HttpError::HttpStatus { status, .. } => matches!(status, 413 | 415 | 422),
                    _ => false,
                };
                if should_abort {
                    let _ = self.abort_resumable_upload(upload_id).await;
                    on_upload_id(None);
                }
                Err(err)
            }
        }
    }

    /// Aborts a resumable upload on the server (`DELETE /api/v1/uploads/{upload_id}`).
    pub async fn abort_resumable_upload(&self, upload_id: Uuid) -> Result<(), HttpError> {
        let upload_seg = upload_id.to_string();
        let url = self.endpoint(&["api", "v1", "uploads", &upload_seg])?;
        self.send_authed_empty(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    /// Runs an active bandwidth probe (`GET /api/v1/network/probe`) bounded by `timeout`.
    pub async fn network_probe(&self, timeout: Duration) -> Result<ProbeMeasurement, HttpError> {
        let url = self.endpoint(&["api", "v1", "network", "probe"])?;
        let started = Instant::now();
        let probe_fut = async {
            let mut resp = self
                .send_authed_raw(|token| self.streaming_client.get(url.clone()).bearer_auth(token))
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let err_buf = read_error_body_capped(&mut resp, timeout).await?;
                return Err(decode_error_body(status, &err_buf));
            }
            let mut bytes_received = 0usize;
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|err| HttpError::Transport(err.to_string()))?
            {
                bytes_received = bytes_received.saturating_add(chunk.len());
                if bytes_received > MAX_PROBE_DOWNLOAD_BYTES {
                    return Err(HttpError::Transport(format!(
                        "network probe response exceeded {MAX_PROBE_DOWNLOAD_BYTES} bytes"
                    )));
                }
            }
            let elapsed = started.elapsed();
            let secs = elapsed.as_secs_f64();
            let throughput_kbps = if secs > 0.0 {
                (bytes_received as f64 * 8.0) / (secs * 1000.0)
            } else {
                0.0
            };
            Ok(ProbeMeasurement {
                bytes_received,
                elapsed,
                throughput_kbps,
            })
        };

        tokio::time::timeout(timeout, probe_fut)
            .await
            .map_err(|_| {
                HttpError::Transport(format!(
                    "network probe timed out after {}ms",
                    timeout.as_millis()
                ))
            })?
    }

    pub async fn fetch_link_previews(
        &self,
        urls: Vec<String>,
    ) -> Result<Vec<LinkPreviewDto>, HttpError> {
        let url = self.endpoint(&["api", "v1", "link-previews"])?;
        let req = LinkPreviewBatchRequest { urls };
        let resp: LinkPreviewBatchResponse =
            self.send_authed_json(Method::POST, url, Some(&req)).await?;
        Ok(resp.previews)
    }

    // -----------------------------------------------------------------------
    // GIFs (Klipy proxy, favorites & import)
    // -----------------------------------------------------------------------

    pub async fn gif_trending(
        &self,
        page: u32,
        per_page: u32,
        locale: &str,
    ) -> Result<GifSearchResponse, HttpError> {
        let mut url = self.endpoint(&["api", "v1", "gifs", "trending"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("page", &page.to_string());
            pairs.append_pair("per_page", &per_page.to_string());
            pairs.append_pair("locale", locale);
        }
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn gif_search(
        &self,
        query: &str,
        page: u32,
        per_page: u32,
        locale: &str,
    ) -> Result<GifSearchResponse, HttpError> {
        let mut url = self.endpoint(&["api", "v1", "gifs", "search"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", query);
            pairs.append_pair("page", &page.to_string());
            pairs.append_pair("per_page", &per_page.to_string());
            pairs.append_pair("locale", locale);
        }
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn gif_proxy_bytes(&self, url: &str) -> Result<Vec<u8>, HttpError> {
        let mut endpoint = self.endpoint(&["api", "v1", "gifs", "proxy"])?;
        endpoint.query_pairs_mut().append_pair("url", url);
        let resp = self
            .send_authed_raw(|token| {
                self.client
                    .get(endpoint.clone())
                    .timeout(DEFAULT_REQUEST_TIMEOUT)
                    .bearer_auth(token)
            })
            .await?;
        parse_bytes_response_capped(resp, MAX_PICKER_MEDIA_BYTES).await
    }

    pub async fn gif_favorites(&self) -> Result<Vec<FavoriteGifDto>, HttpError> {
        let url = self.endpoint(&["api", "v1", "gifs", "favorites"])?;
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn gif_add_favorite(
        &self,
        req: &AddFavoriteGifRequest,
    ) -> Result<FavoriteGifDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "gifs", "favorites"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn gif_remove_favorite(&self, gif_key: &str) -> Result<(), HttpError> {
        validate_gif_key(gif_key)?;
        let url = self.endpoint(&["api", "v1", "gifs", "favorites", gif_key])?;
        self.send_authed_empty(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    pub async fn gif_import(
        &self,
        chat_id: Uuid,
        req: &ImportGifRequest,
    ) -> Result<AttachmentDto, HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "gifs", "import"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn gif_categories(&self, locale: &str) -> Result<GifCategoriesResponse, HttpError> {
        let mut url = self.endpoint(&["api", "v1", "gifs", "categories"])?;
        url.query_pairs_mut().append_pair("locale", locale);
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    // -----------------------------------------------------------------------
    // Stickers (Klipy proxy & import)
    // -----------------------------------------------------------------------

    pub async fn sticker_trending(
        &self,
        page: u32,
        per_page: u32,
        locale: &str,
    ) -> Result<StickerSearchResponse, HttpError> {
        let mut url = self.endpoint(&["api", "v1", "stickers", "trending"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("page", &page.to_string());
            pairs.append_pair("per_page", &per_page.to_string());
            pairs.append_pair("locale", locale);
        }
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn sticker_search(
        &self,
        query: &str,
        page: u32,
        per_page: u32,
        locale: &str,
    ) -> Result<StickerSearchResponse, HttpError> {
        let mut url = self.endpoint(&["api", "v1", "stickers", "search"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", query);
            pairs.append_pair("page", &page.to_string());
            pairs.append_pair("per_page", &per_page.to_string());
            pairs.append_pair("locale", locale);
        }
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn sticker_proxy_bytes(&self, url: &str) -> Result<Vec<u8>, HttpError> {
        let mut endpoint = self.endpoint(&["api", "v1", "stickers", "proxy"])?;
        endpoint.query_pairs_mut().append_pair("url", url);
        let resp = self
            .send_authed_raw(|token| {
                self.client
                    .get(endpoint.clone())
                    .timeout(DEFAULT_REQUEST_TIMEOUT)
                    .bearer_auth(token)
            })
            .await?;
        parse_bytes_response_capped(resp, MAX_PICKER_MEDIA_BYTES).await
    }

    pub async fn sticker_import(
        &self,
        chat_id: Uuid,
        req: &ImportStickerRequest,
    ) -> Result<AttachmentDto, HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "stickers", "import"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    // -----------------------------------------------------------------------
    // User avatars
    // -----------------------------------------------------------------------

    pub async fn upload_avatar(
        &self,
        bytes: Vec<u8>,
        filename: &str,
    ) -> Result<UserDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "me", "avatar"])?;
        let payload = Arc::new(bytes);
        let filename_owned = filename.to_string();

        let resp = self
            .send_authed_raw(|token| {
                let part = reqwest::multipart::Part::bytes((*payload).clone())
                    .file_name(filename_owned.clone());
                let form = reqwest::multipart::Form::new().part("file", part);
                self.client
                    .put(url.clone())
                    .timeout(ATTACHMENT_TRANSFER_TIMEOUT)
                    .bearer_auth(token)
                    .multipart(form)
            })
            .await?;
        parse_json_response(resp).await
    }

    pub async fn delete_avatar(&self) -> Result<UserDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "me", "avatar"])?;
        self.send_authed_json(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    pub async fn download_avatar(&self, user_id: Uuid) -> Result<Vec<u8>, HttpError> {
        let user_seg = user_id.to_string();
        let url = self.endpoint(&["api", "v1", "users", &user_seg, "avatar"])?;
        let resp = self
            .send_authed_raw(|token| {
                self.client
                    .get(url.clone())
                    .timeout(DEFAULT_REQUEST_TIMEOUT)
                    .bearer_auth(token)
            })
            .await?;
        parse_bytes_response_capped(resp, MAX_AVATAR_DOWNLOAD_BYTES).await
    }

    /// Downloads a user avatar with optional `If-None-Match` conditional caching (`304 Not Modified`).
    pub async fn download_avatar_conditional(
        &self,
        user_id: Uuid,
        if_none_match: Option<&str>,
    ) -> Result<AvatarFetchOutcome, HttpError> {
        let user_seg = user_id.to_string();
        let url = self.endpoint(&["api", "v1", "users", &user_seg, "avatar"])?;
        let etag_hdr = if_none_match.map(ToOwned::to_owned);
        let resp = self
            .send_authed_raw(|token| {
                let mut req = self
                    .client
                    .get(url.clone())
                    .timeout(DEFAULT_REQUEST_TIMEOUT)
                    .bearer_auth(token);
                if let Some(ref val) = etag_hdr {
                    req = req.header(reqwest::header::IF_NONE_MATCH, val);
                }
                req
            })
            .await?;

        if resp.status() == StatusCode::NOT_MODIFIED {
            return Ok(AvatarFetchOutcome::NotModified);
        }

        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let bytes = parse_bytes_response_capped(resp, MAX_AVATAR_DOWNLOAD_BYTES).await?;
        Ok(AvatarFetchOutcome::Downloaded { bytes, etag })
    }

    // -----------------------------------------------------------------------
    // Calls
    // -----------------------------------------------------------------------

    pub async fn start_call(
        &self,
        chat_id: Uuid,
        req: &StartCallRequest,
    ) -> Result<StartCallResponse, HttpError> {
        let chat_seg = chat_id.to_string();
        let url = self.endpoint(&["api", "v1", "chats", &chat_seg, "calls"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn accept_call(
        &self,
        call_id: Uuid,
        req: &StartCallRequest,
    ) -> Result<StartCallResponse, HttpError> {
        let call_seg = call_id.to_string();
        let url = self.endpoint(&["api", "v1", "calls", &call_seg, "accept"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn decline_call(&self, call_id: Uuid) -> Result<(), HttpError> {
        let call_seg = call_id.to_string();
        let url = self.endpoint(&["api", "v1", "calls", &call_seg, "decline"])?;
        self.send_authed_empty(Method::POST, url, Option::<&()>::None)
            .await
    }

    pub async fn join_call(
        &self,
        call_id: Uuid,
        req: &StartCallRequest,
    ) -> Result<StartCallResponse, HttpError> {
        let call_seg = call_id.to_string();
        let url = self.endpoint(&["api", "v1", "calls", &call_seg, "join"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn leave_call(&self, call_id: Uuid) -> Result<(), HttpError> {
        let call_seg = call_id.to_string();
        let url = self.endpoint(&["api", "v1", "calls", &call_seg, "leave"])?;
        self.send_authed_empty(Method::POST, url, Option::<&()>::None)
            .await
    }

    pub async fn call_token(&self, call_id: Uuid) -> Result<CallTokenResponse, HttpError> {
        let call_seg = call_id.to_string();
        let url = self.endpoint(&["api", "v1", "calls", &call_seg, "token"])?;
        self.send_authed_json(Method::POST, url, Option::<&()>::None)
            .await
    }

    pub async fn update_call_state(
        &self,
        call_id: Uuid,
        req: &UpdateCallStateRequest,
    ) -> Result<(), HttpError> {
        let call_seg = call_id.to_string();
        let url = self.endpoint(&["api", "v1", "calls", &call_seg, "state"])?;
        self.send_authed_empty(Method::POST, url, Some(req)).await
    }

    pub async fn update_remote_audio(
        &self,
        call_id: Uuid,
        target_user_id: Uuid,
        req: &UpdateRemoteAudioRequest,
    ) -> Result<UpdateRemoteAudioResponse, HttpError> {
        let call_seg = call_id.to_string();
        let user_seg = target_user_id.to_string();
        let url = self.endpoint(&[
            "api",
            "v1",
            "calls",
            &call_seg,
            "participants",
            &user_seg,
            "audio-control",
        ])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    // -----------------------------------------------------------------------
    // Telemetry & Admin
    // -----------------------------------------------------------------------

    pub async fn send_telemetry_batch(
        &self,
        req: &TelemetryBatchRequest,
    ) -> Result<TelemetryBatchResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "telemetry"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn send_diagnostic_report(
        &self,
        req: &DiagnosticReportRequest,
    ) -> Result<DiagnosticReportResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "diagnostics", "report"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn admin_overview(&self) -> Result<AdminOverviewDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "admin", "overview"])?;
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn admin_telemetry(&self, hours: u32) -> Result<AdminTelemetrySummaryDto, HttpError> {
        let mut url = self.endpoint(&["api", "v1", "admin", "telemetry"])?;
        url.query_pairs_mut()
            .append_pair("hours", &hours.to_string());
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn admin_rotate_static_invite(
        &self,
    ) -> Result<RotateStaticInviteResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "admin", "invite", "rotate"])?;
        self.send_authed_json(Method::POST, url, Option::<&()>::None)
            .await
    }

    pub async fn admin_list_invites(&self) -> Result<Vec<InviteDto>, HttpError> {
        let url = self.endpoint(&["api", "v1", "admin", "invites"])?;
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn admin_create_invite(
        &self,
        req: &CreateInviteRequest,
    ) -> Result<CreateInviteResponse, HttpError> {
        let url = self.endpoint(&["api", "v1", "admin", "invites"])?;
        self.send_authed_json(Method::POST, url, Some(req)).await
    }

    pub async fn admin_revoke_invite(&self, invite_id: Uuid) -> Result<(), HttpError> {
        let id_seg = invite_id.to_string();
        let url = self.endpoint(&["api", "v1", "admin", "invites", &id_seg])?;
        self.send_authed_empty(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    pub async fn admin_update_settings(
        &self,
        req: &UpdateAdminSettingsRequest,
    ) -> Result<AdminSettingsDto, HttpError> {
        let url = self.endpoint(&["api", "v1", "admin", "settings"])?;
        self.send_authed_json(Method::PATCH, url, Some(req)).await
    }

    pub async fn admin_list_users(&self) -> Result<Vec<UserDto>, HttpError> {
        let url = self.endpoint(&["api", "v1", "admin", "users"])?;
        self.send_authed_json(Method::GET, url, Option::<&()>::None)
            .await
    }

    pub async fn admin_update_user(
        &self,
        user_id: Uuid,
        req: &UpdateAdminUserRequest,
    ) -> Result<UserDto, HttpError> {
        let id_seg = user_id.to_string();
        let url = self.endpoint(&["api", "v1", "admin", "users", &id_seg])?;
        self.send_authed_json(Method::PATCH, url, Some(req)).await
    }

    pub async fn admin_revoke_user_sessions(&self, user_id: Uuid) -> Result<(), HttpError> {
        let id_seg = user_id.to_string();
        let url = self.endpoint(&["api", "v1", "admin", "users", &id_seg, "revoke-sessions"])?;
        self.send_authed_empty(Method::POST, url, Option::<&()>::None)
            .await
    }

    pub async fn admin_delete_user(&self, user_id: Uuid) -> Result<(), HttpError> {
        let id_seg = user_id.to_string();
        let url = self.endpoint(&["api", "v1", "admin", "users", &id_seg])?;
        self.send_authed_empty(Method::DELETE, url, Option::<&()>::None)
            .await
    }

    // -----------------------------------------------------------------------
    // Internal request + single-flight refresh pipeline
    // -----------------------------------------------------------------------

    fn endpoint(&self, segments: &[&str]) -> Result<Url, HttpError> {
        let mut url = self.base_url.clone();
        {
            let mut path_segments = url
                .path_segments_mut()
                .map_err(|()| HttpError::InvalidUrl("url cannot be a base".to_string()))?;
            path_segments.pop_if_empty();
            for segment in segments {
                path_segments.push(segment);
            }
        }
        Ok(url)
    }

    async fn send_authed_json<B, R>(
        &self,
        method: Method,
        url: Url,
        body: Option<&B>,
    ) -> Result<R, HttpError>
    where
        B: serde::Serialize + Sync,
        R: DeserializeOwned,
    {
        let resp = self
            .send_authed_raw(|token| {
                let builder = self
                    .client
                    .request(method.clone(), url.clone())
                    .bearer_auth(token);
                if let Some(payload) = body {
                    builder.json(payload)
                } else {
                    builder
                }
            })
            .await?;
        parse_json_response(resp).await
    }

    async fn send_authed_empty<B>(
        &self,
        method: Method,
        url: Url,
        body: Option<&B>,
    ) -> Result<(), HttpError>
    where
        B: serde::Serialize + Sync,
    {
        let resp = self
            .send_authed_raw(|token| {
                let builder = self
                    .client
                    .request(method.clone(), url.clone())
                    .bearer_auth(token);
                if let Some(payload) = body {
                    builder.json(payload)
                } else {
                    builder
                }
            })
            .await?;
        parse_empty_response(resp).await
    }

    async fn send_authed_raw<F>(&self, build_request: F) -> Result<Response, HttpError>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let attempted_access = {
            let guard = self.tokens.read().await;
            guard.tokens.as_ref().map(|t| t.access_token.clone())
        };
        let Some(attempted_access) = attempted_access else {
            return Err(HttpError::NoSession);
        };

        let first_resp = build_request(&attempted_access)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;

        if first_resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(first_resp);
        }

        // Single-flight refresh: if another concurrent request already rotated the token
        // while we waited on `refresh_lock`, we reuse the rotated token without sending
        // a second `POST /api/v1/auth/refresh`.
        let refreshed = self.refresh_single_flight(&attempted_access).await?;
        build_request(&refreshed.access_token)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))
    }

    async fn send_authed_raw_async<F, Fut>(
        &self,
        mut build_request: F,
    ) -> Result<Response, HttpError>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::RequestBuilder, HttpError>>,
    {
        let attempted_access = {
            let guard = self.tokens.read().await;
            guard.tokens.as_ref().map(|t| t.access_token.clone())
        };
        let Some(attempted_access) = attempted_access else {
            return Err(HttpError::NoSession);
        };

        let first_req = build_request(attempted_access.clone()).await?;
        let first_resp = first_req
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;

        if first_resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(first_resp);
        }

        let refreshed = self.refresh_single_flight(&attempted_access).await?;
        let retry_req = build_request(refreshed.access_token).await?;
        retry_req
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))
    }

    async fn refresh_single_flight(
        &self,
        failed_access_token: &str,
    ) -> Result<SessionTokens, HttpError> {
        let _guard = self.refresh_lock.lock().await;

        let current = self.tokens.read().await.tokens.clone();
        let Some(current) = current else {
            return Err(HttpError::NoSession);
        };

        if current.access_token != failed_access_token {
            return Ok(current);
        }

        self.execute_refresh(&current.refresh_token).await
    }

    async fn execute_refresh(&self, refresh_token: &str) -> Result<SessionTokens, HttpError> {
        let start_epoch = self.tokens.read().await.epoch;
        let url = self.endpoint(&["api", "v1", "auth", "refresh"])?;
        let req = RefreshRequest {
            refresh_token: refresh_token.to_string(),
        };
        let resp = self
            .client
            .post(url)
            .json(&req)
            .send()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?;

        let payload: RefreshResponsePayload = match parse_json_response(resp).await {
            Ok(parsed) => parsed,
            Err(err) => {
                if err.is_unauthorized() {
                    let mut guard = self.tokens.write().await;
                    if guard.epoch == start_epoch {
                        guard.epoch = guard.epoch.wrapping_add(1);
                        guard.tokens = None;
                    }
                }
                return Err(err);
            }
        };

        let dto = match payload {
            RefreshResponsePayload::Tokens(tokens) => tokens,
            RefreshResponsePayload::Auth(auth) => auth.tokens,
        };
        let next = SessionTokens::from(dto);
        {
            let mut guard = self.tokens.write().await;
            if guard.epoch != start_epoch {
                return Err(HttpError::NoSession);
            }
            guard.epoch = guard.epoch.wrapping_add(1);
            guard.tokens = Some(next.clone());
        }

        let hook = self.on_token_refresh.read().await.clone();
        if let Some(callback) = hook {
            callback(&next);
        }

        Ok(next)
    }
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn normalize_base_url(server_url: &str) -> Result<Url, HttpError> {
    let trimmed = server_url.trim();
    if trimmed.is_empty() {
        return Err(HttpError::InvalidUrl("server url is empty".to_string()));
    }
    let url = Url::parse(trimmed).map_err(|err| HttpError::InvalidUrl(err.to_string()))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(HttpError::InvalidUrl(format!(
                "unsupported scheme: {other}"
            )));
        }
    }
    if url.host_str().is_none() {
        return Err(HttpError::InvalidUrl("missing host".to_string()));
    }
    Ok(url)
}

async fn parse_json_response<T: DeserializeOwned>(resp: Response) -> Result<T, HttpError> {
    let status = resp.status();
    let bytes = parse_bytes_response_capped(resp, MAX_JSON_RESPONSE_BYTES).await?;
    serde_json::from_slice::<T>(&bytes).map_err(|err| HttpError::InvalidJson {
        status: status.as_u16(),
        detail: err.to_string(),
    })
}

async fn parse_empty_response(resp: Response) -> Result<(), HttpError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|err| HttpError::Transport(err.to_string()))?;
    Err(decode_error_body(status, &bytes))
}

async fn next_chunk_with_stall_timeout(
    resp: &mut Response,
    stall_timeout: Duration,
) -> Result<Option<impl AsRef<[u8]>>, HttpError> {
    tokio::time::timeout(stall_timeout, resp.chunk())
        .await
        .map_err(|_| {
            HttpError::Transport(format!(
                "download stalled: no chunk received within {}ms",
                stall_timeout.as_millis()
            ))
        })?
        .map_err(|err| HttpError::Transport(err.to_string()))
}

async fn read_error_body_capped(
    resp: &mut Response,
    stall_timeout: Duration,
) -> Result<Vec<u8>, HttpError> {
    let mut err_buf = Vec::new();
    while let Some(chunk) = next_chunk_with_stall_timeout(resp, stall_timeout).await? {
        let slice = chunk.as_ref();
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(err_buf.len());
        if remaining == 0 {
            break;
        }
        let take = slice.len().min(remaining);
        err_buf.extend_from_slice(&slice[..take]);
    }
    Ok(err_buf)
}

fn parse_rudis_variant_header(headers: &reqwest::header::HeaderMap) -> Option<AttachmentVariant> {
    let val = headers.get("x-rudis-variant")?.to_str().ok()?.trim();
    if val.eq_ignore_ascii_case("original") {
        Some(AttachmentVariant::Original)
    } else if val.eq_ignore_ascii_case("preview") {
        Some(AttachmentVariant::Preview)
    } else {
        None
    }
}

async fn parse_bytes_response_capped_with_stall_timeout(
    mut resp: Response,
    max_bytes: usize,
    stall_timeout: Duration,
) -> Result<Vec<u8>, HttpError> {
    let status = resp.status();
    if !status.is_success() {
        let err_buf = read_error_body_capped(&mut resp, stall_timeout).await?;
        return Err(decode_error_body(status, &err_buf));
    }

    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(HttpError::Transport(format!(
            "response body exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }

    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0)
        .min(max_bytes)
        .min(256 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = next_chunk_with_stall_timeout(&mut resp, stall_timeout).await? {
        let slice = chunk.as_ref();
        if buf.len().saturating_add(slice.len()) > max_bytes {
            return Err(HttpError::Transport(format!(
                "response body exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(slice);
    }
    Ok(buf)
}

fn parse_content_range_header(raw: &str) -> Option<(u64, u64, u64)> {
    let rest = raw.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start: u64 = start_str.parse().ok()?;
    let end: u64 = end_str.parse().ok()?;
    let total: u64 = total_part.parse().ok()?;
    if end < start || total == 0 || end >= total {
        return None;
    }
    Some((start, end, total))
}

fn parse_content_range_unsatisfied(raw: &str) -> Option<u64> {
    let rest = raw.trim().strip_prefix("bytes */")?;
    rest.parse::<u64>().ok()
}

enum ResumableUploadSource<'a> {
    Bytes(&'a [u8]),
    File {
        file: tokio::fs::File,
        total_bytes: u64,
    },
}

impl ResumableUploadSource<'_> {
    fn len(&self) -> u64 {
        match self {
            Self::Bytes(data) => data.len() as u64,
            Self::File { total_bytes, .. } => *total_bytes,
        }
    }

    async fn read_chunk(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, HttpError> {
        match self {
            Self::Bytes(data) => {
                let start = usize::try_from(offset).map_err(|_| {
                    HttpError::Transport(format!("upload offset {offset} overflows usize"))
                })?;
                let end = start.saturating_add(len).min(data.len());
                Ok(data[start..end].to_vec())
            }
            Self::File { file, total_bytes } => {
                file.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|err| {
                        HttpError::Transport(format!(
                            "failed to seek upload file at offset {offset}: {err}"
                        ))
                    })?;
                let mut buf = vec![0u8; len];
                let mut filled = 0usize;
                while filled < len {
                    let n = file.read(&mut buf[filled..]).await.map_err(|err| {
                        HttpError::Transport(format!(
                            "failed to read upload chunk at offset {}: {err}",
                            offset.saturating_add(filled as u64)
                        ))
                    })?;
                    if n == 0 {
                        return Err(HttpError::Transport(format!(
                            "upload file truncated at offset {} (expected {total_bytes} bytes)",
                            offset.saturating_add(filled as u64)
                        )));
                    }
                    filled += n;
                }
                Ok(buf)
            }
        }
    }
}

fn compute_file_size_and_sha256_hex(path: &Path) -> Result<(u64, String), HttpError> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)
        .map_err(|err| HttpError::Transport(format!("failed to open upload file: {err}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total_bytes = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| HttpError::Transport(format!("failed to read upload file: {err}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_bytes = total_bytes.saturating_add(n as u64);
    }
    Ok((total_bytes, encode_hex_lower(&hasher.finalize())))
}

fn compute_part_sha256_hex(
    part_storage: &dyn PartFileStorage,
    key: &str,
) -> Result<String, HttpError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut offset = 0u64;
    loop {
        let n = part_storage
            .read_chunk(key, offset, &mut buf)
            .map_err(|err| {
                HttpError::Transport(format!("part storage read_chunk failed: {err}"))
            })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        offset = offset.saturating_add(n as u64);
    }
    let digest = hasher.finalize();
    Ok(encode_hex_lower(&digest))
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

async fn parse_bytes_response_capped(
    mut resp: Response,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpError> {
    let status = resp.status();
    if !status.is_success() {
        let mut err_buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|err| HttpError::Transport(err.to_string()))?
        {
            let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(err_buf.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            err_buf.extend_from_slice(&chunk[..take]);
        }
        return Err(decode_error_body(status, &err_buf));
    }

    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(HttpError::Transport(format!(
            "response body exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }

    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0)
        .min(max_bytes)
        .min(256 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| HttpError::Transport(err.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(HttpError::Transport(format!(
                "response body exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn validate_gif_key(gif_key: &str) -> Result<(), HttpError> {
    if gif_key.is_empty()
        || gif_key.len() > 128
        || gif_key == "."
        || gif_key == ".."
        || gif_key.contains('/')
        || gif_key.contains('\\')
    {
        return Err(HttpError::Validation(format!(
            "invalid gif_key: {gif_key:?}"
        )));
    }
    Ok(())
}

fn decode_error_body(status: StatusCode, bytes: &[u8]) -> HttpError {
    if let Ok(api_error) = serde_json::from_slice::<ApiError>(bytes) {
        return HttpError::Api {
            status: status.as_u16(),
            error: api_error,
        };
    }
    let body = String::from_utf8_lossy(bytes).into_owned();
    HttpError::HttpStatus {
        status: status.as_u16(),
        body,
    }
}

fn is_retryable_upload_chunk_error(err: &HttpError) -> bool {
    match err {
        HttpError::Transport(_) => true,
        HttpError::Api { status, .. } | HttpError::HttpStatus { status, .. } => {
            *status >= 500 || *status == 408 || *status == 429
        }
        HttpError::InvalidUrl(_)
        | HttpError::InvalidJson { .. }
        | HttpError::NoSession
        | HttpError::Validation(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use futures_util::stream;
    use tokio::net::TcpListener;

    async fn spawn_test_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn gif_remove_favorite_rejects_invalid_keys() {
        let client = HttpClient::new("http://127.0.0.1:1").expect("valid client");
        for bad in ["", ".", "..", "a/b", "a\\b", &"x".repeat(129)] {
            let err = client
                .gif_remove_favorite(bad)
                .await
                .expect_err("must reject invalid gif_key");
            assert!(
                matches!(err, HttpError::Validation(_)),
                "expected Validation for {bad:?}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn parse_bytes_response_capped_enforces_limit_on_content_length_and_stream() {
        let app = Router::new()
            .route("/exact", get(|| async { vec![0x42u8; 64] }))
            .route("/over-cl", get(|| async { vec![0x42u8; 65] }))
            .route(
                "/over-stream",
                get(|| async {
                    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                        vec![Ok(vec![0x11u8; 40]), Ok(vec![0x22u8; 40])];
                    Body::from_stream(stream::iter(chunks))
                }),
            )
            .route(
                "/not-found",
                get(|| async { (axum::http::StatusCode::NOT_FOUND, "missing") }),
            );
        let base = spawn_test_server(app).await;
        let raw = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client");

        let resp = raw
            .get(format!("{base}/exact"))
            .send()
            .await
            .expect("exact request");
        let bytes = parse_bytes_response_capped(resp, 64)
            .await
            .expect("exact limit must succeed");
        assert_eq!(bytes.len(), 64);

        let resp = raw
            .get(format!("{base}/over-cl"))
            .send()
            .await
            .expect("over-cl request");
        let err = parse_bytes_response_capped(resp, 64)
            .await
            .expect_err("oversized content-length must fail");
        assert!(matches!(err, HttpError::Transport(_)), "got {err:?}");

        let resp = raw
            .get(format!("{base}/over-stream"))
            .send()
            .await
            .expect("over-stream request");
        let err = parse_bytes_response_capped(resp, 64)
            .await
            .expect_err("oversized streamed body must fail");
        assert!(matches!(err, HttpError::Transport(_)), "got {err:?}");

        let resp = raw
            .get(format!("{base}/not-found"))
            .send()
            .await
            .expect("not-found request");
        let err = parse_bytes_response_capped(resp, 64)
            .await
            .expect_err("404 must return HttpStatus");
        assert!(
            matches!(err, HttpError::HttpStatus { status: 404, .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn download_avatar_rejects_oversized_response() {
        let app = Router::new().route(
            "/api/v1/users/{id}/avatar",
            get(|| async { vec![0xABu8; MAX_AVATAR_DOWNLOAD_BYTES + 1] }),
        );
        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).expect("valid client");
        client
            .set_tokens(Some(SessionTokens {
                access_token: "tok".to_string(),
                refresh_token: "ref".to_string(),
                session_id: Uuid::new_v4(),
                expires_in_secs: 3600,
            }))
            .await;

        let err = client
            .download_avatar(Uuid::new_v4())
            .await
            .expect_err("avatar > 2 MiB must be rejected");
        assert!(matches!(err, HttpError::Transport(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn download_attachment_rejects_oversized_chunked_stream() {
        let ok_id = Uuid::new_v4();
        let over_id = Uuid::new_v4();
        let ok_route = format!("/api/v1/attachments/{ok_id}");
        let over_route = format!("/api/v1/attachments/{over_id}");
        let app = Router::new()
            .route(
                &ok_route,
                get(|| async {
                    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                        vec![Ok(vec![0x11u8; 64]), Ok(vec![0x22u8; 64])];
                    Body::from_stream(stream::iter(chunks))
                }),
            )
            .route(
                &over_route,
                get(|| async {
                    let chunks: Vec<Result<Vec<u8>, std::io::Error>> = vec![
                        Ok(vec![0x11u8; 64]),
                        Ok(vec![0x22u8; 64]),
                        Ok(vec![0x33u8; 1]),
                    ];
                    Body::from_stream(stream::iter(chunks))
                }),
            );
        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).expect("valid client");
        client
            .set_tokens(Some(SessionTokens {
                access_token: "tok".to_string(),
                refresh_token: "ref".to_string(),
                session_id: Uuid::new_v4(),
                expires_in_secs: 3600,
            }))
            .await;

        let bytes = client
            .download_attachment_with_limit(ok_id, 128)
            .await
            .expect("streamed attachment within limit must succeed");
        assert_eq!(bytes.len(), 128);

        let err = client
            .download_attachment_with_limit(over_id, 128)
            .await
            .expect_err("chunked attachment exceeding limit must be rejected");
        assert!(matches!(err, HttpError::Transport(_)), "got {err:?}");
    }

    fn test_tokens() -> SessionTokens {
        SessionTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 3600,
        }
    }

    #[tokio::test]
    async fn http_client_per_chunk_20s_stall_timeout_allows_slow_stream_and_aborts_stalled() {
        use axum::response::IntoResponse;

        let slow_id = Uuid::new_v4();
        let stalled_id = Uuid::new_v4();
        let slow_route = format!("/api/v1/attachments/{slow_id}");
        let stalled_route = format!("/api/v1/attachments/{stalled_id}");

        let app = Router::new()
            .route(
                &slow_route,
                get(|| async {
                    // 5 chunks spaced 45ms apart = 225ms total > 120ms per-chunk timeout,
                    // but every individual chunk arrives well within 120ms.
                    let s = stream::unfold(0u8, |i| async move {
                        if i >= 5 {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(45)).await;
                        Some((Ok::<Vec<u8>, std::io::Error>(vec![b'a' + i; 16]), i + 1))
                    });
                    Body::from_stream(s).into_response()
                }),
            )
            .route(
                &stalled_route,
                get(|| async {
                    // First chunk immediate, second chunk stalls for 400ms (> 120ms stall timeout).
                    let s = stream::unfold(0u8, |i| async move {
                        if i == 0 {
                            Some((Ok::<Vec<u8>, std::io::Error>(vec![0xAA; 16]), 1))
                        } else if i == 1 {
                            tokio::time::sleep(Duration::from_millis(400)).await;
                            Some((Ok::<Vec<u8>, std::io::Error>(vec![0xBB; 16]), 2))
                        } else {
                            None
                        }
                    });
                    Body::from_stream(s).into_response()
                }),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base)
            .unwrap()
            .with_stall_timeout(Duration::from_millis(120));
        client.set_tokens(Some(test_tokens())).await;

        let ok_bytes = client.download_attachment(slow_id).await.unwrap();
        assert_eq!(ok_bytes.len(), 80);

        let err = client
            .download_attachment(stalled_id)
            .await
            .expect_err("stalled stream must abort on per-chunk timeout");
        assert!(matches!(err, HttpError::Transport(ref m) if m.contains("stalled")));
    }

    #[tokio::test]
    async fn http_client_range_download_resumes_and_truncates_on_200_ok() {
        use crate::traits::MemoryPartFileStorage;
        use axum::http::{HeaderMap, HeaderValue, header};
        use axum::response::IntoResponse;

        let payload = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
        let sha_hex = encode_hex_lower(&Sha256::digest(&payload));
        let etag = format!("\"{sha_hex}\"");

        let resume_id = Uuid::new_v4();
        let full200_id = Uuid::new_v4();
        let resume_route = format!("/api/v1/attachments/{resume_id}");
        let full200_route = format!("/api/v1/attachments/{full200_id}");
        let payload_r = payload.clone();
        let etag_r = etag.clone();
        let payload_200 = payload.clone();
        let etag_200 = etag.clone();

        let app = Router::new()
            .route(
                &resume_route,
                get(move |headers: HeaderMap| {
                    let data = payload_r.clone();
                    let etag = etag_r.clone();
                    async move {
                        let range = headers
                            .get(header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let start: usize = range
                            .strip_prefix("bytes=")
                            .and_then(|s| s.strip_suffix('-'))
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let slice = data[start..].to_vec();
                        let end = data.len() - 1;
                        let cr = format!("bytes {start}-{end}/{}", data.len());
                        (
                            StatusCode::PARTIAL_CONTENT,
                            [
                                (header::CONTENT_RANGE, HeaderValue::from_str(&cr).unwrap()),
                                (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                            ],
                            slice,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                &full200_route,
                get(move |_headers: HeaderMap| {
                    let data = payload_200.clone();
                    let etag = etag_200.clone();
                    async move {
                        // Ignore Range and return full 200 OK (e.g. If-Range mismatch).
                        (
                            StatusCode::OK,
                            [(header::ETAG, HeaderValue::from_str(&etag).unwrap())],
                            data,
                        )
                            .into_response()
                    }
                }),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).unwrap();
        client.set_tokens(Some(test_tokens())).await;
        let storage = MemoryPartFileStorage::new();

        // Case 1: Pre-populate first 20 bytes in .part and resume via 206 Partial Content.
        storage.append_chunk("k-resume", &payload[..20]).unwrap();
        let mut progress = Vec::new();
        let out = client
            .download_attachment_resumable(
                &ResumableDownloadSpec {
                    attachment_id: resume_id,
                    part_key: "k-resume",
                    dest_rel_path: "cache/att-resume.bin",
                    expected_sha256: Some(&sha_hex),
                    if_range_etag: Some(&etag),
                    max_allowed_bytes: 1024,
                },
                &storage,
                |done, total| progress.push((done, total)),
            )
            .await
            .unwrap();
        assert_eq!(out.total_bytes, payload.len() as u64);
        assert_eq!(out.resumed_from_bytes, 20);
        assert_eq!(out.sha256_hex, sha_hex);
        assert_eq!(
            storage.read_committed("cache/att-resume.bin"),
            Some(payload.clone())
        );
        assert!(!progress.is_empty());

        // Case 2: Pre-populate stale bytes; server returns 200 OK -> client must truncate(0) first.
        storage
            .append_chunk("k-200", b"STALE-GARBAGE-DATA")
            .unwrap();
        let out2 = client
            .download_attachment_resumable(
                &ResumableDownloadSpec {
                    attachment_id: full200_id,
                    part_key: "k-200",
                    dest_rel_path: "cache/att-200.bin",
                    expected_sha256: Some(&sha_hex),
                    if_range_etag: None,
                    max_allowed_bytes: 1024,
                },
                &storage,
                |_, _| {},
            )
            .await
            .unwrap();
        assert_eq!(out2.resumed_from_bytes, 0);
        assert_eq!(storage.read_committed("cache/att-200.bin"), Some(payload));
    }

    #[tokio::test]
    async fn http_client_range_download_verifies_content_range_and_sha256() {
        use crate::traits::MemoryPartFileStorage;
        use axum::http::{HeaderValue, header};
        use axum::response::IntoResponse;

        let bad_cr_id = Uuid::new_v4();
        let bad_total_id = Uuid::new_v4();
        let bad_sha_id = Uuid::new_v4();

        let app = Router::new()
            .route(
                &format!("/api/v1/attachments/{bad_cr_id}"),
                get(|| async {
                    // Client has 10 bytes, server lies with start=5 -> must reject without append.
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [(
                            header::CONTENT_RANGE,
                            HeaderValue::from_static("bytes 5-19/20"),
                        )],
                        vec![0x11u8; 15],
                    )
                        .into_response()
                }),
            )
            .route(
                &format!("/api/v1/attachments/{bad_total_id}"),
                get(|| async {
                    // Total 5000 exceeds max_allowed_bytes=100.
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [(
                            header::CONTENT_RANGE,
                            HeaderValue::from_static("bytes 10-19/5000"),
                        )],
                        vec![0x22u8; 10],
                    )
                        .into_response()
                }),
            )
            .route(
                &format!("/api/v1/attachments/{bad_sha_id}"),
                get(|| async { (StatusCode::OK, b"corrupted-body".to_vec()).into_response() }),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).unwrap();
        client.set_tokens(Some(test_tokens())).await;
        let storage = MemoryPartFileStorage::new();

        // Wrong start offset in Content-Range: part len must stay 10 (not appended).
        storage.append_chunk("k-bad-cr", &[0u8; 10]).unwrap();
        let err = client
            .download_attachment_resumable(
                &ResumableDownloadSpec {
                    attachment_id: bad_cr_id,
                    part_key: "k-bad-cr",
                    dest_rel_path: "cache/bad-cr.bin",
                    expected_sha256: None,
                    if_range_etag: None,
                    max_allowed_bytes: 100,
                },
                &storage,
                |_, _| {},
            )
            .await
            .expect_err("mismatched Content-Range start must fail");
        assert!(matches!(err, HttpError::Transport(_)));
        assert_eq!(storage.file_len("k-bad-cr").unwrap(), 10);
        assert_eq!(storage.read_committed("cache/bad-cr.bin"), None);

        // Total > max_allowed_bytes in Content-Range.
        storage.append_chunk("k-bad-total", &[0u8; 10]).unwrap();
        let err = client
            .download_attachment_resumable(
                &ResumableDownloadSpec {
                    attachment_id: bad_total_id,
                    part_key: "k-bad-total",
                    dest_rel_path: "cache/bad-total.bin",
                    expected_sha256: None,
                    if_range_etag: None,
                    max_allowed_bytes: 100,
                },
                &storage,
                |_, _| {},
            )
            .await
            .expect_err("Content-Range total exceeding max_allowed_bytes must fail");
        assert!(matches!(err, HttpError::Transport(_)));
        assert_eq!(storage.file_len("k-bad-total").unwrap(), 10);

        // Wrong sha256 -> must fail and NOT commit_atomic.
        let err = client
            .download_attachment_resumable(
                &ResumableDownloadSpec {
                    attachment_id: bad_sha_id,
                    part_key: "k-bad-sha",
                    dest_rel_path: "cache/bad-sha.bin",
                    expected_sha256: Some(
                        "0000000000000000000000000000000000000000000000000000000000000000",
                    ),
                    if_range_etag: None,
                    max_allowed_bytes: 1024,
                },
                &storage,
                |_, _| {},
            )
            .await
            .expect_err("sha256 mismatch must fail");
        assert!(matches!(err, HttpError::Transport(ref m) if m.contains("sha256 mismatch")));
        assert_eq!(storage.read_committed("cache/bad-sha.bin"), None);
    }

    #[tokio::test]
    async fn http_client_range_download_deletes_corrupt_part_on_sha256_mismatch_and_retries() {
        use crate::traits::MemoryPartFileStorage;
        use axum::http::{HeaderMap, HeaderValue, header};
        use axum::response::IntoResponse;

        let att_id = Uuid::new_v4();
        let payload: Vec<u8> = (0u8..96u8).collect();
        let sha_hex = {
            let mut h = Sha256::new();
            h.update(&payload);
            encode_hex_lower(&h.finalize())
        };
        let payload_srv = payload.clone();
        let etag_srv = format!("\"{sha_hex}\"");

        let app = Router::new().route(
            &format!("/api/v1/attachments/{att_id}"),
            get(move |headers: HeaderMap| {
                let data = payload_srv.clone();
                let etag = etag_srv.clone();
                async move {
                    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                        let start: usize = range
                            .strip_prefix("bytes=")
                            .and_then(|s| s.strip_suffix('-'))
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        if start >= data.len() {
                            let cr = format!("bytes */{}", data.len());
                            return (
                                StatusCode::RANGE_NOT_SATISFIABLE,
                                [(header::CONTENT_RANGE, HeaderValue::from_str(&cr).unwrap())],
                            )
                                .into_response();
                        }
                    }
                    (
                        StatusCode::OK,
                        [(header::ETAG, HeaderValue::from_str(&etag).unwrap())],
                        data,
                    )
                        .into_response()
                }
            }),
        );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).unwrap();
        client.set_tokens(Some(test_tokens())).await;
        let storage = MemoryPartFileStorage::new();

        // Pre-populate corrupt .part of exact full length so first attempt hits 416.
        let corrupt = vec![0xFFu8; payload.len()];
        storage.append_chunk("k-corrupt", &corrupt).unwrap();
        storage
            .write_meta("k-corrupt", format!("\"{sha_hex}\"").as_bytes())
            .unwrap();

        let spec = ResumableDownloadSpec {
            attachment_id: att_id,
            part_key: "k-corrupt",
            dest_rel_path: "cache/corrupt-retry.bin",
            expected_sha256: Some(&sha_hex),
            if_range_etag: None,
            max_allowed_bytes: 1024,
        };

        let err = client
            .download_attachment_resumable(&spec, &storage, |_, _| {})
            .await
            .expect_err("corrupt full-length .part must fail sha256 verification");
        assert!(matches!(err, HttpError::Transport(ref m) if m.contains("sha256 mismatch")));
        assert_eq!(storage.file_len("k-corrupt").unwrap(), 0);
        assert_eq!(storage.read_meta("k-corrupt").unwrap(), None);
        assert_eq!(storage.read_committed("cache/corrupt-retry.bin"), None);

        // Retry after .part deletion must download fresh 200 OK and commit valid payload.
        let out = client
            .download_attachment_resumable(&spec, &storage, |_, _| {})
            .await
            .expect("retry after corrupt part deletion must succeed");
        assert_eq!(out.resumed_from_bytes, 0);
        assert_eq!(out.total_bytes, payload.len() as u64);
        assert_eq!(out.sha256_hex, sha_hex);
        assert_eq!(
            storage.read_committed("cache/corrupt-retry.bin"),
            Some(payload)
        );
    }

    #[tokio::test]
    async fn http_client_resumable_upload_recovers_from_mid_stream_drop_and_409_offset() {
        use axum::Json;
        use axum::extract::{Path as AxumPath, Query};
        use axum::http::{HeaderMap, HeaderValue, header};
        use axum::response::IntoResponse;
        use axum::routing::{delete, post, put};
        use chrono::Utc;
        use rudis_proto::AttachmentKind;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Default)]
        struct UploadMockState {
            buf: Vec<u8>,
            forced_409_once: bool,
            dropped_once: bool,
        }

        let state = Arc::new(tokio::sync::Mutex::new(UploadMockState::default()));
        let upload_id = Uuid::new_v4();
        let gone_upload_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let att_id = Uuid::new_v4();
        let gone_flag = Arc::new(AtomicBool::new(false));

        let st_init = Arc::clone(&state);
        let st_chunk = Arc::clone(&state);
        let st_complete = Arc::clone(&state);
        let gone_flag_init = Arc::clone(&gone_flag);

        let app = Router::new()
            .route(
                "/api/v1/chats/{chat_id}/uploads/init",
                post(move |Json(req): Json<ResumableUploadInitRequest>| {
                    let st = Arc::clone(&st_init);
                    let gone = Arc::clone(&gone_flag_init);
                    async move {
                        if gone.load(Ordering::SeqCst) {
                            return (StatusCode::GONE, "expired").into_response();
                        }
                        let guard = st.lock().await;
                        let resp = ResumableUploadInitResponse {
                            upload_id: if req.filename == "gone.bin" {
                                gone_upload_id
                            } else {
                                upload_id
                            },
                            chunk_size: 16,
                            received_bytes: guard.buf.len() as i64,
                            status: ResumableUploadStatus::Uploading,
                            attachment: None,
                        };
                        Json(resp).into_response()
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/chunk",
                put(
                    move |AxumPath(id): AxumPath<Uuid>,
                          Query(q): Query<HashMap<String, u64>>,
                          body: axum::body::Bytes| {
                        let st = Arc::clone(&st_chunk);
                        async move {
                            if id == gone_upload_id {
                                return (StatusCode::GONE, "gone").into_response();
                            }
                            let offset = *q.get("offset").unwrap_or(&0) as usize;
                            let mut guard = st.lock().await;
                            // Simulate transient 503 drop on second chunk (offset == 16)
                            if offset == 16 && !guard.dropped_once {
                                guard.dropped_once = true;
                                return (StatusCode::SERVICE_UNAVAILABLE, "transient")
                                    .into_response();
                            }
                            // Simulate 409 Conflict once at offset == 32 where server already has 16 bytes
                            // (Wait: on resume init returns received_bytes=16, let's simulate server
                            // advancing to 32 then returning 409 with received_bytes=32 if client sends 16)
                            if offset == 16 && !guard.forced_409_once {
                                guard.forced_409_once = true;
                                // Pretend server already wrote bytes 16..32
                                guard.buf.extend_from_slice(&body);
                                return (
                                    StatusCode::CONFLICT,
                                    Json(ResumableUploadConflict {
                                        received_bytes: guard.buf.len() as i64,
                                    }),
                                )
                                    .into_response();
                            }
                            if offset != guard.buf.len() {
                                return (
                                    StatusCode::CONFLICT,
                                    Json(ResumableUploadConflict {
                                        received_bytes: guard.buf.len() as i64,
                                    }),
                                )
                                    .into_response();
                            }
                            guard.buf.extend_from_slice(&body);
                            Json(ResumableUploadChunkResponse {
                                upload_id: id,
                                received_bytes: guard.buf.len() as i64,
                                total_bytes: 48,
                            })
                            .into_response()
                        }
                    },
                ),
            )
            .route(
                "/api/v1/uploads/{id}/complete",
                post(move || {
                    let st = Arc::clone(&st_complete);
                    async move {
                        let guard = st.lock().await;
                        let sha = encode_hex_lower(&Sha256::digest(&guard.buf));
                        Json(AttachmentDto {
                            id: att_id,
                            chat_id,
                            uploader_id: Uuid::new_v4(),
                            kind: AttachmentKind::File,
                            original_filename: "test.bin".to_string(),
                            mime_type: "application/octet-stream".to_string(),
                            size_bytes: guard.buf.len() as i64,
                            width: None,
                            height: None,
                            thumbhash: None,
                            sha256: Some(sha),
                            source_gif_key: None,
                            created_at: Utc::now(),
                        })
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}",
                delete(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/api/v1/network/probe",
                get(|| async { vec![0x5Au8; 36 * 1024] }),
            )
            .route(
                "/api/v1/users/{id}/avatar",
                get(|headers: HeaderMap| async move {
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .and_then(|v| v.to_str().ok())
                        == Some("\"av-etag-1\"")
                    {
                        return StatusCode::NOT_MODIFIED.into_response();
                    }
                    (
                        StatusCode::OK,
                        [(header::ETAG, HeaderValue::from_static("\"av-etag-1\""))],
                        b"avatar-png-bytes".to_vec(),
                    )
                        .into_response()
                }),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).unwrap();
        client.set_tokens(Some(test_tokens())).await;

        let payload: Vec<u8> = (0u8..48).collect();
        let sha = encode_hex_lower(&Sha256::digest(&payload));
        let client_upload_id = Uuid::new_v4();
        let spec = ResumableUploadSpec {
            chat_id,
            client_upload_id,
            mode: AttachmentUploadMode::File,
            filename: "test.bin",
            mime_type: "application/octet-stream",
            sha256_expected: Some(&sha),
            chunk_size: 16,
        };

        // Single call recovers automatically from transient 503 drop on chunk 2 (offset 16),
        // resyncs via init, handles 409 Conflict with received_bytes=32, and completes 48 bytes.
        let dto = client
            .upload_attachment_resumable(&spec, &payload, |_, _| {})
            .await
            .expect("resumable upload must retry transient 503, handle 409 offset, and complete");
        assert_eq!(dto.id, att_id);
        assert_eq!(dto.size_bytes, 48);
        assert_eq!(state.lock().await.buf, payload);

        // 410 Gone on expired upload
        gone_flag.store(true, Ordering::SeqCst);
        let gone_err = client
            .upload_attachment_resumable(&spec, &payload, |_, _| {})
            .await
            .expect_err("410 Gone must be surfaced");
        assert_eq!(gone_err.status(), Some(410));

        // Bonus: verify network_probe and download_avatar_conditional
        let probe = client.network_probe(Duration::from_secs(2)).await.unwrap();
        assert_eq!(probe.bytes_received, 36 * 1024);
        assert!(probe.throughput_kbps > 0.0);

        let uid = Uuid::new_v4();
        let av1 = client.download_avatar_conditional(uid, None).await.unwrap();
        assert_eq!(
            av1,
            AvatarFetchOutcome::Downloaded {
                bytes: b"avatar-png-bytes".to_vec(),
                etag: Some("\"av-etag-1\"".to_string()),
            }
        );
        let av2 = client
            .download_avatar_conditional(uid, Some("\"av-etag-1\""))
            .await
            .unwrap();
        assert_eq!(av2, AvatarFetchOutcome::NotModified);
    }

    #[tokio::test]
    async fn resumable_upload_aborts_on_terminal_complete_4xx_only() {
        use axum::Json;
        use axum::extract::Path as AxumPath;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::{delete, post, put};
        use std::sync::Mutex as StdMutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        enum CompleteReply {
            Plain(u16),
            Api(u16, ErrorCode, &'static str),
        }

        let chat_id = Uuid::new_v4();
        let upload_id = Uuid::new_v4();
        let complete_reply = Arc::new(StdMutex::new(CompleteReply::Plain(422)));
        let delete_calls = Arc::new(AtomicUsize::new(0));

        let complete_reply_route = Arc::clone(&complete_reply);
        let delete_calls_route = Arc::clone(&delete_calls);

        let app = Router::new()
            .route(
                "/api/v1/chats/{chat_id}/uploads/init",
                post(move || async move {
                    Json(ResumableUploadInitResponse {
                        upload_id,
                        chunk_size: 16,
                        received_bytes: 0,
                        status: ResumableUploadStatus::Uploading,
                        attachment: None,
                    })
                }),
            )
            .route(
                "/api/v1/uploads/{id}/chunk",
                put(move |AxumPath(id): AxumPath<Uuid>| async move {
                    Json(ResumableUploadChunkResponse {
                        upload_id: id,
                        received_bytes: 16,
                        total_bytes: 16,
                    })
                }),
            )
            .route(
                "/api/v1/uploads/{id}/complete",
                post(move || {
                    let reply = Arc::clone(&complete_reply_route);
                    async move {
                        let next = reply.lock().unwrap().clone();
                        match next {
                            CompleteReply::Plain(status) => {
                                let code = StatusCode::from_u16(status)
                                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                                (code, "complete failed").into_response()
                            }
                            CompleteReply::Api(status, err_code, msg) => {
                                let code = StatusCode::from_u16(status)
                                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                                (code, Json(ApiError::new(err_code, msg))).into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/api/v1/auth/refresh",
                post(|| async { StatusCode::UNAUTHORIZED }),
            )
            .route(
                "/api/v1/uploads/{id}",
                delete(move || {
                    let calls = Arc::clone(&delete_calls_route);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).unwrap();
        client.set_tokens(Some(test_tokens())).await;

        let payload = vec![0xABu8; 16];
        let spec = ResumableUploadSpec {
            chat_id,
            client_upload_id: Uuid::new_v4(),
            mode: AttachmentUploadMode::File,
            filename: "bad.bin",
            mime_type: "application/octet-stream",
            sha256_expected: None,
            chunk_size: 16,
        };

        // Terminal plain HTTP statuses (413, 415, 422) and terminal API validation errors
        // must trigger best-effort DELETE abort.
        let mut expected_deletes = 0usize;
        for (reply, expected_status) in [
            (CompleteReply::Plain(422), 422u16),
            (CompleteReply::Plain(413), 413),
            (CompleteReply::Plain(415), 415),
            (
                CompleteReply::Api(400, ErrorCode::AttachmentInvalid, "invalid image"),
                400,
            ),
            (
                CompleteReply::Api(413, ErrorCode::PayloadTooLarge, "file too large"),
                413,
            ),
            (
                CompleteReply::Api(400, ErrorCode::ValidationError, "bad mime"),
                400,
            ),
        ] {
            client.set_tokens(Some(test_tokens())).await;
            *complete_reply.lock().unwrap() = reply;
            let err = client
                .upload_attachment_resumable(&spec, &payload, |_, _| {})
                .await
                .expect_err("terminal complete error must fail");
            assert_eq!(err.status(), Some(expected_status));
            expected_deletes += 1;
            assert_eq!(delete_calls.load(Ordering::SeqCst), expected_deletes);
        }

        // Non-terminal errors (including 400 BadRequest "upload is incomplete", 401/403/409,
        // 404/408/410/429/503) must NOT abort the upload.
        for (reply, expected_status) in [
            (
                CompleteReply::Api(400, ErrorCode::BadRequest, "upload is incomplete"),
                400u16,
            ),
            (CompleteReply::Plain(400), 400),
            (CompleteReply::Plain(401), 401),
            (CompleteReply::Plain(403), 403),
            (CompleteReply::Plain(404), 404),
            (CompleteReply::Plain(408), 408),
            (CompleteReply::Plain(409), 409),
            (CompleteReply::Plain(410), 410),
            (CompleteReply::Plain(429), 429),
            (CompleteReply::Plain(503), 503),
        ] {
            client.set_tokens(Some(test_tokens())).await;
            *complete_reply.lock().unwrap() = reply;
            let err = client
                .upload_attachment_resumable(&spec, &payload, |_, _| {})
                .await
                .expect_err("non-2xx complete must fail");
            assert_eq!(err.status(), Some(expected_status));
            assert_eq!(
                delete_calls.load(Ordering::SeqCst),
                expected_deletes,
                "status {expected_status} must not trigger abort"
            );
        }
    }

    #[tokio::test]
    async fn download_attachment_preview_uses_variant_query_and_falls_back_on_400() {
        use axum::extract::Query;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        type SeenQueries = Arc<Mutex<Vec<(Uuid, Option<String>)>>>;

        let preview_id = Uuid::new_v4();
        let legacy_id = Uuid::new_v4();
        let seen_queries: SeenQueries = Arc::new(Mutex::new(Vec::new()));
        let seen_p = Arc::clone(&seen_queries);
        let seen_l = Arc::clone(&seen_queries);

        let app = Router::new()
            .route(
                &format!("/api/v1/attachments/{preview_id}"),
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let seen_p = Arc::clone(&seen_p);
                    async move {
                        let variant = params.get("variant").cloned();
                        seen_p.lock().unwrap().push((preview_id, variant.clone()));
                        if variant.as_deref() == Some("preview") {
                            (StatusCode::OK, b"preview-480".to_vec()).into_response()
                        } else {
                            (StatusCode::OK, b"original-full".to_vec()).into_response()
                        }
                    }
                }),
            )
            .route(
                &format!("/api/v1/attachments/{legacy_id}"),
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let seen_l = Arc::clone(&seen_l);
                    async move {
                        let variant = params.get("variant").cloned();
                        seen_l.lock().unwrap().push((legacy_id, variant.clone()));
                        if variant.is_some() {
                            (StatusCode::BAD_REQUEST, "unknown query").into_response()
                        } else {
                            (StatusCode::OK, b"legacy-original".to_vec()).into_response()
                        }
                    }
                }),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).expect("http client");
        client.set_tokens(Some(test_tokens())).await;

        let orig_url = client.attachment_url(preview_id).expect("orig url");
        let prev_url = client
            .attachment_preview_url(preview_id)
            .expect("preview url");
        assert_eq!(orig_url.query(), None);
        assert_eq!(prev_url.query(), Some("variant=preview"));

        let prev_bytes = client
            .download_attachment_preview(preview_id)
            .await
            .expect("preview download");
        assert_eq!(prev_bytes, b"preview-480");

        let orig_bytes = client
            .download_attachment(preview_id)
            .await
            .expect("original download");
        assert_eq!(orig_bytes, b"original-full");

        // Legacy server rejecting `?variant=preview` with 400 falls back to original.
        let legacy_bytes = client
            .download_attachment_preview(legacy_id)
            .await
            .expect("legacy fallback download");
        assert_eq!(legacy_bytes, b"legacy-original");

        let recorded = seen_queries.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                (preview_id, Some("preview".to_string())),
                (preview_id, None),
                (legacy_id, Some("preview".to_string())),
                (legacy_id, None),
            ]
        );
    }

    #[tokio::test]
    async fn download_attachment_preview_with_variant_parses_rudis_variant_header() {
        use axum::http::{HeaderValue, StatusCode};
        use axum::response::IntoResponse;

        let orig_hdr_id = Uuid::new_v4();
        let prev_hdr_id = Uuid::new_v4();
        let no_hdr_id = Uuid::new_v4();
        let legacy_id = Uuid::new_v4();

        let app = Router::new()
            .route(
                &format!("/api/v1/attachments/{orig_hdr_id}"),
                get(|| async {
                    let mut resp = (StatusCode::OK, b"small-orig".to_vec()).into_response();
                    resp.headers_mut()
                        .insert("x-rudis-variant", HeaderValue::from_static("original"));
                    resp
                }),
            )
            .route(
                &format!("/api/v1/attachments/{prev_hdr_id}"),
                get(|| async {
                    let mut resp = (StatusCode::OK, b"scaled-prev".to_vec()).into_response();
                    resp.headers_mut()
                        .insert("x-rudis-variant", HeaderValue::from_static("preview"));
                    resp
                }),
            )
            .route(
                &format!("/api/v1/attachments/{no_hdr_id}"),
                get(|| async { (StatusCode::OK, b"unknown-variant".to_vec()).into_response() }),
            )
            .route(
                &format!("/api/v1/attachments/{legacy_id}"),
                get(
                    |axum::extract::Query(params): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                        if params.contains_key("variant") {
                            (StatusCode::BAD_REQUEST, "unknown query").into_response()
                        } else {
                            (StatusCode::OK, b"legacy-orig".to_vec()).into_response()
                        }
                    },
                ),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).expect("http client");
        client.set_tokens(Some(test_tokens())).await;

        let orig = client
            .download_attachment_preview_with_variant(orig_hdr_id)
            .await
            .expect("original header download");
        assert_eq!(orig.bytes, b"small-orig");
        assert_eq!(orig.variant, Some(AttachmentVariant::Original));

        let prev = client
            .download_attachment_preview_with_variant(prev_hdr_id)
            .await
            .expect("preview header download");
        assert_eq!(prev.bytes, b"scaled-prev");
        assert_eq!(prev.variant, Some(AttachmentVariant::Preview));

        let none = client
            .download_attachment_preview_with_variant(no_hdr_id)
            .await
            .expect("missing header download");
        assert_eq!(none.bytes, b"unknown-variant");
        assert_eq!(none.variant, None);

        let legacy = client
            .download_attachment_preview_with_variant(legacy_id)
            .await
            .expect("legacy 400 fallback download");
        assert_eq!(legacy.bytes, b"legacy-orig");
        assert_eq!(legacy.variant, Some(AttachmentVariant::Original));
    }

    #[tokio::test]
    async fn resumable_upload_from_file_streams_chunks_and_errors_on_missing_file() {
        use axum::Json;
        use axum::extract::{Path as AxumPath, Query};
        use axum::response::IntoResponse;
        use axum::routing::{post, put};
        use chrono::Utc;
        use rudis_proto::AttachmentKind;
        use std::collections::HashMap;

        #[derive(Default)]
        struct FileUploadMockState {
            init_total_bytes: Option<i64>,
            init_sha256: Option<String>,
            chunk_offsets: Vec<u64>,
            buf: Vec<u8>,
        }

        let state = Arc::new(tokio::sync::Mutex::new(FileUploadMockState::default()));
        let upload_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let att_id = Uuid::new_v4();

        let st_init = Arc::clone(&state);
        let st_chunk = Arc::clone(&state);
        let st_complete = Arc::clone(&state);

        let app = Router::new()
            .route(
                "/api/v1/chats/{chat_id}/uploads/init",
                post(move |Json(req): Json<ResumableUploadInitRequest>| {
                    let st = Arc::clone(&st_init);
                    async move {
                        let mut guard = st.lock().await;
                        guard.init_total_bytes = Some(req.total_bytes);
                        guard.init_sha256 = req.sha256_expected;
                        Json(ResumableUploadInitResponse {
                            upload_id,
                            chunk_size: 32,
                            received_bytes: guard.buf.len() as i64,
                            status: ResumableUploadStatus::Uploading,
                            attachment: None,
                        })
                        .into_response()
                    }
                }),
            )
            .route(
                "/api/v1/uploads/{id}/chunk",
                put(
                    move |AxumPath(id): AxumPath<Uuid>,
                          Query(q): Query<HashMap<String, u64>>,
                          body: axum::body::Bytes| {
                        let st = Arc::clone(&st_chunk);
                        async move {
                            let offset = *q.get("offset").unwrap_or(&0);
                            let mut guard = st.lock().await;
                            guard.chunk_offsets.push(offset);
                            guard.buf.extend_from_slice(&body);
                            Json(ResumableUploadChunkResponse {
                                upload_id: id,
                                received_bytes: guard.buf.len() as i64,
                                total_bytes: guard.init_total_bytes.unwrap_or(0),
                            })
                            .into_response()
                        }
                    },
                ),
            )
            .route(
                "/api/v1/uploads/{id}/complete",
                post(move || {
                    let st = Arc::clone(&st_complete);
                    async move {
                        let guard = st.lock().await;
                        let sha = encode_hex_lower(&Sha256::digest(&guard.buf));
                        Json(AttachmentDto {
                            id: att_id,
                            chat_id,
                            uploader_id: Uuid::new_v4(),
                            kind: AttachmentKind::File,
                            original_filename: "streamed.bin".to_string(),
                            mime_type: "application/octet-stream".to_string(),
                            size_bytes: guard.buf.len() as i64,
                            width: None,
                            height: None,
                            thumbhash: None,
                            sha256: Some(sha),
                            source_gif_key: None,
                            created_at: Utc::now(),
                        })
                    }
                }),
            );

        let base = spawn_test_server(app).await;
        let client = HttpClient::new(&base).expect("http client");
        client.set_tokens(Some(test_tokens())).await;

        let payload: Vec<u8> = (0u8..100).collect();
        let expected_sha = encode_hex_lower(&Sha256::digest(&payload));
        let temp_path =
            std::env::temp_dir().join(format!("rudis-resumable-stream-{}.bin", Uuid::new_v4()));
        std::fs::write(&temp_path, &payload).expect("write temp upload file");

        let spec = ResumableUploadSpec {
            chat_id,
            client_upload_id: Uuid::new_v4(),
            mode: AttachmentUploadMode::File,
            filename: "streamed.bin",
            mime_type: "application/octet-stream",
            sha256_expected: None,
            chunk_size: 32,
        };

        let mut progress_events = Vec::new();
        let mut tracked_ids = Vec::new();
        let dto = client
            .upload_attachment_resumable_from_file(
                &spec,
                &temp_path,
                |sent, total| progress_events.push((sent, total)),
                |id| tracked_ids.push(id),
            )
            .await
            .expect("streaming file resumable upload must succeed");
        let _ = std::fs::remove_file(&temp_path);

        assert_eq!(dto.id, att_id);
        assert_eq!(dto.size_bytes, 100);
        assert_eq!(dto.sha256.as_deref(), Some(expected_sha.as_str()));
        assert_eq!(tracked_ids, vec![Some(upload_id), None]);
        assert_eq!(progress_events.first().copied(), Some((0, 100)));
        assert_eq!(progress_events.last().copied(), Some((100, 100)));

        let guard = state.lock().await;
        assert_eq!(guard.init_total_bytes, Some(100));
        assert_eq!(guard.init_sha256.as_deref(), Some(expected_sha.as_str()));
        assert_eq!(guard.chunk_offsets, vec![0, 32, 64, 96]);
        assert_eq!(guard.buf, payload);
        drop(guard);

        // Negative case: missing file must return Transport error without panicking.
        let missing_path =
            std::env::temp_dir().join(format!("rudis-resumable-missing-{}.bin", Uuid::new_v4()));
        let missing_err = client
            .upload_attachment_resumable_from_file(&spec, &missing_path, |_, _| {}, |_| {})
            .await
            .expect_err("missing file must fail");
        assert!(
            matches!(missing_err, HttpError::Transport(ref msg) if msg.contains("failed to open upload file")),
            "unexpected error for missing file: {missing_err:?}"
        );
    }
}
