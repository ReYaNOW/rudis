//! Frozen Stage 1 UI state snapshot and command contract between `rudis-core` and `rudis-ui`.
//!
//! This module contains zero dependencies on `rudis-platform`, `winit`, `glow`, or `livekit`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rudis_media::DecodedRgba;
use rudis_proto::{
    AdminOverviewDto, AdminTelemetrySummaryDto, AttachmentDto, AttachmentUploadMode, CallKind,
    CallParticipantState, CallStatus, CallSummaryDto, ChatKind, ChatMemberDto, ChatMemberRole,
    CreateInviteRequest, EffectiveNetworkMode, FavoriteGifDto, GifCategoryDto, GifItemDto,
    InviteDto, LinkPreviewDto, MessageDto, NetworkModePreference, NetworkTransportClass,
    ServerInfoDto, StickerItemDto, UpdateAdminSettingsRequest, UserDto, UserSummaryDto,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::traits::{
    AudioAppSourceInfo, CallPipelineTelemetry, DeviceId, GlobalHotkeyBackendStatus,
    GlobalHotkeysConfig, LocalScreenShareState, MediaDevice, ScreenAudioMode, ScreenContentType,
    ScreenFrameRate, ScreenResolution, ScreenShareConfig, ScreenShareDefaults, ScreenSourceInfo,
    VoiceMode,
};

/// High-level authentication lifecycle phase rendered by the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthPhase {
    #[default]
    LoggedOut,
    Authenticating,
    Authenticated,
}

/// WebSocket synchronization transport state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WsConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
}

/// Sidebar/header summary of a chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatSummaryView {
    pub id: Uuid,
    pub kind: ChatKind,
    pub title: String,
    pub raw_title: Option<String>,
    pub peer_user_id: Option<Uuid>,
    pub peer_online: bool,
    pub member_count: usize,
    pub my_role: Option<ChatMemberRole>,
    pub last_msg_seq: i64,
    pub last_read_seq: i64,
    pub unread_count: u64,
    pub muted_until: Option<DateTime<Utc>>,
    pub last_message_preview: Option<String>,
    pub last_message_at: Option<DateTime<Utc>>,
    pub active_call_id: Option<Uuid>,
}

/// Delivery status of an optimistic outbox message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboxStatus {
    Sending,
    Failed { error: String, retryable: bool },
}

/// OS memory pressure level forwarded to [`CoreCommand::TrimMemory`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryTrimLevel {
    Moderate,
    Critical,
}

/// Optimistic in-memory message awaiting server acknowledgment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxItemView {
    pub client_msg_id: Uuid,
    pub chat_id: Uuid,
    pub body: String,
    pub reply_to_id: Option<Uuid>,
    pub attachment_ids: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
    pub status: OutboxStatus,
}

/// Download/decode lifecycle state for an attachment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AttachmentLoadState {
    #[default]
    Idle,
    Loading {
        progress_pct: Option<u8>,
    },
    Ready {
        local_path: Option<String>,
    },
    Failed(String),
}

/// Download/decode lifecycle state for a GIF or sticker picker preview thumbnail.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GifPreviewState {
    #[default]
    Idle,
    Loading,
    ReadyStatic {
        first_frame: Arc<DecodedRgba>,
        is_animated: bool,
    },
    ReadyAnimated(Arc<DecodedRgba>),
    Failed(String),
}

impl GifPreviewState {
    /// Returns the decoded RGBA buffer when at least the first frame is ready.
    #[must_use]
    pub fn decoded(&self) -> Option<&Arc<DecodedRgba>> {
        match self {
            Self::ReadyStatic { first_frame, .. } => Some(first_frame),
            Self::ReadyAnimated(decoded) => Some(decoded),
            Self::Idle | Self::Loading | Self::Failed(_) => None,
        }
    }

    /// Returns `true` when at least the first frame is decoded and ready to draw.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::ReadyStatic { .. } | Self::ReadyAnimated(_))
    }

    /// Returns `true` when full animation frames are decoded and ready to play.
    #[must_use]
    pub const fn is_animated_ready(&self) -> bool {
        matches!(self, Self::ReadyAnimated(_))
    }
}

