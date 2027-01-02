//! Asynchronous HTTP REST client for `rudis-server` with single-flight token refresh.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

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
    RegisterRequest, RotateStaticInviteResponse, SearchMessagesQuery, SearchMessagesResponse,
    SendMessageRequest, ServerInfoDto, StartCallRequest, StartCallResponse, StickerSearchResponse,
    TelemetryBatchRequest, TelemetryBatchResponse, UpdateAdminSettingsRequest,
    UpdateAdminUserRequest, UpdateCallStateRequest, UpdateChatRequest, UpdateProfileRequest,
    UpdateRemoteAudioRequest, UpdateRemoteAudioResponse, UpgradeGuestRequest, UserDto,
    UserSummaryDto, WsTicketResponse,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, RwLock};
use tokio_util::io::ReaderStream;
use url::Url;
use uuid::Uuid;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const ATTACHMENT_TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_ATTACHMENT_DOWNLOAD_BYTES: usize = MAX_ATTACHMENT_BYTES_SETTING as usize;
const MAX_AVATAR_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_PICKER_MEDIA_BYTES: usize = 12 * 1024 * 1024;
const MAX_JSON_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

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
            .redirect(reqwest::redirect::Policy::none());
        if is_loopback_url(&base_url) {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|err| HttpError::Transport(err.to_string()))?;

        Ok(Self {
            base_url,
            client,
            tokens: Arc::new(RwLock::new(TokenState {
                epoch: 0,
                tokens: None,
            })),
            refresh_lock: Arc::new(Mutex::new(())),
            on_token_refresh: Arc::new(RwLock::new(None)),
        })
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

    pub async fn download_attachment(&self, attachment_id: Uuid) -> Result<Vec<u8>, HttpError> {
        self.download_attachment_with_limit(attachment_id, MAX_ATTACHMENT_DOWNLOAD_BYTES)
            .await
    }

    async fn download_attachment_with_limit(
        &self,
        attachment_id: Uuid,
        max_bytes: usize,
    ) -> Result<Vec<u8>, HttpError> {
        let att_seg = attachment_id.to_string();
        let url = self.endpoint(&["api", "v1", "attachments", &att_seg])?;
        let resp = self
            .send_authed_raw(|token| {
                self.client
                    .get(url.clone())
                    .timeout(ATTACHMENT_TRANSFER_TIMEOUT)
                    .bearer_auth(token)
            })
            .await?;
        parse_bytes_response_capped(resp, max_bytes).await
    }

    /// Streams `GET /api/v1/attachments/{id}` directly to `dest_path` without buffering the whole
    /// payload in memory. Removes `dest_path` if an I/O or transport error occurs mid-transfer.
    pub async fn download_attachment_to_path(
        &self,
        attachment_id: Uuid,
        dest_path: &Path,
    ) -> Result<u64, HttpError> {
        let att_seg = attachment_id.to_string();
        let url = self.endpoint(&["api", "v1", "attachments", &att_seg])?;
        let mut resp = self
            .send_authed_raw(|token| {
                self.client
                    .get(url.clone())
                    .timeout(ATTACHMENT_TRANSFER_TIMEOUT)
                    .bearer_auth(token)
            })
            .await?;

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
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|err| HttpError::Transport(err.to_string()))?
            {
                file.write_all(&chunk).await.map_err(|err| {
                    HttpError::Transport(format!("failed to write download file: {err}"))
                })?;
                total_bytes = total_bytes.saturating_add(chunk.len() as u64);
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
}