/// Per-participant state inside the active call panel.
#[derive(Clone, Debug, PartialEq)]
pub struct CallParticipantView {
    pub user_id: Uuid,
    pub display_name: String,
    pub state: CallParticipantState,
    pub muted: bool,
    pub deafened: bool,
    pub camera_on: bool,
    pub speaking: bool,
    pub local_volume: f32,
    pub screen_sharing: bool,
    pub screen_width: u32,
    pub screen_height: u32,
    pub screen_fps: u32,
    pub screen_audio_active: bool,
    pub screen_local_volume: f32,
    pub rtt_ms: Option<u32>,
    pub vad_threshold_db: Option<f32>,
    pub mic_gain: Option<f32>,
}

/// State of the single active voice/video call joined by this client.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveCallState {
    pub call_id: Uuid,
    pub chat_id: Uuid,
    pub kind: CallKind,
    pub status: CallStatus,
    pub started_at: DateTime<Utc>,
    pub connected: bool,
    pub reconnecting: bool,
    pub muted: bool,
    pub deafened: bool,
    pub camera_on: bool,
    pub local_screen_share: Option<LocalScreenShareState>,
    pub participants: Vec<CallParticipantView>,
}

/// State of an incoming DM call overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingCallState {
    pub call_id: Uuid,
    pub chat_id: Uuid,
    pub caller_id: Uuid,
    pub caller_name: String,
    pub with_video: bool,
    pub received_at: DateTime<Utc>,
}

/// Default lookback window (in hours) for the admin telemetry dashboard.
pub const DEFAULT_ADMIN_TELEMETRY_HOURS: u32 = 24;

fn default_true() -> bool {
    true
}

fn default_telemetry_enabled() -> bool {
    true
}

fn default_ptt_key() -> String {
    "KeyV".to_string()
}

fn default_unit_gain() -> f32 {
    1.0
}

/// Live media transport telemetry for the active call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConnectionQuality {
    pub rtt_ms: Option<u32>,
    pub jitter_ms: Option<u32>,
    pub loss_pct: f32,
    pub transport: String,
    pub screen_codec: Option<String>,
    pub screen_hw_encoder: Option<bool>,
    pub screen_bitrate_kbps: Option<u32>,
}

/// Active video delivery status while `EffectiveNetworkMode::Survival` is engaged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurvivalVideoStatus {
    #[default]
    Inactive,
    TileScreen,
    SingleWebcam(Uuid),
    SuspendedForVoice,
}

/// Local client preferences persisted in `StateStorage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientSettingsView {
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    pub notifications_enabled: bool,
    pub sounds_enabled: bool,
    pub voice_mode: VoiceMode,
    pub vad_threshold: f32,
    #[serde(default = "default_ptt_key")]
    pub ptt_key: String,
    pub selected_audio_input: Option<DeviceId>,
    pub selected_audio_output: Option<DeviceId>,
    pub selected_camera: Option<DeviceId>,
    #[serde(default)]
    pub peer_volumes: HashMap<Uuid, f32>,
    #[serde(default)]
    pub sidebar_width_dp: Option<f32>,
    #[serde(default)]
    pub members_width_dp: Option<f32>,
    #[serde(default)]
    pub recent_emojis: Vec<String>,
    #[serde(default = "default_telemetry_enabled")]
    pub telemetry_enabled: bool,
    #[serde(default)]
    pub hotkeys: Option<GlobalHotkeysConfig>,
    #[serde(default)]
    pub call_panel_height_dp: Option<f32>,
    #[serde(default)]
    pub screen_volumes: HashMap<Uuid, f32>,
    #[serde(default)]
    pub screen_share_defaults: ScreenShareDefaults,
    #[serde(default = "default_unit_gain")]
    pub mic_gain: f32,
    #[serde(default = "default_unit_gain")]
    pub master_output_volume: f32,
    #[serde(default)]
    pub show_gif_metadata: bool,
    #[serde(default)]
    pub autoscroll_on_typing: bool,
    #[serde(default = "default_true")]
    pub ai_noise_suppression: bool,
    #[serde(default)]
    pub network_mode_pref: NetworkModePreference,
    #[serde(default)]
    pub hw_h264_disabled: bool,
}

impl Default for ClientSettingsView {
    fn default() -> Self {
        Self {
            minimize_to_tray: true,
            notifications_enabled: true,
            sounds_enabled: true,
            voice_mode: VoiceMode::default(),
            vad_threshold: -42.0,
            ptt_key: default_ptt_key(),
            selected_audio_input: None,
            selected_audio_output: None,
            selected_camera: None,
            peer_volumes: HashMap::new(),
            sidebar_width_dp: None,
            members_width_dp: None,
            recent_emojis: Vec::new(),
            telemetry_enabled: true,
            hotkeys: None,
            call_panel_height_dp: None,
            screen_volumes: HashMap::new(),
            screen_share_defaults: ScreenShareDefaults::default(),
            mic_gain: 1.0,
            master_output_volume: 1.0,
            show_gif_metadata: false,
            autoscroll_on_typing: false,
            ai_noise_suppression: true,
            network_mode_pref: NetworkModePreference::Auto,
            hw_h264_disabled: false,
        }
    }
}

/// User-facing metadata for an offered application update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOfferView {
    pub current_version: String,
    pub latest_version: String,
    pub min_supported_version: Option<String>,
    pub release_notes: Option<String>,
    pub size_bytes: u64,
    pub source_host: String,
    pub download_host: String,
    pub mandatory: bool,
    pub can_switch_server: bool,
}

/// UI-visible state machine for the auto-update workflow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateUiState {
    #[default]
    Idle,
    Available {
        info: UpdateOfferView,
        dismissed: bool,
    },
    MandatoryUnsupported {
        current_version: String,
        latest_version: String,
        min_supported_version: Option<String>,
        release_notes: Option<String>,
        source_host: String,
        can_switch_server: bool,
    },
    Downloading {
        info: UpdateOfferView,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    Verifying {
        info: UpdateOfferView,
    },
    Installing {
        info: UpdateOfferView,
    },
    ReadyToRestart {
        info: UpdateOfferView,
    },
    ManualActionRequired {
        info: UpdateOfferView,
        message: String,
        archive_path: Option<String>,
    },
    Failed {
        info: UpdateOfferView,
        message: String,
    },
}

/// Delivery status of a manually triggered diagnostic log upload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DiagnosticReportStatus {
    #[default]
    Idle,
    Sending,
    Sent {
        report_id: i64,
    },
    Failed(String),
}

/// Complete immutable snapshot of client state consumed by `rudis-ui`.
#[derive(Clone, Debug, PartialEq)]
pub struct AppStateSnapshot {
    pub revision: u64,
    pub auth_phase: AuthPhase,
    pub restoring_session: bool,
    pub ws_state: WsConnectionState,
    pub server_url: String,
    pub server_info: Option<ServerInfoDto>,
    pub auth_error: Option<String>,
    pub status_banner: Option<String>,
    pub status_banner_seq: u64,
    pub me: Option<UserDto>,
    pub directory_users: Vec<UserSummaryDto>,
    pub chats: Vec<ChatSummaryView>,
    pub chats_loaded: bool,
    pub selected_chat_id: Option<Uuid>,
    pub chat_members: HashMap<Uuid, Vec<ChatMemberDto>>,
    pub messages: Vec<MessageDto>,
    pub has_older_messages: bool,
    pub has_newer_messages: bool,
    pub outbox: Vec<OutboxItemView>,
    pub pending_uploads: Vec<AttachmentDto>,
    pub search_results: Vec<MessageDto>,
    pub around_seq: Option<i64>,
    pub decoded_images: HashMap<Uuid, Arc<DecodedRgba>>,
    pub decoded_image_is_preview: HashSet<Uuid>,
    pub attachment_states: HashMap<Uuid, AttachmentLoadState>,
    pub link_previews: HashMap<String, LinkPreviewDto>,
    pub active_calls_by_chat: HashMap<Uuid, CallSummaryDto>,
    pub active_call: Option<ActiveCallState>,
    pub incoming_call: Option<IncomingCallState>,
    pub local_muted: bool,
    pub local_deafened: bool,
    pub local_mic_level: f32,
    pub connection_quality: ConnectionQuality,
    pub call_pipeline_telemetry: CallPipelineTelemetry,
    pub client_log_path: Option<String>,
    pub diagnostic_report_status: DiagnosticReportStatus,
    pub livekit_degraded: bool,
    pub mic_test_active: bool,
    pub camera_preview_active: bool,
    pub audio_inputs: Vec<MediaDevice>,
    pub audio_outputs: Vec<MediaDevice>,
    pub cameras: Vec<MediaDevice>,
    pub screen_sources: Vec<ScreenSourceInfo>,
    pub screen_audio_sources: Vec<AudioAppSourceInfo>,
    pub global_hotkey_status: GlobalHotkeyBackendStatus,
    pub settings: ClientSettingsView,
    pub admin_overview: Option<AdminOverviewDto>,
    pub admin_telemetry: Option<AdminTelemetrySummaryDto>,
    pub admin_telemetry_loading: bool,
    pub admin_telemetry_error: Option<String>,
    pub admin_telemetry_hours: u32,
    pub admin_invites: Vec<InviteDto>,
    pub admin_users: Vec<UserDto>,
    pub last_created_invite_plaintext: Option<String>,
    pub secret_store_warning: Option<String>,
    pub online_user_ids: HashSet<Uuid>,
    pub typing_users: HashMap<Uuid, Vec<String>>,
    pub update: UpdateUiState,
    pub gif_configured: bool,
    pub gif_loading: bool,
    pub gif_error: Option<String>,
    pub gif_query: String,
    pub gif_items: Vec<GifItemDto>,
    pub gif_has_next: bool,
    pub gif_next_page: u32,
    pub gif_loading_more: bool,
    pub gif_active_query: String,
    pub gif_categories: Vec<GifCategoryDto>,
    pub gif_categories_loading: bool,
    pub gif_categories_loaded: bool,
    pub gif_categories_error: Option<String>,
    pub gif_favorites: Vec<FavoriteGifDto>,
    pub gif_favorites_loaded: bool,
    pub gif_previews: HashMap<String, GifPreviewState>,
    pub sticker_configured: bool,
    pub sticker_items: Vec<StickerItemDto>,
    pub sticker_loading: bool,
    pub sticker_loading_more: bool,
    pub sticker_has_next: bool,
    pub sticker_next_page: u32,
    pub sticker_error: Option<String>,
    pub sticker_active_query: String,
    pub avatar_images: HashMap<(Uuid, String), Arc<DecodedRgba>>,
    pub avatar_uploading: bool,
    pub avatar_error: Option<String>,
    pub is_suspended: bool,
    pub active_audio_output: Option<DeviceId>,
    pub media_cache_bytes: u64,
    pub network_mode_pref: NetworkModePreference,
    pub effective_network_mode: EffectiveNetworkMode,
    pub survival_video_status: SurvivalVideoStatus,
    pub screen_audio_override: bool,
    pub hw_h264_disabled: bool,
}

impl Default for AppStateSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            auth_phase: AuthPhase::default(),
            restoring_session: false,
            ws_state: WsConnectionState::default(),
            server_url: String::new(),
            server_info: None,
            auth_error: None,
            status_banner: None,
            status_banner_seq: 0,
            me: None,
            directory_users: Vec::new(),
            chats: Vec::new(),
            chats_loaded: false,
            selected_chat_id: None,
            chat_members: HashMap::new(),
            messages: Vec::new(),
            has_older_messages: false,
            has_newer_messages: false,
            outbox: Vec::new(),
            pending_uploads: Vec::new(),
            search_results: Vec::new(),
            around_seq: None,
            decoded_images: HashMap::new(),
            decoded_image_is_preview: HashSet::new(),
            attachment_states: HashMap::new(),
            active_calls_by_chat: HashMap::new(),
            active_call: None,
            incoming_call: None,
            local_muted: false,
            local_deafened: false,
            local_mic_level: 0.0,
            connection_quality: ConnectionQuality::default(),
            call_pipeline_telemetry: CallPipelineTelemetry::default(),
            client_log_path: None,
            diagnostic_report_status: DiagnosticReportStatus::default(),
            livekit_degraded: false,
            mic_test_active: false,
            camera_preview_active: false,
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            cameras: Vec::new(),
            screen_sources: Vec::new(),
            screen_audio_sources: Vec::new(),
            global_hotkey_status: GlobalHotkeyBackendStatus::Unavailable,
            settings: ClientSettingsView::default(),
            admin_overview: None,
            admin_telemetry: None,
            admin_telemetry_loading: false,
            admin_telemetry_error: None,
            admin_telemetry_hours: DEFAULT_ADMIN_TELEMETRY_HOURS,
            admin_invites: Vec::new(),
            admin_users: Vec::new(),
            last_created_invite_plaintext: None,
            secret_store_warning: None,
            online_user_ids: HashSet::new(),
            typing_users: HashMap::new(),
            link_previews: HashMap::new(),
            update: UpdateUiState::default(),
            gif_configured: true,
            gif_loading: false,
            gif_error: None,
            gif_query: String::new(),
            gif_items: Vec::new(),
            gif_has_next: false,
            gif_next_page: 0,
            gif_loading_more: false,
            gif_active_query: String::new(),
            gif_categories: Vec::new(),
            gif_categories_loading: false,
            gif_categories_loaded: false,
            gif_categories_error: None,
            gif_favorites: Vec::new(),
            gif_favorites_loaded: false,
            gif_previews: HashMap::new(),
            sticker_configured: true,
            sticker_items: Vec::new(),
            sticker_loading: false,
            sticker_loading_more: false,
            sticker_has_next: false,
            sticker_next_page: 0,
            sticker_error: None,
            sticker_active_query: String::new(),
            avatar_images: HashMap::new(),
            avatar_uploading: false,
            avatar_error: None,
            is_suspended: false,
            active_audio_output: None,
            media_cache_bytes: 0,
            network_mode_pref: NetworkModePreference::Auto,
            effective_network_mode: EffectiveNetworkMode::Normal,
            survival_video_status: SurvivalVideoStatus::Inactive,
            screen_audio_override: false,
            hw_h264_disabled: false,
        }
    }
}

impl AppStateSnapshot {
    /// Returns the user's current microphone mute state (both in-call and outside a call).
    #[must_use]
    pub const fn is_muted(&self) -> bool {
        self.local_muted
    }

    /// Returns the user's current deafen state (both in-call and outside a call).
    #[must_use]
    pub const fn is_deafened(&self) -> bool {
        self.local_deafened
    }
}

/// Complete closed set of commands sent from `rudis-ui` to `rudis-core`.
#[derive(Clone, Debug, PartialEq)]
pub enum CoreCommand {
    // Auth & server discovery
    ProbeServerInfo {
        server_url: String,
    },
    Register {
        server_url: String,
        username: String,
        display_name: String,
        password: String,
        invite_code: Option<String>,
    },
    Login {
        server_url: String,
        username: String,
        password: String,
    },
    GuestLogin {
        server_url: String,
        display_name: String,
        invite_code: Option<String>,
    },
    UpgradeGuest {
        username: String,
        password: String,
        display_name: Option<String>,
    },
    Logout,

    // Users, chats & window focus
    LoadUsers,
    SelectChat {
        chat_id: Option<Uuid>,
    },
    CreateDm {
        peer_user_id: Uuid,
    },
    CreateGroup {
        title: String,
        member_ids: Vec<Uuid>,
    },
    RenameGroup {
        chat_id: Uuid,
        title: String,
    },
    AddMember {
        chat_id: Uuid,
        user_id: Uuid,
    },
    KickMember {
        chat_id: Uuid,
        user_id: Uuid,
    },
    LeaveChat {
        chat_id: Uuid,
    },
    MarkRead {
        chat_id: Uuid,
        last_read_seq: i64,
    },
    SetMute {
        chat_id: Uuid,
        muted_until: Option<DateTime<Utc>>,
    },
    SetWindowFocused(bool),

    // Messages, search & attachments
    LoadOlderMessages {
        chat_id: Uuid,
    },
    LoadNewerMessages {
        chat_id: Uuid,
    },
    SendMessage {
        chat_id: Uuid,
        body: String,
        reply_to_id: Option<Uuid>,
        attachment_ids: Vec<Uuid>,
    },
    SendTyping {
        chat_id: Uuid,
    },
    RetryOutbox {
        client_msg_id: Uuid,
    },
    EditMessage {
        chat_id: Uuid,
        message_id: Uuid,
        body: String,
    },
    DeleteMessage {
        chat_id: Uuid,
        message_id: Uuid,
    },
    ToggleReaction {
        chat_id: Uuid,
        message_id: Uuid,
        emoji: String,
    },
    SearchMessages {
        chat_id: Uuid,
        query: String,
    },
    JumpAroundSeq {
        chat_id: Uuid,
        seq: i64,
    },
    JumpToLatest {
        chat_id: Uuid,
    },
    ClearAroundSeq,
    UploadAttachment {
        chat_id: Uuid,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
        mode: AttachmentUploadMode,
    },
    RemovePendingUpload {
        attachment_id: Uuid,
    },
    DownloadAttachment {
        attachment_id: Uuid,
        save_path: Option<String>,
    },
    RequestImagePreview {
        attachment_id: Uuid,
        user_initiated: bool,
    },
    RequestImageOriginal {
        attachment_id: Uuid,
    },
    CancelImagePreview {
        attachment_id: Uuid,
    },
    RequestLinkPreviews {
        urls: Vec<String>,
    },

    // GIF & sticker picker (Klipy proxy, categories, favorites, previews & sending)
    LoadGifTrending,
    SearchGifs {
        query: String,
    },
    LoadMoreGifs,
    LoadGifCategories,
    LoadGifFavorites,
    ToggleFavoriteGif {
        gif_key: String,
        title: String,
        attachment_id: Option<Uuid>,
        gif_url: String,
        preview_url: String,
        width: u32,
        height: u32,
    },
    RequestGifPreview {
        key: String,
        url: Option<String>,
        attachment_id: Option<Uuid>,
    },
    PromoteGifPreviewAnimation {
        key: String,
    },
    SendGif {
        chat_id: Uuid,
        gif_url: Option<String>,
        attachment_id: Option<Uuid>,
        title: Option<String>,
        gif_key: Option<String>,
        reply_to_id: Option<Uuid>,
    },
    LoadStickerTrending,
    SearchStickers {
        query: String,
    },
    LoadMoreStickers,
    SendSticker {
        chat_id: Uuid,
        sticker_url: String,
        title: String,
        reply_to_id: Option<Uuid>,
    },

    // User avatars
    RequestUserAvatar {
        user_id: Uuid,
        avatar_hash: String,
    },
    UploadMyAvatar {
        bytes: Vec<u8>,
        filename: String,
    },
    DeleteMyAvatar,

    // Calls, voice/video controls & devices
    StartCall {
        chat_id: Uuid,
        with_video: bool,
    },
    AcceptCall {
        call_id: Uuid,
        with_video: bool,
    },
    DeclineCall {
        call_id: Uuid,
    },
    JoinCall {
        call_id: Uuid,
        with_video: bool,
    },
    LeaveCall,
    SetMuted(bool),
    SetDeafened(bool),
    SetCameraEnabled(bool),
    SetVoiceMode(VoiceMode),
    SetVadThreshold(f32),
    SetPttActive(bool),
    SetMicGain(f32),
    SetMasterOutputVolume(f32),
    SetPeerVolume {
        user_id: Uuid,
        gain: f32,
    },
    AdminSetRemoteMic {
        call_id: Uuid,
        target_user_id: Uuid,
        vad_threshold_db: Option<f32>,
        mic_gain: Option<f32>,
    },
    RefreshDevices,
    SelectDevices {
        audio_in: Option<DeviceId>,
        audio_out: Option<DeviceId>,
        camera: Option<DeviceId>,
    },
    SetMicTest(bool),
    SetCameraPreview(bool),

    // Screen sharing & global hotkeys
    RefreshScreenSources,
    StartScreenShare(ScreenShareConfig),
    UpdateScreenShare {
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
        audio_mode: ScreenAudioMode,
    },
    StopScreenShare,
    DismissScreenAudioWarning,
    SetScreenShareVolume {
        user_id: Uuid,
        gain: f32,
    },
    ForcePttRelease,
    UpdateGlobalHotkeyStatus(GlobalHotkeyBackendStatus),

    // Profile & client settings
    UpdateProfile {
        display_name: String,
    },
    UpdateClientSettings(Box<ClientSettingsView>),

    // Admin panel
    AdminLoadOverview,
    AdminLoadTelemetry {
        hours: u32,
    },
    AdminUpdateSettings(UpdateAdminSettingsRequest),
    AdminCreateInvite(CreateInviteRequest),
    AdminRevokeInvite {
        invite_id: Uuid,
    },
    AdminRotateStaticInvite,
    AdminSetUserRole {
        user_id: Uuid,
        is_admin: bool,
    },
    AdminSetUserDisabled {
        user_id: Uuid,
        disabled: bool,
    },
    AdminRevokeUserSessions {
        user_id: Uuid,
    },
    AdminDeleteUser {
        user_id: Uuid,
    },

    // Auto-update
    StartUpdateDownload,
    CancelUpdateDownload,
    RetryUpdate,
    DismissUpdate,

    // Diagnostics
    SendDiagnosticLog {
        summary: Option<String>,
        log_excerpt: Option<String>,
    },

    // Mobile / lifecycle & cache management
    SetAppForeground(bool),
    NetworkChanged {
        force_reconnect: bool,
        transport: NetworkTransportClass,
    },
    SetNetworkModePreference(NetworkModePreference),
    SetScreenShareAudioOverride(bool),
    SetHwH264Disabled(bool),
    UploadAttachmentFromPath {
        chat_id: Uuid,
        path: PathBuf,
        filename: String,
        mime_type: String,
        mode: AttachmentUploadMode,
        delete_source: bool,
    },
    TrimMemory {
        level: MemoryTrimLevel,
        pinned_image_ids: HashSet<Uuid>,
        pinned_avatar_ids: HashSet<Uuid>,
    },
    ClearMediaCache,
}
