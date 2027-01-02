//! Dedicated background runtime facade (`CoreRuntime`) bridging `rudis-ui` and `rudis-core`.
//!
//! Runs a lightweight single-threaded Tokio worker on a dedicated OS thread with zero idle
//! background ticks (`0%` idle CPU) and wakes the UI via [`UiWaker::wake`] strictly when
//! state changes or a media event / video frame arrives.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use rudis_proto::{
    AddChatMemberRequest, AppVersion, AttachmentDto, AuthResponse, AuthTokensDto,
    CALL_TELEMETRY_MAX_RTT_MS, ChatDto, ClientWsFrame, CreateDmRequest, CreateGroupRequest,
    DependencyStatus, DiagnosticReportKind, DiagnosticReportRequest, EditMessageRequest,
    EffectiveNetworkMode, GuestLoginRequest, LinkPreviewDto, LoginRequest,
    MAX_ATTACHMENT_BYTES_SETTING, MIC_GAIN_MAX, MIC_GAIN_MIN, MarkReadRequest, MessageDto,
    MessagesPageResponse, MessagesQuery, MuteChatRequest, RegisterRequest, SearchMessagesQuery,
    ServerWsFrame, TelemetryBatchRequest, TelemetryEventKind, UpdateAdminUserRequest,
    UpdateChatRequest, UpdateProfileRequest, UpdateRemoteAudioRequest, UpdateRemoteAudioResponse,
    UpgradeGuestRequest, VAD_THRESHOLD_MAX_DB, VAD_THRESHOLD_MIN_DB, mic_gain_to_permille,
    vad_db_to_tenths,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[path = "runtime_lowbw.rs"]
mod runtime_lowbw;
#[path = "runtime_picker.rs"]
mod runtime_picker;
#[path = "runtime_update.rs"]
mod runtime_update;

pub use self::runtime_lowbw::IMAGE_PREVIEW_RETRY_DELAYS;

use crate::call_fsm::{
    CallFsm, CallFsmConfig, DEFAULT_PEER_VOLUME, clamp_peer_volume, is_media_worker_crash_reason,
    sanitize_audio_gain, sanitize_vad_threshold,
};
use crate::diagnostics::{
    DEFAULT_DIAGNOSTIC_LOG_BYTES, DEFAULT_DIAGNOSTIC_LOG_LINES, PENDING_CRASH_DIR,
    build_pending_crash_marker, decode_pending_crash_marker, detect_os_version,
    encode_pending_crash_marker, is_pending_crash_path, normalize_diagnostic_server_url,
    pending_crash_storage_path, pending_crash_to_report_request, read_tail_sanitized_log,
    sanitize_diagnostic_summary, sanitize_diagnostic_text, set_active_diagnostic_context,
    set_os_version_override, truncate_utf8_tail,
};
use crate::http_client::{HttpClient, HttpError, ResumableDownloadSpec, SessionTokens};
use crate::network_mode::NetworkModeController;
use crate::outbox::DiskOutbox;
use crate::store::{
    AppState, AttachmentCache, MAX_AVATAR_IMAGE_BYTES, MAX_DECODED_IMAGE_BYTES,
    MAX_GIF_ANIMATED_BYTES, MAX_GIF_COMPACT_BYTES, SECRET_STORE_CORRUPTED_WARNING,
    SESSION_SECRET_KEY, StoredSession,
};
use crate::survival_arbiter::SurvivalVideoArbiter;
use crate::telemetry::{
    DEFAULT_TELEMETRY_RETRY_BASE_DELAY, MAX_TELEMETRY_BATCH_SIZE, PipelineTelemetryTracker,
    ScreenShareTelemetryTracker, TELEMETRY_FLUSH_INTERVAL, TelemetryCollector,
    classify_screen_share_stop_reason, normalize_rtc_error_code, normalize_ws_error_code,
    screen_audio_fallback_code, screen_share_failed_code,
};
use crate::traits::{
    AudioAppSourceInfo, FrameSink, GlobalHotkeyBackendStatus, GlobalHotkeysConfig, HotkeyBinding,
    HotkeyKey, MediaDevice, MediaEngine, MediaEvent, ModifierSet, NoopUpdateInstaller,
    NotificationSink, PartFileStorage, ScreenSourceInfo, SecretStore, SecretStoreError,
    StateStorage, StorageError, UiWaker, UpdateInstaller, VoiceMode, parse_legacy_ptt_key,
};
use crate::ui_contract::{
    AppStateSnapshot, AttachmentLoadState, AuthPhase, ClientSettingsView, ConnectionQuality,
    CoreCommand, DiagnosticReportStatus, WsConnectionState,
};
use crate::ws_sync::{BackoffPolicy, WsSyncClient, WsSyncEvent, WsSyncHandle};

use self::runtime_lowbw::{
    ActiveResumableUploadsState, ImagePreviewOutcome, ImagePreviewRetryEntry, NetworkProbeOutcome,
    RESUMABLE_UPLOAD_ABORT_TIMEOUT,
};
use self::runtime_picker::{PickerWorkerState, SendGifParams, ToggleFavoriteGifParams};
use self::runtime_update::{PreLoginCheckResult, RingtoneMutedNotificationSink, UpdateWorkerState};

const SETTINGS_STORAGE_PATH: &str = "settings.json";
const DEFAULT_DEVICE_LABEL: &str = "Rudis Desktop";
const MAX_RECENT_EMOJIS: usize = 24;
const MAX_RECENT_EMOJI_BYTES: usize = 32;
const PEER_TELEMETRY_SEND_INTERVAL: Duration = Duration::from_secs(2);
const MAX_TRACKED_LINK_PREVIEW_URLS: usize = 512;
const LINK_PREVIEW_BATCH_SIZE: usize = 5;
const MIN_CALL_PANEL_HEIGHT_DP: f32 = 80.0;
const MAX_CALL_PANEL_HEIGHT_DP: f32 = 2000.0;

#[derive(Debug)]
struct SharedRenderTelemetry {
    video_render_ms_bits: AtomicU32,
}

impl Default for SharedRenderTelemetry {
    fn default() -> Self {
        Self {
            video_render_ms_bits: AtomicU32::new(f32::NAN.to_bits()),
        }
    }
}

impl SharedRenderTelemetry {
    fn store(&self, ms: f32) {
        let bits = if ms.is_finite() && ms >= 0.0 {
            ms.to_bits()
        } else {
            f32::NAN.to_bits()
        };
        self.video_render_ms_bits.store(bits, Ordering::Relaxed);
    }

    fn load(&self) -> Option<f32> {
        let value = f32::from_bits(self.video_render_ms_bits.load(Ordering::Relaxed));
        (value.is_finite() && value >= 0.0).then_some(value)
    }

    fn clear(&self) {
        self.video_render_ms_bits
            .store(f32::NAN.to_bits(), Ordering::Relaxed);
    }
}

struct RemoteAudioControlResult {
    session_epoch: u64,
    call_id: Uuid,
    target_user_id: Uuid,
    seq: u64,
    result: Result<UpdateRemoteAudioResponse, HttpError>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PendingRemoteAudioUpdate {
    seq: u64,
    vad_threshold_db: Option<f32>,
    mic_gain: Option<f32>,
}

impl PendingRemoteAudioUpdate {
    fn merge(&mut self, seq: u64, vad_threshold_db: Option<f32>, mic_gain: Option<f32>) {
        self.seq = seq;
        if let Some(vad) = vad_threshold_db {
            self.vad_threshold_db = Some(vad);
        }
        if let Some(gain) = mic_gain {
            self.mic_gain = Some(gain);
        }
    }

    fn into_request(self) -> UpdateRemoteAudioRequest {
        UpdateRemoteAudioRequest {
            vad_threshold_db: self.vad_threshold_db,
            mic_gain: self.mic_gain,
        }
    }
}

#[derive(Debug, Default)]
struct RemoteAudioSlot {
    in_flight_seq: Option<u64>,
    latest_seq: u64,
    pending: Option<PendingRemoteAudioUpdate>,
}

#[derive(Debug, PartialEq)]
struct RemoteAudioDispatch {
    seq: u64,
    req: UpdateRemoteAudioRequest,
}

#[derive(Debug, PartialEq)]
struct RemoteAudioCompletion {
    apply_result: bool,
    next: Option<RemoteAudioDispatch>,
}

#[derive(Debug, Default)]
struct RemoteAudioControlQueue {
    slots: HashMap<(Uuid, Uuid), RemoteAudioSlot>,
}

impl RemoteAudioControlQueue {
    fn enqueue(
        &mut self,
        call_id: Uuid,
        target_user_id: Uuid,
        vad_threshold_db: Option<f32>,
        mic_gain: Option<f32>,
    ) -> Option<RemoteAudioDispatch> {
        let slot = self.slots.entry((call_id, target_user_id)).or_default();
        slot.latest_seq = slot.latest_seq.saturating_add(1);
        let seq = slot.latest_seq;
        if slot.in_flight_seq.is_some() {
            match slot.pending.as_mut() {
                Some(pending) => pending.merge(seq, vad_threshold_db, mic_gain),
                None => {
                    slot.pending = Some(PendingRemoteAudioUpdate {
                        seq,
                        vad_threshold_db,
                        mic_gain,
                    });
                }
            }
            return None;
        }
        slot.in_flight_seq = Some(seq);
        Some(RemoteAudioDispatch {
            seq,
            req: UpdateRemoteAudioRequest {
                vad_threshold_db,
                mic_gain,
            },
        })
    }

    fn complete(&mut self, call_id: Uuid, target_user_id: Uuid, seq: u64) -> RemoteAudioCompletion {
        let Some(slot) = self.slots.get_mut(&(call_id, target_user_id)) else {
            return RemoteAudioCompletion {
                apply_result: false,
                next: None,
            };
        };
        if slot.in_flight_seq != Some(seq) {
            return RemoteAudioCompletion {
                apply_result: false,
                next: None,
            };
        }
        slot.in_flight_seq = None;
        let apply_result = seq == slot.latest_seq && slot.pending.is_none();
        let next = slot.pending.take().map(|pending| {
            slot.in_flight_seq = Some(pending.seq);
            RemoteAudioDispatch {
                seq: pending.seq,
                req: pending.into_request(),
            }
        });
        RemoteAudioCompletion { apply_result, next }
    }

    fn clear_slot(&mut self, call_id: Uuid, target_user_id: Uuid) {
        self.slots.remove(&(call_id, target_user_id));
    }

    fn clear(&mut self) {
        self.slots.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerTelemetryTrigger {
    None,
    Throttled,
    Immediate,
}

/// Configuration for [`CoreRuntime`].
#[derive(Clone, Debug)]
pub struct CoreRuntimeConfig {
    pub call_fsm: CallFsmConfig,
    pub ws_backoff: BackoffPolicy,
    pub device_label: String,
    pub default_server_url: Option<String>,
    pub current_version: AppVersion,
    pub target_platform: String,
    pub update_installer: Arc<dyn UpdateInstaller>,
    pub os_version: Option<String>,
    pub decoded_image_cache_bytes: usize,
    pub gif_compact_cache_bytes: usize,
    pub gif_animated_cache_bytes: usize,
    pub avatar_image_cache_bytes: usize,
    pub max_decoded_image_dim: Option<u32>,
    pub part_storage: Arc<dyn crate::traits::PartFileStorage>,
    pub image_preview_retry_delays: [Duration; 3],
}

impl Default for CoreRuntimeConfig {
    fn default() -> Self {
        Self {
            call_fsm: CallFsmConfig::default(),
            ws_backoff: BackoffPolicy::default(),
            device_label: DEFAULT_DEVICE_LABEL.to_string(),
            default_server_url: None,
            current_version: crate::current_app_version(),
            target_platform: crate::current_target_platform(),
            update_installer: Arc::new(NoopUpdateInstaller),
            os_version: None,
            decoded_image_cache_bytes: MAX_DECODED_IMAGE_BYTES,
            gif_compact_cache_bytes: MAX_GIF_COMPACT_BYTES,
            gif_animated_cache_bytes: MAX_GIF_ANIMATED_BYTES,
            avatar_image_cache_bytes: MAX_AVATAR_IMAGE_BYTES,
            max_decoded_image_dim: None,
            part_storage: Arc::new(crate::traits::MemoryPartFileStorage::new()),
            image_preview_retry_delays: IMAGE_PREVIEW_RETRY_DELAYS,
        }
    }
}

impl CoreRuntimeConfig {
    /// Builds the desktop production configuration with [`crate::DEFAULT_SERVER_URL`]
    /// and a platform [`UpdateInstaller`].
    #[must_use]
    pub fn for_desktop(installer: Arc<dyn UpdateInstaller>) -> Self {
        Self {
            default_server_url: Some(crate::DEFAULT_SERVER_URL.to_owned()),
            current_version: crate::current_app_version(),
            target_platform: crate::current_target_platform(),
            update_installer: installer,
            ..Self::default()
        }
    }

    /// Builds the Android mobile configuration with bounded RAM caches, image downscaling,
    /// `android-aarch64` target platform, and [`NoopUpdateInstaller`].
    #[must_use]
    pub fn for_android(
        device_label: String,
        default_server_url: Option<String>,
        os_version: String,
    ) -> Self {
        Self {
            device_label,
            default_server_url,
            current_version: crate::current_app_version(),
            target_platform: "android-aarch64".to_owned(),
            update_installer: Arc::new(NoopUpdateInstaller),
            os_version: Some(os_version),
            decoded_image_cache_bytes: 16 * 1024 * 1024,
            gif_compact_cache_bytes: 16 * 1024 * 1024,
            gif_animated_cache_bytes: 16 * 1024 * 1024,
            avatar_image_cache_bytes: 8 * 1024 * 1024,
            max_decoded_image_dim: Some(1600),
            ..Self::default()
        }
    }

    /// Overrides the streaming [`crate::traits::PartFileStorage`] backend used for
    /// resumable downloads and uploads.
    #[must_use]
    pub fn with_part_storage(mut self, storage: Arc<dyn crate::traits::PartFileStorage>) -> Self {
        self.part_storage = storage;
        self
    }
}

/// Facade owning the background `rudis-core` Tokio worker and non-blocking UI channels.
pub struct CoreRuntime {
    cmd_tx: mpsc::UnboundedSender<CoreCommand>,
    snapshot_rx: watch::Receiver<Arc<AppStateSnapshot>>,
    shutdown_tx: watch::Sender<bool>,
    media: Arc<dyn MediaEngine>,
    waker: Arc<dyn UiWaker>,
    render_telemetry: Arc<SharedRenderTelemetry>,
    client_log_path: Arc<Mutex<Option<String>>>,
    telemetry_retry_base_delay: Arc<Mutex<Duration>>,
    effective_network_mode: Arc<Mutex<EffectiveNetworkMode>>,
    meta_notify_tx: mpsc::UnboundedSender<()>,
    worker_thread: Option<thread::JoinHandle<()>>,
}

impl CoreRuntime {
    /// Spawns a new [`CoreRuntime`] with default Stage 1 configuration.
    pub fn new(
        storage: Arc<dyn StateStorage>,
        secret_store: Arc<dyn SecretStore>,
        media: Arc<dyn MediaEngine>,
        notifications: Arc<dyn NotificationSink>,
        waker: Arc<dyn UiWaker>,
    ) -> Result<Self, String> {
        Self::with_config(
            storage,
            secret_store,
            media,
            notifications,
            waker,
            CoreRuntimeConfig::default(),
        )
    }

    /// Spawns a new [`CoreRuntime`] with custom configuration (useful for tests).
    pub fn with_config(
        storage: Arc<dyn StateStorage>,
        secret_store: Arc<dyn SecretStore>,
        media: Arc<dyn MediaEngine>,
        notifications: Arc<dyn NotificationSink>,
        waker: Arc<dyn UiWaker>,
        config: CoreRuntimeConfig,
    ) -> Result<Self, String> {
        if let Some(os_version) = config.os_version.as_ref() {
            set_os_version_override(os_version.clone());
        }
        let mut initial_state = AppState::new();
        initial_state.configure_cache_limits(
            config.decoded_image_cache_bytes,
            config.gif_compact_cache_bytes,
            config.gif_animated_cache_bytes,
            config.avatar_image_cache_bytes,
        );
        if let Ok(Some(raw)) = storage.read_file(SETTINGS_STORAGE_PATH)
            && let Ok(settings) = serde_json::from_slice::<ClientSettingsView>(&raw)
        {
            initial_state.settings = settings;
        }
        sanitize_settings(&mut initial_state.settings);
        let _ = media.set_input_gain(initial_state.settings.mic_gain);
        let _ = media.set_master_output_volume(initial_state.settings.master_output_volume);
        let _ = media.set_voice_mode(initial_state.settings.voice_mode);
        let _ = media.set_ai_noise_suppression(initial_state.settings.ai_noise_suppression);
        let startup_stored_session = AppState::load_stored_session_result(secret_store.as_ref());
        match &startup_stored_session {
            Ok(Some(_)) => {
                initial_state.restoring_session = true;
            }
            Ok(None) => {
                if let Some(default_url) = config.default_server_url.as_ref() {
                    initial_state.server_url = default_url.clone();
                }
            }
            Err(SecretStoreError::Corrupted(_)) => {
                initial_state.secret_store_warning =
                    Some(SECRET_STORE_CORRUPTED_WARNING.to_string());
                if let Some(default_url) = config.default_server_url.as_ref() {
                    initial_state.server_url = default_url.clone();
                }
            }
            Err(SecretStoreError::Unavailable(_) | SecretStoreError::Io(_)) => {
                if let Some(default_url) = config.default_server_url.as_ref() {
                    initial_state.server_url = default_url.clone();
                }
            }
        }
        let initial_snapshot = Arc::new(initial_state.snapshot());

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (meta_notify_tx, meta_notify_rx) = mpsc::unbounded_channel();
        let render_telemetry = Arc::new(SharedRenderTelemetry::default());
        let client_log_path = Arc::new(Mutex::new(None));
        let telemetry_retry_base_delay = Arc::new(Mutex::new(DEFAULT_TELEMETRY_RETRY_BASE_DELAY));
        let effective_network_mode = Arc::new(Mutex::new(EffectiveNetworkMode::Normal));

        let worker_media = Arc::clone(&media);
        let worker_waker = Arc::clone(&waker);
        let worker_render_telemetry = Arc::clone(&render_telemetry);
        let worker_client_log_path = Arc::clone(&client_log_path);
        let worker_telemetry_retry_base_delay = Arc::clone(&telemetry_retry_base_delay);
        let worker_effective_network_mode = Arc::clone(&effective_network_mode);

        let handle = thread::Builder::new()
            .name("rudis-core".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    tracing::error!("failed to build rudis-core tokio runtime");
                    return;
                };
                rt.block_on(async move {
                    let mut worker = CoreWorker::new(
                        initial_state,
                        WorkerDeps {
                            storage,
                            secret_store,
                            media: worker_media,
                            notifications,
                            waker: worker_waker,
                            snapshot_tx,
                            cmd_rx,
                            render_telemetry: worker_render_telemetry,
                            client_log_path: worker_client_log_path,
                            telemetry_retry_base_delay: worker_telemetry_retry_base_delay,
                            effective_network_mode: worker_effective_network_mode,
                            meta_notify_rx,
                            startup_stored_session,
                        },
                        config,
                    );
                    worker.run(shutdown_rx).await;
                });
            })
            .map_err(|err| format!("failed to spawn rudis-core thread: {err}"))?;

        Ok(Self {
            cmd_tx,
            snapshot_rx,
            shutdown_tx,
            media,
            waker,
            render_telemetry,
            client_log_path,
            telemetry_retry_base_delay,
            effective_network_mode,
            meta_notify_tx,
            worker_thread: Some(handle),
        })
    }

    /// Enqueues a [`CoreCommand`] onto the background worker without blocking the UI thread.
    pub fn send_command(&self, command: CoreCommand) -> bool {
        self.cmd_tx.send(command).is_ok()
    }

    /// Records the client diagnostic log file path surfaced in [`AppStateSnapshot::client_log_path`].
    pub fn set_client_log_path(&self, path: Option<String>) {
        *self
            .client_log_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = path;
        let _ = self.meta_notify_tx.send(());
    }

    /// Overrides the base exponential retry backoff delay for failed telemetry batches.
    pub fn set_telemetry_retry_base_delay(&self, delay: Duration) {
        *self
            .telemetry_retry_base_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = delay;
        let _ = self.meta_notify_tx.send(());
    }

    /// Updates the runtime's effective network mode (`Normal` vs `Survival`).
    pub fn set_effective_network_mode(&self, mode: EffectiveNetworkMode) {
        *self
            .effective_network_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mode;
        let _ = self.meta_notify_tx.send(());
    }

    /// Records the latest UI video frame render duration (ms) without blocking the UI thread.
    pub fn record_video_render_ms(&self, ms: f32) {
        self.render_telemetry.store(ms);
    }

    /// Returns a clone of the latest published [`AppStateSnapshot`] without blocking.
    #[must_use]
    pub fn snapshot(&self) -> AppStateSnapshot {
        let mut snap = (**self.snapshot_rx.borrow()).clone();
        if let Some(render_ms) = self.render_telemetry.load() {
            snap.call_pipeline_telemetry.video_render_ms = Some(render_ms);
        }
        snap.client_log_path = self
            .client_log_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        snap
    }

    /// Returns a watch receiver for observing snapshot updates asynchronously without deep clones.
    #[must_use]
    pub fn subscribe_snapshots(&self) -> watch::Receiver<Arc<AppStateSnapshot>> {
        self.snapshot_rx.clone()
    }

    /// Returns the latest shared [`AppStateSnapshot`] only when its revision differs from
    /// `*last_rev`, updating `*last_rev` without deep-cloning the snapshot.
    #[must_use]
    pub fn snapshot_if_changed(&self, last_rev: &mut u64) -> Option<Arc<AppStateSnapshot>> {
        let current = self.snapshot_rx.borrow();
        if current.revision == *last_rev {
            return None;
        }
        *last_rev = current.revision;
        Some(Arc::clone(&current))
    }

    /// Non-blocking pull of latest video frames on the UI thread.
    pub fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
        self.media.poll_video_frames(sink);
    }

    /// Notifies the UI event loop that a new video frame is available for rendering.
    pub fn notify_video_frame(&self) {
        self.waker.wake();
    }
}

impl Drop for CoreRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.worker_thread.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Background worker
// ---------------------------------------------------------------------------

struct WorkerDeps {
    storage: Arc<dyn StateStorage>,
    secret_store: Arc<dyn SecretStore>,
    media: Arc<dyn MediaEngine>,
    notifications: Arc<dyn NotificationSink>,
    waker: Arc<dyn UiWaker>,
    snapshot_tx: watch::Sender<Arc<AppStateSnapshot>>,
    cmd_rx: mpsc::UnboundedReceiver<CoreCommand>,
    render_telemetry: Arc<SharedRenderTelemetry>,
    client_log_path: Arc<Mutex<Option<String>>>,
    telemetry_retry_base_delay: Arc<Mutex<Duration>>,
    effective_network_mode: Arc<Mutex<EffectiveNetworkMode>>,
    meta_notify_rx: mpsc::UnboundedReceiver<()>,
    startup_stored_session: Result<Option<StoredSession>, SecretStoreError>,
}

type LinkPreviewFetchMsg = (u64, Vec<String>, Result<Vec<LinkPreviewDto>, ()>);

struct TelemetryFlushOutcome {
    session_epoch: u64,
    generation: u64,
    batch_len: usize,
    result: Result<(), (String, bool)>,
}

const MAX_CONCURRENT_IMAGE_PREVIEWS: usize = 6;

struct TokenRefreshOutcome {
    session_epoch: u64,
    tokens: SessionTokens,
}

struct AttachmentUploadOutcome {
    session_epoch: u64,
    task_id: u64,
    result: Result<AttachmentDto, HttpError>,
}

struct DiagnosticReportOutcome {
    session_epoch: u64,
    result: Result<i64, String>,
}

struct OutboxDrainResult {
    session_epoch: u64,
    chat_id: Uuid,
    client_msg_id: Uuid,
    attachment_ids: Vec<Uuid>,
    elapsed_ms: u32,
    result: Result<MessageDto, HttpError>,
}

struct DownloadedAttachment {
    local_path: Option<String>,
}

enum AttachmentOpOutcome {
    UploadFromPath {
        session_epoch: u64,
        task_id: u64,
        result: Result<AttachmentDto, HttpError>,
    },
    DownloadProgress {
        session_epoch: u64,
        attachment_id: Uuid,
        progress_pct: u8,
    },
    Download {
        session_epoch: u64,
        task_id: u64,
        attachment_id: Uuid,
        result: Result<DownloadedAttachment, String>,
        cache_total_bytes: Option<u64>,
    },
    MediaCacheBytes {
        session_epoch: u64,
        bytes: u64,
    },
    MediaCacheCleared {
        session_epoch: u64,
        result: Result<(), String>,
    },
}

const LOGOUT_NETWORK_BUDGET: Duration = Duration::from_secs(3);

struct CoreWorker {
    state: AppState,
    call_fsm: CallFsm,
    config: CoreRuntimeConfig,
    storage: Arc<dyn StateStorage>,
    secret_store: Arc<dyn SecretStore>,
    media: Arc<dyn MediaEngine>,
    notifications: Arc<dyn NotificationSink>,
    muted_notifications: RingtoneMutedNotificationSink,
    waker: Arc<dyn UiWaker>,
    snapshot_tx: watch::Sender<Arc<AppStateSnapshot>>,
    cmd_rx: mpsc::UnboundedReceiver<CoreCommand>,
    startup_stored_session: Option<Result<Option<StoredSession>, SecretStoreError>>,
    deferred_cmds: VecDeque<CoreCommand>,
    http: Option<HttpClient>,
    ws_handle: Option<WsSyncHandle>,
    ws_rx: Option<mpsc::UnboundedReceiver<WsSyncEvent>>,
    token_refresh_tx: mpsc::UnboundedSender<TokenRefreshOutcome>,
    token_refresh_rx: mpsc::UnboundedReceiver<TokenRefreshOutcome>,
    session_gen: u64,
    requested_link_preview_urls: HashSet<String>,
    link_preview_tx: mpsc::UnboundedSender<LinkPreviewFetchMsg>,
    link_preview_rx: mpsc::UnboundedReceiver<LinkPreviewFetchMsg>,
    audio_inputs: Vec<MediaDevice>,
    audio_outputs: Vec<MediaDevice>,
    cameras: Vec<MediaDevice>,
    screen_sources: Vec<ScreenSourceInfo>,
    screen_audio_sources: Vec<AudioAppSourceInfo>,
    global_hotkey_status: GlobalHotkeyBackendStatus,
    pending_audio_input_rollback: Option<Option<String>>,
    pending_audio_output_rollback: Option<Option<String>>,
    devices_dirty: bool,
    window_focused: bool,
    app_in_background: bool,
    last_published_revision: u64,
    last_unread_badge: Option<u32>,
    last_typing_sent: HashMap<Uuid, Instant>,
    update: UpdateWorkerState,
    picker: PickerWorkerState,
    session_epoch: u64,
    session_epoch_tx: watch::Sender<u64>,
    session_cancel: Arc<AtomicBool>,
    active_telemetry_scope: Option<(String, Uuid)>,
    telemetry: TelemetryCollector,
    telemetry_flush_deadline: Option<tokio::time::Instant>,
    telemetry_flush_tx: mpsc::UnboundedSender<TelemetryFlushOutcome>,
    telemetry_flush_rx: mpsc::UnboundedReceiver<TelemetryFlushOutcome>,
    telemetry_retry_base_delay: Arc<Mutex<Duration>>,
    in_flight_crash_markers: Arc<Mutex<HashSet<String>>>,
    diag_report_tx: mpsc::UnboundedSender<DiagnosticReportOutcome>,
    diag_report_rx: mpsc::UnboundedReceiver<DiagnosticReportOutcome>,
    render_telemetry: Arc<SharedRenderTelemetry>,
    client_log_path: Arc<Mutex<Option<String>>>,
    meta_notify_rx: mpsc::UnboundedReceiver<()>,
    pipeline_tracker: PipelineTelemetryTracker,
    screen_telemetry: ScreenShareTelemetryTracker,
    last_peer_telemetry_sent: Option<Instant>,
    peer_telemetry_dirty: bool,
    peer_telemetry_retry_deadline: Option<tokio::time::Instant>,
    remote_audio_queue: RemoteAudioControlQueue,
    remote_audio_tx: mpsc::UnboundedSender<RemoteAudioControlResult>,
    remote_audio_rx: mpsc::UnboundedReceiver<RemoteAudioControlResult>,
    effective_network_mode: EffectiveNetworkMode,
    shared_effective_network_mode: Arc<Mutex<EffectiveNetworkMode>>,
    network_mode: NetworkModeController,
    survival_arbiter: SurvivalVideoArbiter,
    network_probe_tx: mpsc::UnboundedSender<NetworkProbeOutcome>,
    network_probe_rx: mpsc::UnboundedReceiver<NetworkProbeOutcome>,
    network_probe_cancel: CancellationToken,
    network_probe_gen: u64,
    disk_outbox: Option<DiskOutbox>,
    outbox_drain_tx: mpsc::UnboundedSender<OutboxDrainResult>,
    outbox_drain_rx: mpsc::UnboundedReceiver<OutboxDrainResult>,
    attachment_op_tx: mpsc::UnboundedSender<AttachmentOpOutcome>,
    attachment_op_rx: mpsc::UnboundedReceiver<AttachmentOpOutcome>,
    chat_generation: u64,
    active_chat_cancel: CancellationToken,
    image_preview_sem: Arc<tokio::sync::Semaphore>,
    in_flight_image_previews: HashSet<Uuid>,
    in_flight_image_originals: HashSet<Uuid>,
    next_image_preview_request_id: u64,
    in_flight_image_preview_tasks: HashMap<Uuid, (u64, tokio::task::AbortHandle)>,
    in_flight_image_original_tasks: HashMap<Uuid, (u64, tokio::task::AbortHandle)>,
    image_preview_retries: HashMap<Uuid, ImagePreviewRetryEntry>,
    image_preview_attempts: HashMap<Uuid, u8>,
    transient_failed_image_previews: HashSet<Uuid>,
    transient_failed_image_originals: HashSet<Uuid>,
    image_preview_tx: mpsc::UnboundedSender<ImagePreviewOutcome>,
    image_preview_rx: mpsc::UnboundedReceiver<ImagePreviewOutcome>,
    attachment_upload_tx: mpsc::UnboundedSender<AttachmentUploadOutcome>,
    attachment_upload_rx: mpsc::UnboundedReceiver<AttachmentUploadOutcome>,
    next_attachment_task_id: u64,
    in_flight_download_tasks: HashMap<u64, tokio::task::AbortHandle>,
    in_flight_upload_tasks: HashMap<u64, tokio::task::AbortHandle>,
    active_resumable_uploads: Arc<std::sync::Mutex<ActiveResumableUploadsState>>,
    in_flight_attachments: HashSet<Uuid>,
}

impl CoreWorker {
    fn new(state: AppState, deps: WorkerDeps, config: CoreRuntimeConfig) -> Self {
        if let Some(os_version) = config.os_version.as_ref() {
            set_os_version_override(os_version.clone());
        }
        let (token_refresh_tx, token_refresh_rx) = mpsc::unbounded_channel();
        let (link_preview_tx, link_preview_rx) = mpsc::unbounded_channel();
        let (remote_audio_tx, remote_audio_rx) = mpsc::unbounded_channel();
        let (outbox_drain_tx, outbox_drain_rx) = mpsc::unbounded_channel();
        let (attachment_op_tx, attachment_op_rx) = mpsc::unbounded_channel();
        let (telemetry_flush_tx, telemetry_flush_rx) = mpsc::unbounded_channel();
        let (diag_report_tx, diag_report_rx) = mpsc::unbounded_channel();
        let (session_epoch_tx, _session_epoch_rx) = watch::channel(0u64);
        let (image_preview_tx, image_preview_rx) = mpsc::unbounded_channel();
        let (attachment_upload_tx, attachment_upload_rx) = mpsc::unbounded_channel();
        let (network_probe_tx, network_probe_rx) = mpsc::unbounded_channel();
        let last_published_revision = state.revision;
        let mut telemetry = TelemetryCollector::new(state.settings.telemetry_enabled);
        let retry_base_delay = *deps
            .telemetry_retry_base_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let network_mode = NetworkModeController::new(
            state.settings.network_mode_pref,
            rudis_proto::NetworkTransportClass::Unknown,
        );
        let initial_network_mode =
            if state.settings.network_mode_pref != rudis_proto::NetworkModePreference::Auto {
                network_mode.effective_mode()
            } else {
                *deps
                    .effective_network_mode
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            };
        let mut state = state;
        state.effective_network_mode = initial_network_mode;
        let _ = deps
            .media
            .set_hw_h264_disabled(state.settings.hw_h264_disabled);
        telemetry.set_retry_base_delay(retry_base_delay);
        let call_fsm = CallFsm::with_config(config.call_fsm);
        Self {
            state,
            call_fsm,
            config,
            storage: deps.storage,
            secret_store: deps.secret_store,
            media: deps.media,
            muted_notifications: RingtoneMutedNotificationSink(Arc::clone(&deps.notifications)),
            notifications: deps.notifications,
            waker: deps.waker,
            snapshot_tx: deps.snapshot_tx,
            cmd_rx: deps.cmd_rx,
            startup_stored_session: Some(deps.startup_stored_session),
            deferred_cmds: VecDeque::new(),
            http: None,
            ws_handle: None,
            ws_rx: None,
            token_refresh_tx,
            token_refresh_rx,
            session_gen: 0,
            requested_link_preview_urls: HashSet::new(),
            link_preview_tx,
            link_preview_rx,
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            cameras: Vec::new(),
            screen_sources: Vec::new(),
            screen_audio_sources: Vec::new(),
            global_hotkey_status: GlobalHotkeyBackendStatus::Unavailable,
            pending_audio_input_rollback: None,
            pending_audio_output_rollback: None,
            devices_dirty: false,
            window_focused: true,
            app_in_background: false,
            last_published_revision,
            last_unread_badge: None,
            last_typing_sent: HashMap::new(),
            update: UpdateWorkerState::new(),
            picker: PickerWorkerState::new(),
            session_epoch: 0,
            session_epoch_tx,
            session_cancel: Arc::new(AtomicBool::new(false)),
            active_telemetry_scope: None,
            telemetry,
            telemetry_flush_deadline: None,
            telemetry_flush_tx,
            telemetry_flush_rx,
            telemetry_retry_base_delay: deps.telemetry_retry_base_delay,
            in_flight_crash_markers: Arc::new(Mutex::new(HashSet::new())),
            diag_report_tx,
            diag_report_rx,
            render_telemetry: deps.render_telemetry,
            client_log_path: deps.client_log_path,
            meta_notify_rx: deps.meta_notify_rx,
            pipeline_tracker: PipelineTelemetryTracker::new(),
            screen_telemetry: ScreenShareTelemetryTracker::new(),
            last_peer_telemetry_sent: None,
            peer_telemetry_dirty: false,
            peer_telemetry_retry_deadline: None,
            remote_audio_queue: RemoteAudioControlQueue::default(),
            remote_audio_tx,
            remote_audio_rx,
            effective_network_mode: initial_network_mode,
            shared_effective_network_mode: deps.effective_network_mode,
            network_mode,
            survival_arbiter: SurvivalVideoArbiter::new(),
            network_probe_tx,
            network_probe_rx,
            network_probe_cancel: CancellationToken::new(),
            network_probe_gen: 0,
            disk_outbox: None,
            outbox_drain_tx,
            outbox_drain_rx,
            attachment_op_tx,
            attachment_op_rx,
            chat_generation: 0,
            active_chat_cancel: CancellationToken::new(),
            image_preview_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_IMAGE_PREVIEWS)),
            in_flight_image_previews: HashSet::new(),
            in_flight_image_originals: HashSet::new(),
            next_image_preview_request_id: 0,
            in_flight_image_preview_tasks: HashMap::new(),
            in_flight_image_original_tasks: HashMap::new(),
            image_preview_retries: HashMap::new(),
            image_preview_attempts: HashMap::new(),
            transient_failed_image_previews: HashSet::new(),
            transient_failed_image_originals: HashSet::new(),
            image_preview_tx,
            image_preview_rx,
            attachment_upload_tx,
            attachment_upload_rx,
            next_attachment_task_id: 0,
            in_flight_download_tasks: HashMap::new(),
            in_flight_upload_tasks: HashMap::new(),
            active_resumable_uploads: Arc::new(std::sync::Mutex::new(
                ActiveResumableUploadsState::default(),
            )),
            in_flight_attachments: HashSet::new(),
        }
    }

    fn bump_session_epoch(&mut self) {
        self.session_epoch = self.session_epoch.saturating_add(1);
        self.session_epoch_tx.send_replace(self.session_epoch);
        self.session_cancel.store(true, Ordering::Release);
        self.session_cancel = Arc::new(AtomicBool::new(false));
        self.chat_generation = self.chat_generation.saturating_add(1);
        self.active_chat_cancel.cancel();
        self.active_chat_cancel = CancellationToken::new();
        self.cancel_in_flight_network_probe();
        if let Some(cache) = self.state.attachment_cache.as_ref() {
            cache.cancel();
        }
        self.picker.reset_for_session();
        self.remote_audio_queue.clear();
        self.in_flight_image_previews.clear();
        self.in_flight_image_originals.clear();
        for (_, (_, handle)) in self.in_flight_image_preview_tasks.drain() {
            handle.abort();
        }
        for (_, (_, handle)) in self.in_flight_image_original_tasks.drain() {
            handle.abort();
        }
        self.image_preview_retries.clear();
        self.image_preview_attempts.clear();
        self.transient_failed_image_previews.clear();
        self.transient_failed_image_originals.clear();
        self.image_preview_sem =
            Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_IMAGE_PREVIEWS));
        for (_, handle) in self.in_flight_download_tasks.drain() {
            handle.abort();
        }
        self.abort_in_flight_uploads();
        self.in_flight_attachments.clear();
        while self.token_refresh_rx.try_recv().is_ok() {}
        while self.outbox_drain_rx.try_recv().is_ok() {}
        while self.image_preview_rx.try_recv().is_ok() {}
        while self.attachment_upload_rx.try_recv().is_ok() {}
    }

    fn drain_pending_token_refreshes(&mut self) {
        while let Ok(outcome) = self.token_refresh_rx.try_recv() {
            self.handle_token_refresh_outcome(outcome);
        }
    }

    fn save_telemetry_for_active_scope(&self) {
        if let Some((server_url, user_id)) = self.active_telemetry_scope.as_ref() {
            self.telemetry
                .save_persisted_for(self.storage.as_ref(), server_url, *user_id);
        }
    }

    fn reset_telemetry_for_session_change(&mut self) {
        self.save_telemetry_for_active_scope();
        self.telemetry.reset_for_session_change();
        self.active_telemetry_scope = None;
        self.telemetry_flush_deadline = None;
        set_active_diagnostic_context(None, None);
    }

    fn is_suspended(&self) -> bool {
        self.app_in_background
            && self.state.active_call.is_none()
            && self.state.incoming_call.is_none()
    }

    pub(crate) fn sync_ws_ping_cadence(&self) {
        if let Some(ws) = self.ws_handle.as_ref() {
            let active = (self.window_focused && !self.app_in_background)
                || self.state.active_call.is_some();
            ws.set_ping_interval_active(active);
        }
    }

    fn spawn_ws_sync(&mut self, http: HttpClient) {
        let ws_client = WsSyncClient::new(http).with_backoff(self.config.ws_backoff);
        let (handle, rx) = ws_client.spawn(self.state.chat_cursors.clone());
        handle.set_resync_limit(self.current_resync_limit());
        self.ws_handle = Some(handle);
        self.ws_rx = Some(rx);
        self.sync_ws_ping_cadence();
    }

    fn enter_suspend_if_needed(&mut self) {
        if !self.is_suspended() {
            return;
        }
        let was_suspended = self.state.is_suspended;
        if let Some(handle) = self.ws_handle.take() {
            handle.abort();
        }
        self.ws_rx = None;
        if self.state.ws_state != WsConnectionState::Disconnected {
            self.state.ws_state = WsConnectionState::Disconnected;
            self.state.bump_revision();
        }
        if !was_suspended {
            self.save_telemetry_for_active_scope();
        }
        self.telemetry_flush_deadline = None;
        self.peer_telemetry_dirty = false;
        self.peer_telemetry_retry_deadline = None;
        if !self.state.typing_by_chat.is_empty() {
            self.state.typing_by_chat.clear();
            self.state.bump_revision();
        }
        if !self.state.peer_telemetry.is_empty() {
            self.state.peer_telemetry.clear();
            self.state.bump_revision();
        }
        self.cancel_background_startup_checks();
        if !self.state.is_suspended {
            self.state.is_suspended = true;
            self.state.bump_revision();
        }
        self.publish_snapshot();
    }

    fn handle_set_app_foreground(&mut self, foreground: bool) {
        if !foreground {
            self.app_in_background = true;
            self.sync_ws_ping_cadence();
            self.enter_suspend_if_needed();
            return;
        }
        self.app_in_background = false;
        if self.state.is_suspended {
            self.state.is_suspended = false;
            self.state.bump_revision();
        }
        if self.state.auth_phase == AuthPhase::Authenticated
            && let Some(http) = self.http.clone()
        {
            if self.ws_handle.is_none() {
                self.spawn_ws_sync(http);
            } else {
                self.sync_ws_ping_cadence();
            }
            if !self.telemetry.is_empty() {
                self.schedule_telemetry_flush();
            }
            self.trigger_outbox_reconnect_drain();
        } else {
            self.sync_ws_ping_cadence();
        }
        self.publish_snapshot();
    }

    fn handle_network_changed(
        &mut self,
        force_reconnect: bool,
        transport: rudis_proto::NetworkTransportClass,
    ) {
        let in_call = self.state.active_call.is_some();
        let tr = self
            .network_mode
            .on_network_changed(transport, in_call, Instant::now());
        self.apply_network_mode_transition(tr);
        if self.is_suspended() || self.state.auth_phase != AuthPhase::Authenticated {
            self.publish_snapshot();
            return;
        }
        let Some(http) = self.http.clone() else {
            self.publish_snapshot();
            return;
        };
        if force_reconnect {
            if let Some(handle) = self.ws_handle.take() {
                handle.abort();
            }
            self.ws_rx = None;
            self.spawn_ws_sync(http);
            self.publish_snapshot();
        } else if self.ws_handle.is_none() {
            self.spawn_ws_sync(http);
            self.publish_snapshot();
        } else {
            self.publish_snapshot();
        }
    }

    async fn run(&mut self, mut shutdown_rx: watch::Receiver<bool>) {
        let mut media_rx = self.media.subscribe_events();
        let mut media_rx_closed = false;

        if !self.run_startup_sequence(&mut shutdown_rx).await {
            self.drain_pending_token_refreshes();
            self.reset_telemetry_for_session_change();
            self.update.shutdown();
            return;
        }

        loop {
            if *shutdown_rx.borrow() {
                break;
            }

            if let Some(cmd) = self.deferred_cmds.pop_front() {
                self.handle_command(cmd, &mut shutdown_rx).await;
                continue;
            }

            let suspended = self.is_suspended();
            let incoming_deadline = (!suspended)
                .then(|| self.call_fsm.incoming_ring_deadline())
                .flatten();
            let token_refresh_deadline = (!suspended)
                .then(|| self.call_fsm.token_refresh_deadline())
                .flatten();
            let speaking_hold_deadline = (!suspended)
                .then(|| self.call_fsm.speaking_hold_deadline())
                .flatten();
            let telemetry_flush_deadline = (!suspended)
                .then_some(self.telemetry_flush_deadline)
                .flatten();
            let typing_expiry_deadline = (!suspended)
                .then(|| {
                    self.state
                        .next_typing_expiry()
                        .map(tokio::time::Instant::from_std)
                })
                .flatten();
            let peer_rtt_expiry_deadline = (!suspended)
                .then(|| {
                    self.state
                        .next_peer_rtt_expiry()
                        .map(tokio::time::Instant::from_std)
                })
                .flatten();
            let peer_telemetry_retry_deadline = (!suspended)
                .then_some(self.peer_telemetry_retry_deadline)
                .flatten();
            let outbox_retry_deadline = (!suspended)
                .then(|| self.next_outbox_retry_deadline())
                .flatten();
            let image_preview_retry_deadline = (!suspended)
                .then(|| self.next_image_preview_retry_deadline())
                .flatten();

            tokio::select! {
                biased;

                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                maybe_cmd = self.cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(cmd) => self.handle_command(cmd, &mut shutdown_rx).await,
                        None => break,
                    }
                }
                maybe_meta = self.meta_notify_rx.recv() => {
                    if maybe_meta.is_some() {
                        self.state.client_log_path = self
                            .client_log_path
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        let next_delay = *self
                            .telemetry_retry_base_delay
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        self.telemetry.set_retry_base_delay(next_delay);
                        let next_net_mode = *self
                            .shared_effective_network_mode
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if next_net_mode != self.effective_network_mode {
                            self.apply_effective_network_mode(next_net_mode);
                        }
                        self.commit();
                    }
                }
                maybe_remote_audio = self.remote_audio_rx.recv() => {
                    if let Some(ev) = maybe_remote_audio
                        && ev.session_epoch == self.session_epoch
                    {
                        self.handle_remote_audio_result(ev);
                    }
                }
                maybe_outbox = self.outbox_drain_rx.recv() => {
                    if let Some(ev) = maybe_outbox {
                        self.handle_outbox_drain_result(ev).await;
                    }
                }
                maybe_attachment_op = self.attachment_op_rx.recv() => {
                    if let Some(outcome) = maybe_attachment_op {
                        self.handle_attachment_op_outcome(outcome).await;
                    }
                }
                maybe_telemetry_outcome = self.telemetry_flush_rx.recv() => {
                    if let Some(outcome) = maybe_telemetry_outcome {
                        self.handle_telemetry_flush_outcome(outcome);
                    }
                }
                maybe_diag_outcome = self.diag_report_rx.recv() => {
                    if let Some(outcome) = maybe_diag_outcome
                        && outcome.session_epoch == self.session_epoch
                    {
                        self.state.diagnostic_report_status = match outcome.result {
                            Ok(report_id) => DiagnosticReportStatus::Sent { report_id },
                            Err(err) => DiagnosticReportStatus::Failed(err),
                        };
                        self.commit();
                    }
                }
                maybe_update_ev = self.update.bg_event_rx.recv() => {
                    if let Some(ev) = maybe_update_ev {
                        self.handle_update_bg_event(ev).await;
                    }
                }
                maybe_picker_ev = self.picker.bg_rx.recv() => {
                    if let Some(ev) = maybe_picker_ev {
                        self.handle_picker_bg_event(ev).await;
                    }
                }
                maybe_img_preview = self.image_preview_rx.recv() => {
                    if let Some(outcome) = maybe_img_preview {
                        self.handle_image_preview_outcome_lowbw(outcome);
                    }
                }
                maybe_probe = self.network_probe_rx.recv() => {
                    if let Some(outcome) = maybe_probe {
                        self.handle_network_probe_outcome(outcome);
                    }
                }
                maybe_upload = self.attachment_upload_rx.recv() => {
                    if let Some(outcome) = maybe_upload {
                        self.in_flight_upload_tasks.remove(&outcome.task_id);
                        if outcome.session_epoch == self.session_epoch {
                            self.handle_attachment_upload_outcome(outcome.result).await;
                        }
                    }
                }
                maybe_tokens = self.token_refresh_rx.recv() => {
                    if let Some(outcome) = maybe_tokens {
                        self.handle_token_refresh_outcome(outcome);
                    }
                }
                maybe_previews = self.link_preview_rx.recv() => {
                    if let Some((msg_gen, requested_urls, result)) = maybe_previews
                        && msg_gen == self.session_gen
                    {
                        match result {
                            Ok(previews) => {
                                if self.http.is_some()
                                    && !previews.is_empty()
                                    && self.state.apply_link_previews(previews)
                                {
                                    self.publish_snapshot();
                                }
                            }
                            Err(()) => {
                                for url in requested_urls {
                                    self.requested_link_preview_urls.remove(&url);
                                }
                            }
                        }
                    }
                }
                maybe_ws = async {
                    match self.ws_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match maybe_ws {
                        Some(event) => self.handle_ws_event(event).await,
                        None => {
                            self.ws_rx = None;
                            self.ws_handle = None;
                        }
                    }
                }
                media_ev = async {
                    if media_rx_closed {
                        std::future::pending().await
                    } else {
                        media_rx.recv().await
                    }
                } => {
                    match media_ev {
                        Ok(event) => self.handle_media_event(event).await,
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "media event stream lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => media_rx_closed = true,
                    }
                }
                () = async {
                    match incoming_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let notif: &dyn NotificationSink = if self.should_mute_ringtone() {
                        &self.muted_notifications
                    } else {
                        self.notifications.as_ref()
                    };
                    if self.call_fsm.on_incoming_timeout(notif, &mut self.state) {
                        self.enter_suspend_if_needed();
                        self.publish_snapshot();
                    }
                }
                () = async {
                    match token_refresh_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(http) = self.http.clone() {
                        let (prev_call_id, last_quality) = self.capture_call_telemetry_state();
                        let notif: &dyn NotificationSink = if self.should_mute_ringtone() {
                            &self.muted_notifications
                        } else {
                            self.notifications.as_ref()
                        };
                        let _ = self
                            .call_fsm
                            .refresh_active_token(
                                &http,
                                self.media.as_ref(),
                                notif,
                                &mut self.state,
                            )
                            .await;
                        self.finish_call_telemetry_if_ended(prev_call_id, &last_quality);
                        if prev_call_id.is_some() && self.state.active_call.is_none() {
                            self.on_call_ended_network_mode();
                        }
                        self.enter_suspend_if_needed();
                        self.publish_snapshot();
                    }
                }
                () = async {
                    match speaking_hold_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if self.call_fsm.on_speaking_hold_timeout(&mut self.state) {
                        self.publish_snapshot();
                    }
                }
                () = async {
                    match telemetry_flush_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.flush_telemetry();
                }
                () = async {
                    match typing_expiry_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if self.state.prune_expired_typing(Instant::now()) {
                        self.publish_snapshot();
                    }
                }
                () = async {
                    match peer_rtt_expiry_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if self.state.prune_expired_peer_rtt(Instant::now()) {
                        self.publish_snapshot();
                    }
                }
                () = async {
                    match peer_telemetry_retry_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.peer_telemetry_retry_deadline = None;
                    if self.peer_telemetry_dirty {
                        self.maybe_send_peer_telemetry(true);
                    }
                }
                () = async {
                    match outbox_retry_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.maybe_spawn_outbox_drain();
                }
                () = async {
                    match image_preview_retry_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.process_due_image_preview_retries();
                }
            }
        }

        self.drain_pending_token_refreshes();
        for (_, handle) in self.in_flight_download_tasks.drain() {
            handle.abort();
        }
        self.abort_in_flight_uploads();
        self.in_flight_attachments.clear();
        self.telemetry_flush_deadline = None;
        if self.state.auth_phase == AuthPhase::Authenticated
            && let Some(http) = self.http.clone()
        {
            if let Some(active) = self.state.active_call.as_ref() {
                let quality = &self.state.connection_quality;
                self.telemetry.record_call_ended_with_context(
                    quality.rtt_ms,
                    quality.jitter_ms,
                    quality.rtt_ms.map(|_| quality.loss_pct),
                    Some(active.call_id),
                    None,
                );
            }
            if let Some((generation, events)) = self.telemetry.take_batch() {
                let batch = TelemetryBatchRequest { events };
                match tokio::time::timeout(
                    std::time::Duration::from_millis(800),
                    http.send_telemetry_batch(&batch),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        let _ = self.telemetry.on_batch_sent(generation);
                    }
                    Ok(Err(err)) => {
                        tracing::debug!(
                            error = %err,
                            "failed to flush telemetry batch on shutdown"
                        );
                        let _ = self
                            .telemetry
                            .requeue_failed_batch(generation, !is_permanent_ingest_error(&err));
                    }
                    Err(_) => {
                        tracing::debug!("timed out flushing telemetry batch on shutdown");
                        let _ = self.telemetry.requeue_failed_batch(generation, true);
                    }
                }
            }
        }
        self.drain_pending_token_refreshes();
        self.reset_telemetry_for_session_change();
        self.remote_audio_queue.clear();

        self.update.shutdown();
        if let Some(handle) = self.ws_handle.take() {
            handle.stop();
        }
        self.call_fsm
            .force_reset(
                self.media.as_ref(),
                self.notifications.as_ref(),
                &mut self.state,
            )
            .await;
        self.on_call_ended_network_mode();
    }

    fn commit(&mut self) {
        self.state.bump_revision();
        self.publish_snapshot();
    }

    fn publish_snapshot(&mut self) {
        if self.state.revision == self.last_published_revision && !self.devices_dirty {
            return;
        }
        if self.state.revision == self.last_published_revision {
            self.state.bump_revision();
        }
        let mut snap = self.state.snapshot();
        if let Some(render_ms) = self.render_telemetry.load() {
            snap.call_pipeline_telemetry.video_render_ms = Some(render_ms);
        }
        snap.client_log_path = self
            .client_log_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        snap.audio_inputs = self.audio_inputs.clone();
        snap.audio_outputs = self.audio_outputs.clone();
        snap.cameras = self.cameras.clone();
        snap.screen_sources = self.screen_sources.clone();
        snap.screen_audio_sources = self.screen_audio_sources.clone();
        snap.global_hotkey_status = self.global_hotkey_status.clone();
        self.last_published_revision = snap.revision;
        self.devices_dirty = false;
        let _ = self.snapshot_tx.send(Arc::new(snap));
        self.waker.wake();
    }

    fn sync_unread_badge(&mut self) {
        let now = Utc::now();
        let total: u64 = self
            .state
            .chats
            .values()
            .filter(|chat| chat.muted_until.is_none_or(|until| until <= now))
            .map(|chat| chat.unread_count)
            .sum();
        let badge = u32::try_from(total).unwrap_or(u32::MAX);
        if self.last_unread_badge != Some(badge) {
            self.last_unread_badge = Some(badge);
            self.notifications.set_unread_badge(badge);
        }
    }

    fn persist_settings(&self) {
        let mut settings = self.state.settings.clone();
        if matches!(settings.voice_mode, VoiceMode::PushToTalk { active: true }) {
            settings.voice_mode = VoiceMode::PushToTalk { active: false };
        }
        if let Ok(bytes) = serde_json::to_vec(&settings) {
            let _ = self.storage.write_file(SETTINGS_STORAGE_PATH, &bytes);
        }
    }

    fn schedule_telemetry_flush(&mut self) {
        if self.is_suspended() {
            return;
        }
        if self.http.is_some()
            && !self.telemetry.is_empty()
            && !self.telemetry.is_in_flight()
            && self.telemetry_flush_deadline.is_none()
        {
            let now = Instant::now();
            let target = match self.telemetry.next_retry_at() {
                Some(retry_at) if retry_at > now => tokio::time::Instant::from_std(retry_at),
                _ => tokio::time::Instant::now() + TELEMETRY_FLUSH_INTERVAL,
            };
            self.telemetry_flush_deadline = Some(target);
        }
    }

    fn flush_telemetry(&mut self) {
        if self.is_suspended() {
            self.telemetry_flush_deadline = None;
            return;
        }
        let Some(http) = self.http.clone() else {
            self.telemetry_flush_deadline = None;
            return;
        };
        self.flush_telemetry_with(http);
    }

    fn flush_telemetry_with(&mut self, http: HttpClient) {
        if self.is_suspended() {
            self.telemetry_flush_deadline = None;
            return;
        }
        if let Some(retry_at) = self.telemetry.next_retry_at()
            && retry_at > Instant::now()
        {
            self.telemetry_flush_deadline = Some(tokio::time::Instant::from_std(retry_at));
            return;
        }
        self.telemetry_flush_deadline = None;
        let Some((generation, events)) = self.telemetry.take_batch() else {
            return;
        };
        let batch_len = events.len();
        let batch = TelemetryBatchRequest { events };
        let tx = self.telemetry_flush_tx.clone();
        let session_epoch = self.session_epoch;
        tokio::spawn(async move {
            let result = http
                .send_telemetry_batch(&batch)
                .await
                .map(|_| ())
                .map_err(|err| (err.to_string(), !is_permanent_ingest_error(&err)));
            let _ = tx.send(TelemetryFlushOutcome {
                session_epoch,
                generation,
                batch_len,
                result,
            });
        });
    }

    fn handle_telemetry_flush_outcome(&mut self, outcome: TelemetryFlushOutcome) {
        if outcome.session_epoch != self.session_epoch
            || !self.telemetry.is_in_flight_generation(outcome.generation)
        {
            return;
        }
        match outcome.result {
            Ok(()) => {
                if !self.telemetry.on_batch_sent(outcome.generation) {
                    return;
                }
                self.save_telemetry_for_active_scope();
                if !self.is_suspended() && !self.telemetry.is_empty() && self.http.is_some() {
                    if self.telemetry.len() >= MAX_TELEMETRY_BATCH_SIZE {
                        self.flush_telemetry();
                    } else {
                        self.schedule_telemetry_flush();
                    }
                }
            }
            Err((err, retryable)) => {
                if retryable {
                    tracing::debug!(
                        error = %err,
                        count = outcome.batch_len,
                        generation = outcome.generation,
                        "failed to send telemetry batch; requeueing with backoff"
                    );
                } else {
                    tracing::warn!(
                        error = %err,
                        count = outcome.batch_len,
                        generation = outcome.generation,
                        "server permanently rejected telemetry batch; dropping"
                    );
                }
                let backoff = self
                    .telemetry
                    .requeue_failed_batch(outcome.generation, retryable);
                self.save_telemetry_for_active_scope();
                if !self.is_suspended() && self.http.is_some() && !self.telemetry.is_empty() {
                    if let Some(delay) = backoff {
                        let deadline = self
                            .telemetry
                            .next_retry_at()
                            .map(tokio::time::Instant::from_std)
                            .unwrap_or_else(|| tokio::time::Instant::now() + delay);
                        self.telemetry_flush_deadline = Some(deadline);
                    } else if !retryable {
                        if self.telemetry.len() >= MAX_TELEMETRY_BATCH_SIZE {
                            self.flush_telemetry();
                        } else {
                            self.schedule_telemetry_flush();
                        }
                    }
                }
            }
        }
    }

    fn capture_call_telemetry_state(&self) -> (Option<Uuid>, ConnectionQuality) {
        (
            self.state.active_call.as_ref().map(|c| c.call_id),
            self.state.connection_quality.clone(),
        )
    }

    fn reset_call_telemetry_runtime_state(&mut self) {
        self.pipeline_tracker.reset();
        self.screen_telemetry.reset();
        self.render_telemetry.clear();
        self.last_peer_telemetry_sent = None;
        self.peer_telemetry_dirty = false;
        self.peer_telemetry_retry_deadline = None;
        self.remote_audio_queue.clear();
    }

    fn spawn_remote_audio_request(
        &self,
        http: HttpClient,
        call_id: Uuid,
        target_user_id: Uuid,
        dispatch: RemoteAudioDispatch,
    ) {
        let session_epoch = self.session_epoch;
        let tx = self.remote_audio_tx.clone();
        let seq = dispatch.seq;
        let req = dispatch.req;
        tokio::spawn(async move {
            let result = http
                .update_remote_audio(call_id, target_user_id, &req)
                .await;
            let _ = tx.send(RemoteAudioControlResult {
                session_epoch,
                call_id,
                target_user_id,
                seq,
                result,
            });
        });
    }

    fn handle_remote_audio_result(&mut self, ev: RemoteAudioControlResult) {
        if self
            .state
            .active_call
            .as_ref()
            .is_none_or(|c| c.call_id != ev.call_id)
        {
            self.remote_audio_queue
                .clear_slot(ev.call_id, ev.target_user_id);
            return;
        }
        let completion = self
            .remote_audio_queue
            .complete(ev.call_id, ev.target_user_id, ev.seq);
        if completion.apply_result {
            match ev.result {
                Ok(resp) => {
                    self.state.apply_admin_remote_audio_optimistic(
                        resp.target_user_id,
                        resp.vad_threshold_db,
                        resp.mic_gain,
                        Instant::now(),
                    );
                    self.publish_snapshot();
                }
                Err(err) => {
                    tracing::warn!(
                        call_id = %ev.call_id,
                        target_user_id = %ev.target_user_id,
                        error = %err,
                        "remote audio control request failed"
                    );
                    self.state.set_status_banner(Some(format!(
                        "Failed to update remote microphone: {err}"
                    )));
                    self.commit();
                }
            }
        } else if let Err(err) = ev.result {
            tracing::debug!(
                call_id = %ev.call_id,
                target_user_id = %ev.target_user_id,
                seq = ev.seq,
                error = %err,
                "ignoring superseded remote audio control error"
            );
        }

        if let Some(next) = completion.next {
            if let Some(http) = self.http.clone() {
                self.spawn_remote_audio_request(http, ev.call_id, ev.target_user_id, next);
            } else {
                self.remote_audio_queue
                    .clear_slot(ev.call_id, ev.target_user_id);
            }
        }
    }

    fn maybe_send_peer_telemetry(&mut self, force_if_allowed: bool) {
        if self.is_suspended() {
            self.peer_telemetry_dirty = false;
            self.peer_telemetry_retry_deadline = None;
            return;
        }
        let Some(call_id) = self
            .state
            .active_call
            .as_ref()
            .filter(|call| call.connected)
            .map(|call| call.call_id)
        else {
            self.peer_telemetry_dirty = false;
            self.peer_telemetry_retry_deadline = None;
            return;
        };
        let Some(ws) = self.ws_handle.as_ref() else {
            return;
        };
        let now = Instant::now();
        if let Some(last) = self.last_peer_telemetry_sent {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < PEER_TELEMETRY_SEND_INTERVAL {
                if force_if_allowed {
                    self.peer_telemetry_dirty = true;
                    let remaining = PEER_TELEMETRY_SEND_INTERVAL.saturating_sub(elapsed);
                    let deadline = tokio::time::Instant::now() + remaining;
                    if self
                        .peer_telemetry_retry_deadline
                        .is_none_or(|existing| deadline < existing)
                    {
                        self.peer_telemetry_retry_deadline = Some(deadline);
                    }
                }
                return;
            }
        }
        let rtt_ms = self
            .state
            .connection_quality
            .rtt_ms
            .or(self.state.call_pipeline_telemetry.network_rtt_ms)
            .filter(|&rtt| rtt <= CALL_TELEMETRY_MAX_RTT_MS)
            .unwrap_or(0);
        let eff_vad = self
            .state
            .effective_vad_threshold_db()
            .clamp(VAD_THRESHOLD_MIN_DB, VAD_THRESHOLD_MAX_DB);
        let eff_gain = self.state.effective_mic_gain();
        let vad_tenths = vad_db_to_tenths(eff_vad);
        let gain_permille = mic_gain_to_permille(eff_gain);
        if ws.send_call_peer_telemetry(call_id, rtt_ms, vad_tenths, gain_permille) {
            self.last_peer_telemetry_sent = Some(now);
            self.peer_telemetry_dirty = false;
            self.peer_telemetry_retry_deadline = None;
        }
    }

    fn restart_mic_test_loopback(&mut self) {
        let _ = self.media.set_input_gain(self.state.effective_mic_gain());
        let _ = self.media.set_master_output_volume(sanitize_audio_gain(
            self.state.settings.master_output_volume,
        ));
        let _ = self.media.stop_mic_test();
        if let Err(err) = self.media.start_mic_test_loopback(
            self.state.settings.selected_audio_input.clone(),
            self.state.settings.selected_audio_output.clone(),
        ) {
            self.state.mic_test_active = false;
            self.state
                .set_status_banner(Some(format!("Mic test failed: {err}")));
        }
    }

    fn finish_call_telemetry_if_ended(
        &mut self,
        prev_call_id: Option<Uuid>,
        last_quality: &ConnectionQuality,
    ) {
        let current_call_id = self.state.active_call.as_ref().map(|c| c.call_id);
        if let Some(old_id) = prev_call_id
            && current_call_id != Some(old_id)
        {
            if !self.screen_sources.is_empty() || !self.screen_audio_sources.is_empty() {
                self.screen_sources.clear();
                self.screen_audio_sources.clear();
                self.devices_dirty = true;
            }
            self.reset_call_telemetry_runtime_state();
            self.record_call_ended_telemetry(Some(old_id), last_quality);
        }
    }

    fn record_call_ended_telemetry(&mut self, call_id: Option<Uuid>, quality: &ConnectionQuality) {
        self.telemetry.record_call_ended_with_context(
            quality.rtt_ms,
            quality.jitter_ms,
            quality.rtt_ms.map(|_| quality.loss_pct),
            call_id,
            None,
        );
        self.flush_telemetry();
    }

    fn record_ws_error(&mut self, code: &str, detail: Option<&str>) {
        self.telemetry.record_error_with_context(
            TelemetryEventKind::WsError,
            code,
            self.state.active_call.as_ref().map(|c| c.call_id),
            detail,
            None,
        );
        self.flush_telemetry();
    }

    fn record_rtc_error(
        &mut self,
        code: &str,
        call_id: Option<Uuid>,
        detail: Option<&str>,
        metrics_json: Option<serde_json::Value>,
    ) {
        self.telemetry.record_error_with_context(
            TelemetryEventKind::RtcError,
            code,
            call_id,
            detail,
            metrics_json,
        );
        self.flush_telemetry();
    }

    pub(super) fn record_update_error(
        &mut self,
        code: &str,
        detail: &str,
        metrics_json: Option<serde_json::Value>,
    ) {
        self.telemetry.record_error_with_context(
            TelemetryEventKind::UpdateError,
            code,
            None,
            Some(detail),
            metrics_json,
        );
        if self.http.is_some() && self.state.auth_phase == AuthPhase::Authenticated {
            self.flush_telemetry();
        } else {
            self.save_telemetry_for_active_scope();
        }
    }

    fn maybe_dispatch_pending_crash_report(&self, http: HttpClient) {
        if !self.state.settings.telemetry_enabled {
            return;
        }
        let Some(current_user_id) = self.state.me.as_ref().map(|u| u.id) else {
            return;
        };
        let current_server_url = normalize_diagnostic_server_url(&authed_server_url(&http));
        if current_server_url.is_empty() {
            return;
        }

        let entries = match self.storage.list_files(PENDING_CRASH_DIR) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::debug!(error = %err, "failed to list pending crash markers");
                return;
            }
        };
        let mut paths: Vec<String> = entries
            .into_iter()
            .map(|e| e.rel_path)
            .filter(|p| is_pending_crash_path(p))
            .collect();
        paths.sort();
        paths.dedup();

        for rel_path in paths {
            let Ok(Some(bytes)) = self.storage.read_file(&rel_path) else {
                continue;
            };
            let Some(marker) = decode_pending_crash_marker(&bytes) else {
                tracing::warn!(path = %rel_path, "removing corrupt pending crash marker");
                let _ = self.storage.delete_file(&rel_path);
                continue;
            };
            let Some(marker_server_url) = marker
                .server_url
                .as_deref()
                .map(normalize_diagnostic_server_url)
                .filter(|s| !s.is_empty())
            else {
                tracing::debug!(
                    path = %rel_path,
                    "skipping pending crash marker without confirmed server_url"
                );
                continue;
            };
            if marker_server_url != current_server_url {
                continue;
            }
            if let Some(marker_user_id) = marker.user_id
                && marker_user_id != current_user_id
            {
                continue;
            }

            {
                let mut in_flight = self
                    .in_flight_crash_markers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !in_flight.insert(rel_path.clone()) {
                    continue;
                }
            }

            let req = pending_crash_to_report_request(marker);
            let storage = Arc::clone(&self.storage);
            let http = http.clone();
            let in_flight = Arc::clone(&self.in_flight_crash_markers);
            tokio::spawn(async move {
                match http.send_diagnostic_report(&req).await {
                    Ok(resp) => {
                        tracing::info!(
                            report_id = resp.id,
                            path = %rel_path,
                            "uploaded pending crash report"
                        );
                        let _ = storage.delete_file(&rel_path);
                    }
                    Err(err) if is_permanent_ingest_error(&err) => {
                        tracing::warn!(
                            error = %err,
                            path = %rel_path,
                            "dropping malformed pending crash marker rejected by server"
                        );
                        let _ = storage.delete_file(&rel_path);
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            path = %rel_path,
                            "failed to upload pending crash report; keeping marker for next login"
                        );
                    }
                }
                in_flight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&rel_path);
            });
        }
    }

    fn dispatch_media_worker_crash_report(&self, reason: &str, call_id: Option<Uuid>) {
        if !self.state.settings.telemetry_enabled {
            return;
        }
        let log_path = self
            .client_log_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .map(PathBuf::from);
        let reason_owned = reason.to_owned();
        let summary = format!("Media worker crash: {reason}");
        let storage = Arc::clone(&self.storage);
        let authed_http = (self.state.auth_phase == AuthPhase::Authenticated)
            .then(|| self.http.clone())
            .flatten();
        let (scope_server_url, scope_user_id) = match self.active_telemetry_scope.as_ref() {
            Some((url, uid)) => (Some(url.clone()), Some(*uid)),
            None => (None, None),
        };

        tokio::spawn(async move {
            let mut marker = tokio::task::spawn_blocking(move || {
                let extra_context =
                    build_media_worker_crash_extra_context(&reason_owned, log_path.as_deref());
                build_pending_crash_marker(
                    &summary,
                    log_path.as_deref(),
                    call_id,
                    Some(&extra_context),
                )
            })
            .await
            .unwrap_or_else(|_| {
                build_pending_crash_marker("Media worker crash", None, call_id, None)
            });
            marker.server_url = scope_server_url;
            marker.user_id = scope_user_id;

            if let Some(http) = authed_http {
                let req = pending_crash_to_report_request(marker.clone());
                match http.send_diagnostic_report(&req).await {
                    Ok(resp) => {
                        tracing::info!(report_id = resp.id, "uploaded media worker crash report");
                        return;
                    }
                    Err(err) if is_permanent_ingest_error(&err) => {
                        tracing::warn!(
                            error = %err,
                            "dropping media worker crash report permanently rejected by server"
                        );
                        return;
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "failed to upload media worker crash report; persisting pending marker"
                        );
                    }
                }
            }

            if marker.server_url.is_some()
                && let Ok(bytes) = encode_pending_crash_marker(&marker)
            {
                let path = pending_crash_storage_path(Uuid::new_v4());
                let _ = storage.write_file(&path, &bytes);
            }
        });
    }

    fn handle_send_diagnostic_log(&mut self, summary: Option<String>, log_excerpt: Option<String>) {
        if matches!(
            self.state.diagnostic_report_status,
            DiagnosticReportStatus::Sending
        ) {
            return;
        }
        let Some(http) = self
            .http
            .clone()
            .filter(|_| self.state.auth_phase == AuthPhase::Authenticated)
        else {
            self.state.diagnostic_report_status =
                DiagnosticReportStatus::Failed("Требуется авторизация".to_owned());
            self.commit();
            return;
        };

        self.state.diagnostic_report_status = DiagnosticReportStatus::Sending;
        self.commit();

        let session_epoch = self.session_epoch;
        let call_id = self.state.active_call.as_ref().map(|c| c.call_id);
        let log_path = self
            .client_log_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .map(PathBuf::from);
        let tx = self.diag_report_tx.clone();
        let ws_state_str = format!("{:?}", self.state.ws_state);

        tokio::spawn(async move {
            let excerpt = match log_excerpt {
                Some(raw) => {
                    let sanitized = sanitize_diagnostic_text(&raw);
                    truncate_utf8_tail(&sanitized, DEFAULT_DIAGNOSTIC_LOG_BYTES).to_owned()
                }
                None => match log_path {
                    Some(path) => tokio::task::spawn_blocking(move || {
                        read_tail_sanitized_log(
                            &path,
                            DEFAULT_DIAGNOSTIC_LOG_LINES,
                            DEFAULT_DIAGNOSTIC_LOG_BYTES,
                        )
                    })
                    .await
                    .unwrap_or_default(),
                    None => String::new(),
                },
            };
            let clean_summary = sanitize_diagnostic_summary(
                summary.as_deref().unwrap_or(""),
                "Ручная отправка диагностического лога",
            );
            let req = DiagnosticReportRequest {
                kind: DiagnosticReportKind::ManualBundle,
                occurred_at: Utc::now(),
                client_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                platform: Some(std::env::consts::OS.to_owned()),
                os_version: Some(detect_os_version()),
                call_id,
                summary: clean_summary,
                log_excerpt: excerpt,
                metadata_json: Some(serde_json::json!({
                    "arch": std::env::consts::ARCH,
                    "ws_state": ws_state_str,
                })),
            };
            let result = http
                .send_diagnostic_report(&req)
                .await
                .map(|resp| resp.id)
                .map_err(|err| err.to_string());
            let _ = tx.send(DiagnosticReportOutcome {
                session_epoch,
                result,
            });
        });
    }

    // -----------------------------------------------------------------------
    // WebSocket & Media event handling
    // -----------------------------------------------------------------------

    async fn handle_ws_event(&mut self, event: WsSyncEvent) {
        match event {
            WsSyncEvent::AuthFailed(reason) => {
                self.handle_session_revoked(reason).await;
                return;
            }
            WsSyncEvent::Frame(ServerWsFrame::SessionRevoked { .. }) => {
                self.handle_session_revoked("Session revoked. Please sign in again.".to_string())
                    .await;
                return;
            }
            ev @ WsSyncEvent::HelloAck { .. } => {
                let tr = self
                    .network_mode
                    .on_ws_healthy(self.state.active_call.is_some(), Instant::now());
                self.apply_network_mode_transition(tr);
                let (prev_call_id, last_quality) = self.capture_call_telemetry_state();
                let (calls_snapshot, removed_chats) = match &ev {
                    WsSyncEvent::HelloAck {
                        active_calls,
                        removed_chat_ids,
                        ..
                    } => (active_calls.clone(), removed_chat_ids.clone()),
                    _ => (Vec::new(), Vec::new()),
                };
                self.state.apply_ws_sync_event(ev);
                for removed in removed_chats {
                    self.reconcile_outbox_on_chat_removed(removed);
                }
                self.reset_transient_failed_previews_on_hello_ack();
                let notif: &dyn NotificationSink = if self.should_mute_ringtone() {
                    &self.muted_notifications
                } else {
                    self.notifications.as_ref()
                };
                self.call_fsm
                    .on_hello_ack_calls(
                        &calls_snapshot,
                        self.media.as_ref(),
                        notif,
                        &mut self.state,
                    )
                    .await;
                self.finish_call_telemetry_if_ended(prev_call_id, &last_quality);
                if prev_call_id.is_some() && self.state.active_call.is_none() {
                    self.on_call_ended_network_mode();
                }
                self.enter_suspend_if_needed();
                self.sync_unread_badge();
                self.trigger_outbox_reconnect_drain();
            }
            WsSyncEvent::Frame(frame) => {
                let tr = self
                    .network_mode
                    .on_ws_healthy(self.state.active_call.is_some(), Instant::now());
                self.apply_network_mode_transition(tr);
                let ws_delivered = match &frame {
                    ServerWsFrame::MessageCreated {
                        chat_id, message, ..
                    } => Some((*chat_id, message.client_msg_id)),
                    _ => None,
                };
                let notify_info = match &frame {
                    ServerWsFrame::MessageCreated {
                        chat_id, message, ..
                    } => Some((
                        *chat_id,
                        message.sender_id,
                        message.body.clone(),
                        !message.attachments.is_empty(),
                    )),
                    _ => None,
                };
                let syncs_unread = matches!(
                    frame,
                    ServerWsFrame::ReadReceipt { .. } | ServerWsFrame::MessageDeleted { .. }
                );
                let call_frame = match &frame {
                    ServerWsFrame::CallRinging { .. }
                    | ServerWsFrame::CallUpdated { .. }
                    | ServerWsFrame::CallEnded { .. }
                    | ServerWsFrame::CallPeerTelemetry { .. }
                    | ServerWsFrame::CallRemoteAudioControl { .. }
                    | ServerWsFrame::ChatMemberChanged { .. } => Some(frame.clone()),
                    _ => None,
                };

                self.state.apply_ws_sync_event(WsSyncEvent::Frame(frame));
                if let Some((chat_id, client_msg_id)) = ws_delivered {
                    self.reconcile_outbox_on_ws_message(chat_id, client_msg_id);
                }

                if let Some(cf) = call_frame.as_ref() {
                    let (prev_call_id, last_quality) = self.capture_call_telemetry_state();
                    let notif: &dyn NotificationSink = if self.should_mute_ringtone() {
                        &self.muted_notifications
                    } else {
                        self.notifications.as_ref()
                    };
                    let rev_before = self.state.revision;
                    self.call_fsm
                        .on_ws_frame(cf, self.media.as_ref(), notif, &mut self.state)
                        .await;
                    self.finish_call_telemetry_if_ended(prev_call_id, &last_quality);
                    if prev_call_id.is_some() && self.state.active_call.is_none() {
                        self.on_call_ended_network_mode();
                    }
                    self.enter_suspend_if_needed();
                    if matches!(cf, ServerWsFrame::CallRemoteAudioControl { .. })
                        && self.state.revision != rev_before
                    {
                        self.persist_settings();
                        self.peer_telemetry_dirty = true;
                        self.maybe_send_peer_telemetry(true);
                    }
                }
                if let Some((chat_id, sender_id, body, has_attachments)) = notify_info {
                    self.maybe_notify_message(chat_id, sender_id, &body, has_attachments);
                    self.sync_unread_badge();
                } else if syncs_unread {
                    self.sync_unread_badge();
                }
            }
            WsSyncEvent::ChatsReloaded(chats) => {
                self.state
                    .apply_ws_sync_event(WsSyncEvent::ChatsReloaded(chats));
                self.sync_unread_badge();
            }
            WsSyncEvent::ResyncError(err) => {
                self.record_ws_error("ws_resync_failed", Some(&err));
                self.state
                    .apply_ws_sync_event(WsSyncEvent::ResyncError(err));
            }
            WsSyncEvent::ProtocolError(err) => {
                let code = normalize_ws_error_code(&err);
                self.record_ws_error(code, Some(&err));
                self.state
                    .apply_ws_sync_event(WsSyncEvent::ProtocolError(err));
            }
            WsSyncEvent::StateChanged(next_state) => {
                let unexpected_drop = self.state.auth_phase == AuthPhase::Authenticated
                    && self.state.ws_state == WsConnectionState::Connected
                    && next_state == WsConnectionState::Reconnecting;
                self.state
                    .apply_ws_sync_event(WsSyncEvent::StateChanged(next_state));
                if unexpected_drop {
                    self.record_ws_error("ws_reconnecting", None);
                }
                if next_state == WsConnectionState::Connected {
                    self.trigger_outbox_reconnect_drain();
                }
            }
            WsSyncEvent::MessagesResynced {
                chat_id,
                page,
                synced_event_seq,
            } => {
                self.state
                    .apply_ws_sync_event(WsSyncEvent::MessagesResynced {
                        chat_id,
                        page,
                        synced_event_seq,
                    });
                self.reconcile_outbox_after_resync(chat_id);
            }
            WsSyncEvent::PingTimeout => {
                let tr = self.network_mode.on_ws_ping_timeout(Instant::now());
                self.apply_network_mode_transition(tr);
                self.state.apply_ws_sync_event(WsSyncEvent::PingTimeout);
            }
        }
        self.publish_snapshot();
    }

    fn maybe_notify_message(
        &self,
        chat_id: Uuid,
        sender_id: Uuid,
        body: &str,
        has_attachments: bool,
    ) {
        if self.state.me.as_ref().is_some_and(|u| u.id == sender_id) {
            return;
        }
        let now = Utc::now();
        let is_muted = self
            .state
            .chats
            .get(&chat_id)
            .and_then(|c| c.muted_until)
            .is_some_and(|until| until > now);
        if is_muted
            || (self.window_focused
                && !self.app_in_background
                && self.state.selected_chat_id == Some(chat_id))
        {
            return;
        }

        let title = self
            .state
            .chats
            .get(&chat_id)
            .map(|c| c.title.clone())
            .unwrap_or_else(|| "New message".to_string());
        let preview = if !body.is_empty() {
            body
        } else if has_attachments {
            "[Attachment]"
        } else {
            ""
        };
        if self.state.settings.notifications_enabled {
            self.notifications.notify_message(chat_id, &title, preview);
        }
        if self.state.settings.sounds_enabled {
            self.notifications.play_message_sound();
        }
    }

    async fn handle_media_event(&mut self, mut event: MediaEvent) {
        if let MediaEvent::ScreenSourcesUpdated { video, audio } = event {
            if self.state.active_call.is_some() {
                self.screen_sources = video;
                self.screen_audio_sources = audio;
                self.commit();
            }
            return;
        }
        let peer_telemetry_trigger = match &mut event {
            MediaEvent::Connected => PeerTelemetryTrigger::Immediate,
            MediaEvent::ConnectionQualityChanged { .. } => PeerTelemetryTrigger::Throttled,
            MediaEvent::PipelineTelemetry(stats) => {
                if let Some(render_ms) = self.render_telemetry.load() {
                    stats.video_render_ms = Some(render_ms);
                } else if stats.video_render_ms.is_none() {
                    stats.video_render_ms = self.state.call_pipeline_telemetry.video_render_ms;
                }
                let call_id = self.state.active_call.as_ref().map(|c| c.call_id);
                let _ = self.pipeline_tracker.observe(call_id, stats);
                PeerTelemetryTrigger::Throttled
            }
            _ => PeerTelemetryTrigger::None,
        };
        match &event {
            MediaEvent::Error(err) => {
                if err.starts_with("failed to switch audio input:")
                    && let Some(prev) = self.pending_audio_input_rollback.take()
                {
                    self.state.settings.selected_audio_input = prev;
                    self.persist_settings();
                } else if err.starts_with("failed to switch audio output:")
                    && let Some(prev) = self.pending_audio_output_rollback.take()
                {
                    self.state.settings.selected_audio_output = prev;
                    self.persist_settings();
                }
            }
            MediaEvent::AudioInputSwitched(applied) => {
                if self.state.settings.selected_audio_input == *applied {
                    self.pending_audio_input_rollback = None;
                } else if self.pending_audio_input_rollback.is_some() {
                    self.pending_audio_input_rollback = Some(applied.clone());
                }
            }
            MediaEvent::AudioOutputSwitched(applied) => {
                if self.state.settings.selected_audio_output == *applied {
                    self.pending_audio_output_rollback = None;
                } else if self.pending_audio_output_rollback.is_some() {
                    self.pending_audio_output_rollback = Some(applied.clone());
                }
                if self.state.active_audio_output != *applied {
                    self.state.active_audio_output = applied.clone();
                    self.state.bump_revision();
                }
                if let Ok(outputs) = self.media.list_audio_outputs()
                    && self.audio_outputs != outputs
                {
                    self.audio_outputs = outputs;
                    self.devices_dirty = true;
                }
            }
            MediaEvent::Disconnected { .. } => {
                self.pending_audio_input_rollback = None;
                self.pending_audio_output_rollback = None;
                if !self.screen_sources.is_empty() || !self.screen_audio_sources.is_empty() {
                    self.screen_sources.clear();
                    self.screen_audio_sources.clear();
                    self.devices_dirty = true;
                }
                self.screen_telemetry.reset();
            }
            _ => {}
        }
        let (prev_call_id, last_quality) = self.capture_call_telemetry_state();
        let had_active_call = prev_call_id.is_some();
        let local_screen_active = self
            .state
            .active_call
            .as_ref()
            .is_some_and(|c| c.local_screen_share.is_some());
        let can_record_telemetry = self.state.auth_phase == AuthPhase::Authenticated;
        match &event {
            MediaEvent::ScreenShareStarted {
                width,
                height,
                fps,
                audio_active,
            } => {
                self.screen_telemetry.reset();
                tracing::info!(
                    call_id = ?prev_call_id,
                    width,
                    height,
                    fps,
                    audio_active,
                    "local screen share started"
                );
                if can_record_telemetry {
                    self.telemetry.record_screen_share_event(
                        prev_call_id,
                        None,
                        Some("started"),
                        Some(serde_json::json!({
                            "event": "started",
                            "width": width,
                            "height": height,
                            "fps": fps,
                            "audio_active": audio_active,
                        })),
                    );
                    self.schedule_telemetry_flush();
                }
            }
            MediaEvent::ScreenShareUpdated {
                width,
                height,
                fps,
                audio_active,
            } => {
                tracing::info!(
                    call_id = ?prev_call_id,
                    width,
                    height,
                    fps,
                    audio_active,
                    "local screen share updated"
                );
            }
            MediaEvent::ScreenAudioUnavailable { reason } => {
                let code = screen_audio_fallback_code();
                tracing::warn!(
                    call_id = ?prev_call_id,
                    code,
                    reason = %reason,
                    "local screen share audio fallback"
                );
                if can_record_telemetry {
                    self.telemetry.record_screen_share_event(
                        prev_call_id,
                        Some(code),
                        Some(reason.as_str()),
                        Some(serde_json::json!({ "event": "audio_unavailable" })),
                    );
                    self.flush_telemetry();
                }
            }
            MediaEvent::ScreenShareStopped { reason } => {
                self.screen_telemetry.reset();
                if let Some(code) = classify_screen_share_stop_reason(reason.as_deref()) {
                    tracing::warn!(
                        call_id = ?prev_call_id,
                        code,
                        reason = ?reason,
                        "local screen share ended abnormally"
                    );
                    if can_record_telemetry {
                        self.telemetry.record_screen_share_event(
                            prev_call_id,
                            Some(code),
                            reason.as_deref(),
                            Some(serde_json::json!({
                                "event": "stopped",
                                "abnormal": true,
                            })),
                        );
                        self.flush_telemetry();
                    }
                } else {
                    tracing::info!(
                        call_id = ?prev_call_id,
                        reason = ?reason,
                        "local screen share ended"
                    );
                    if can_record_telemetry {
                        self.telemetry.record_screen_share_event(
                            prev_call_id,
                            None,
                            reason.as_deref().or(Some("stopped")),
                            Some(serde_json::json!({
                                "event": "stopped",
                                "abnormal": false,
                            })),
                        );
                        self.schedule_telemetry_flush();
                    }
                }
            }
            MediaEvent::AudioInputSwitched(applied) if can_record_telemetry => {
                self.telemetry.record_app_lifecycle(
                    prev_call_id,
                    Some("audio_input_switched"),
                    Some(serde_json::json!({
                        "direction": "input",
                        "backend": device_backend_label(applied.as_deref()),
                        "is_default": applied.is_none(),
                    })),
                );
                self.schedule_telemetry_flush();
            }
            MediaEvent::AudioOutputSwitched(applied) if can_record_telemetry => {
                self.telemetry.record_app_lifecycle(
                    prev_call_id,
                    Some("audio_output_switched"),
                    Some(serde_json::json!({
                        "direction": "output",
                        "backend": device_backend_label(applied.as_deref()),
                        "is_default": applied.is_none(),
                    })),
                );
                self.schedule_telemetry_flush();
            }
            MediaEvent::ConnectionQualityChanged {
                rtt_ms,
                jitter_ms,
                loss_pct,
                transport,
                screen_codec,
                screen_hw_encoder,
                screen_bitrate_kbps,
                available_incoming_bitrate_kbps: _,
            } => {
                if can_record_telemetry && had_active_call {
                    let metrics = build_call_sample_metrics(
                        transport,
                        screen_codec.as_deref(),
                        *screen_hw_encoder,
                        *screen_bitrate_kbps,
                        &self.state.call_pipeline_telemetry,
                    );
                    if self.telemetry.record_call_sample_with_context(
                        *rtt_ms,
                        *jitter_ms,
                        *loss_pct,
                        prev_call_id,
                        metrics,
                    ) {
                        self.schedule_telemetry_flush();
                    }
                }
                if let Some(code) = self
                    .screen_telemetry
                    .observe_bitrate(local_screen_active, *screen_bitrate_kbps)
                {
                    tracing::warn!(
                        call_id = ?prev_call_id,
                        screen_bitrate_kbps = ?screen_bitrate_kbps,
                        code,
                        "local screen share degraded: sustained low bitrate"
                    );
                    if can_record_telemetry {
                        self.record_rtc_error(
                            code,
                            prev_call_id,
                            Some("sustained low screen share bitrate"),
                            screen_bitrate_kbps
                                .map(|kbps| serde_json::json!({ "screen_bitrate_kbps": kbps })),
                        );
                    }
                }
            }
            MediaEvent::Error(err) if can_record_telemetry => {
                let code = normalize_rtc_error_code(err);
                self.record_rtc_error(code, prev_call_id, Some(err.as_str()), None);
            }
            MediaEvent::Disconnected { reason } => {
                if is_media_worker_crash_reason(reason) {
                    self.telemetry.record_error_with_context(
                        TelemetryEventKind::RtcError,
                        "rtc_worker_exited",
                        prev_call_id,
                        Some(reason.as_str()),
                        None,
                    );
                    if can_record_telemetry {
                        self.flush_telemetry();
                    } else {
                        self.save_telemetry_for_active_scope();
                    }
                    self.dispatch_media_worker_crash_report(reason, prev_call_id);
                } else if can_record_telemetry && had_active_call && reason != "local_leave" {
                    self.record_rtc_error(
                        "rtc_worker_disconnected",
                        prev_call_id,
                        Some(reason.as_str()),
                        None,
                    );
                }
            }
            _ => {}
        }

        self.handle_media_event_lowbw(&event);
        let http = self.http.clone();
        let notif: &dyn NotificationSink = if self.should_mute_ringtone() {
            &self.muted_notifications
        } else {
            self.notifications.as_ref()
        };
        self.call_fsm
            .on_media_event(
                event,
                http.as_ref(),
                self.media.as_ref(),
                notif,
                &mut self.state,
            )
            .await;
        self.finish_call_telemetry_if_ended(prev_call_id, &last_quality);
        if prev_call_id.is_some() && self.state.active_call.is_none() {
            self.on_call_ended_network_mode();
        }
        self.enter_suspend_if_needed();
        match peer_telemetry_trigger {
            PeerTelemetryTrigger::None => {}
            PeerTelemetryTrigger::Throttled => self.maybe_send_peer_telemetry(false),
            PeerTelemetryTrigger::Immediate => self.maybe_send_peer_telemetry(true),
        }
        self.publish_snapshot();
    }

    async fn handle_session_revoked(&mut self, reason: String) {
        self.bump_session_epoch();
        self.telemetry_flush_deadline = None;
        self.telemetry.record_error_with_context(
            TelemetryEventKind::AuthError,
            "session_revoked",
            None,
            Some(&reason),
            None,
        );
        self.reset_telemetry_for_session_change();
        self.reset_call_telemetry_runtime_state();
        if let Some(handle) = self.ws_handle.take() {
            handle.stop();
        }
        self.ws_rx = None;
        self.call_fsm
            .force_reset(
                self.media.as_ref(),
                self.notifications.as_ref(),
                &mut self.state,
            )
            .await;
        self.on_call_ended_network_mode();
        if let Some(http) = self.http.take() {
            http.clear_tokens().await;
        }
        self.session_gen = self.session_gen.wrapping_add(1);
        self.last_typing_sent.clear();
        self.screen_sources.clear();
        self.screen_audio_sources.clear();
        self.requested_link_preview_urls.clear();
        let cache_to_clear = self.state.attachment_cache.take();
        self.clear_outbox_for_session();
        self.state.clear_local_session(self.secret_store.as_ref());
        if let Some(cache) = cache_to_clear {
            let _ = cache.clear_background().await;
        }
        self.clear_parts_background().await;
        self.state.auth_error = Some(reason);
        self.last_unread_badge = Some(0);
        self.notifications.set_unread_badge(0);
        self.enter_suspend_if_needed();
        self.commit();
    }

    // -----------------------------------------------------------------------
    // Shared helpers
    // -----------------------------------------------------------------------

    fn drain_queued_auth_duplicates(&mut self) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                CoreCommand::Login { .. }
                | CoreCommand::Register { .. }
                | CoreCommand::GuestLogin { .. } => {}
                other => self.deferred_cmds.push_back(other),
            }
        }
    }

    async fn begin_pre_login_auth(
        &mut self,
        server_url: &str,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> Option<HttpClient> {
        if self.state.auth_phase != AuthPhase::LoggedOut {
            return None;
        }
        self.state.auth_phase = AuthPhase::Authenticating;
        self.state.auth_error = None;
        self.state.server_url = server_url.to_string();
        self.commit();

        if self.pre_login_update_check(server_url, shutdown_rx).await
            != PreLoginCheckResult::Proceed
        {
            if self.state.auth_phase == AuthPhase::Authenticating {
                self.drain_queued_auth_duplicates();
                self.state.auth_phase = AuthPhase::LoggedOut;
                self.commit();
            }
            return None;
        }
        self.begin_auth(server_url)
    }

    fn begin_auth(&mut self, server_url: &str) -> Option<HttpClient> {
        let normalized_next = normalize_diagnostic_server_url(server_url);
        if let Some((old_server, _)) = self.active_telemetry_scope.as_ref()
            && *old_server != normalized_next
        {
            self.reset_telemetry_for_session_change();
        }
        self.state.auth_phase = AuthPhase::Authenticating;
        self.state.auth_error = None;
        self.state.server_url = server_url.to_string();
        self.commit();
        match HttpClient::new(server_url) {
            Ok(client) => Some(client),
            Err(err) => {
                if !self.state.restoring_session {
                    self.drain_queued_auth_duplicates();
                }
                self.fail_auth(err);
                None
            }
        }
    }

    fn fail_auth(&mut self, err: HttpError) {
        let code = http_error_telemetry_code(&err);
        let detail = err.to_string();
        self.telemetry.record_error_with_context(
            TelemetryEventKind::AuthError,
            &code,
            None,
            Some(&detail),
            None,
        );
        self.save_telemetry_for_active_scope();
        self.state.auth_phase = AuthPhase::LoggedOut;
        self.state.restoring_session = false;
        self.state.auth_error = Some(detail);
        self.commit();
    }

    async fn restore_stored_session(&mut self) {
        let Some(Ok(Some(stored))) = self.startup_stored_session.take() else {
            if self.state.restoring_session {
                self.state.restoring_session = false;
                self.commit();
            }
            return;
        };
        let Some(client) = self.begin_auth(&stored.server_url) else {
            if self.state.restoring_session {
                self.state.restoring_session = false;
                self.commit();
            }
            return;
        };
        let tokens = match client.refresh_with_token(&stored.refresh_token).await {
            Ok(tokens) => tokens,
            Err(err) => {
                if err.is_unauthorized() || err.is_session_revoked() {
                    let _ = self.secret_store.delete_secret(SESSION_SECRET_KEY);
                }
                self.fail_auth(err);
                return;
            }
        };
        let rotated = StoredSession {
            server_url: authed_server_url(&client),
            user_id: stored.user_id,
            session_id: tokens.session_id,
            refresh_token: tokens.refresh_token.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec(&rotated) {
            let _ = self.secret_store.save_secret(SESSION_SECRET_KEY, &bytes);
        }
        let user = match client.get_me().await {
            Ok(user) => user,
            Err(err) => {
                if err.is_unauthorized() || err.is_session_revoked() {
                    let _ = self.secret_store.delete_secret(SESSION_SECRET_KEY);
                } else if let Some(latest) = client.tokens().await
                    && (latest.refresh_token != rotated.refresh_token
                        || latest.session_id != rotated.session_id)
                {
                    let updated = StoredSession {
                        server_url: authed_server_url(&client),
                        user_id: stored.user_id,
                        session_id: latest.session_id,
                        refresh_token: latest.refresh_token,
                    };
                    if let Ok(bytes) = serde_json::to_vec(&updated) {
                        let _ = self.secret_store.save_secret(SESSION_SECRET_KEY, &bytes);
                    }
                }
                self.fail_auth(err);
                return;
            }
        };
        let latest = client.tokens().await.unwrap_or(tokens);
        let auth = AuthResponse {
            user,
            tokens: AuthTokensDto {
                access_token: latest.access_token,
                refresh_token: latest.refresh_token,
                expires_in_secs: latest.expires_in_secs,
                session_id: latest.session_id,
            },
        };
        self.complete_auth(client, auth).await;
    }

    async fn complete_auth(&mut self, http: HttpClient, auth: AuthResponse) {
        self.bump_session_epoch();
        self.telemetry_flush_deadline = None;
        if let Some(handle) = self.ws_handle.take() {
            handle.stop();
        }
        self.ws_rx = None;
        self.session_gen = self.session_gen.wrapping_add(1);
        self.last_typing_sent.clear();
        self.screen_sources.clear();
        self.screen_audio_sources.clear();
        self.requested_link_preview_urls.clear();

        let refresh_tx = self.token_refresh_tx.clone();
        let session_epoch = self.session_epoch;
        http.set_token_refresh_hook(Some(Arc::new(move |tokens| {
            let _ = refresh_tx.send(TokenRefreshOutcome {
                session_epoch,
                tokens: tokens.clone(),
            });
        })))
        .await;

        let new_user_id = auth.user.id;
        let new_server_url_raw = authed_server_url(&http);
        let new_server_url = normalize_diagnostic_server_url(&new_server_url_raw);

        self.state.on_authenticated(
            new_server_url_raw.clone(),
            auth,
            self.secret_store.as_ref(),
            Arc::clone(&self.storage),
        );
        self.load_outbox_for_session(&new_server_url_raw, new_user_id);
        self.http = Some(http.clone());
        self.spawn_refresh_media_cache_bytes();
        self.publish_snapshot();

        let new_scope = (new_server_url.clone(), new_user_id);
        if self.active_telemetry_scope.as_ref() != Some(&new_scope) {
            self.save_telemetry_for_active_scope();
            self.telemetry.reset_for_session_change();
            self.active_telemetry_scope = Some(new_scope);
            self.telemetry
                .load_persisted_for(self.storage.as_ref(), &new_server_url, new_user_id);
        }
        set_active_diagnostic_context(Some(new_server_url), Some(new_user_id));

        self.maybe_dispatch_pending_crash_report(http.clone());
        if !self.telemetry.is_empty() {
            self.flush_telemetry();
        }

        if let Ok(users) = http.list_users().await {
            self.state.directory_users = users;
            self.state.bump_revision();
        }
        if let Ok(chats) = http.list_chats().await {
            self.state.replace_chats(chats);
            self.sync_unread_badge();
        }

        if self.is_suspended() {
            self.enter_suspend_if_needed();
        } else {
            self.spawn_ws_sync(http);
            self.maybe_spawn_outbox_drain();
            self.publish_snapshot();
        }
    }

    fn require_http(&mut self) -> Option<HttpClient> {
        if let Some(http) = self.http.clone() {
            Some(http)
        } else {
            self.state
                .set_status_banner(Some("Not authenticated".to_string()));
            self.commit();
            None
        }
    }

    async fn handle_http_failure(&mut self, context: &str, err: HttpError) {
        if err.is_session_revoked() {
            self.handle_session_revoked(err.to_string()).await;
            return;
        }
        self.state
            .set_status_banner(Some(format!("{context}: {err}")));
        self.commit();
    }

    fn insert_and_select_chat(&mut self, chat: ChatDto) {
        let chat_id = chat.id;
        self.state
            .apply_server_ws_frame(ServerWsFrame::ChatCreated {
                chat: Box::new(chat),
            });
        self.state.selected_chat_id = Some(chat_id);
        self.commit();
    }

    fn merge_messages_page(&mut self, chat_id: Uuid, page: MessagesPageResponse, older: bool) {
        let entry = self.state.messages_by_chat.entry(chat_id).or_default();
        for msg in page.messages {
            if !entry.iter().any(|m| m.id == msg.id) {
                entry.push(msg);
            }
        }
        entry.sort_by_key(|m| m.seq);
        if older {
            self.state
                .has_older_by_chat
                .insert(chat_id, page.has_more_before);
        } else {
            self.state
                .has_newer_by_chat
                .insert(chat_id, page.has_more_after);
        }
        self.commit();
    }

    fn spawn_refresh_media_cache_bytes(&mut self) {
        let Some(cache) = self.state.attachment_cache.clone() else {
            return;
        };
        let tx = self.attachment_op_tx.clone();
        let session_epoch = self.session_epoch;
        tokio::spawn(async move {
            if let Ok(bytes) = cache.total_bytes_background().await {
                let _ = tx.send(AttachmentOpOutcome::MediaCacheBytes {
                    session_epoch,
                    bytes,
                });
            }
        });
    }

    async fn clear_parts_background(&self) {
        let _ = clear_parts_storage_background(
            Arc::clone(&self.config.part_storage),
            Arc::clone(&self.storage),
        )
        .await;
    }

    fn spawn_clear_media_cache(&mut self) {
        for (_, handle) in self.in_flight_download_tasks.drain() {
            handle.abort();
        }
        for (_, (_, handle)) in self.in_flight_image_preview_tasks.drain() {
            handle.abort();
        }
        for (_, (_, handle)) in self.in_flight_image_original_tasks.drain() {
            handle.abort();
        }
        self.chat_generation = self.chat_generation.saturating_add(1);
        self.active_chat_cancel.cancel();
        self.active_chat_cancel = CancellationToken::new();
        self.image_preview_retries.clear();
        self.image_preview_attempts.clear();
        self.transient_failed_image_originals.clear();

        let mut state_changed = false;
        for att_id in self
            .in_flight_attachments
            .drain()
            .chain(self.in_flight_image_previews.drain())
            .chain(self.in_flight_image_originals.drain())
        {
            if matches!(
                self.state.attachment_states.get(&att_id),
                Some(AttachmentLoadState::Loading { .. })
            ) {
                self.state
                    .attachment_states
                    .insert(att_id, AttachmentLoadState::Idle);
                state_changed = true;
            }
        }
        if state_changed {
            self.commit();
        }
        let cache = self.state.attachment_cache.clone();
        let part_storage = Arc::clone(&self.config.part_storage);
        let storage = Arc::clone(&self.storage);
        let tx = self.attachment_op_tx.clone();
        let session_epoch = self.session_epoch;
        tokio::spawn(async move {
            let cache_res = match cache {
                Some(cache) => cache
                    .clear_contents_background()
                    .await
                    .map_err(|e| e.to_string()),
                None => Ok(()),
            };
            let parts_res = clear_parts_storage_background(part_storage, storage)
                .await
                .map_err(|e| e.to_string());
            let result = cache_res.and(parts_res);
            let _ = tx.send(AttachmentOpOutcome::MediaCacheCleared {
                session_epoch,
                result,
            });
        });
    }

    fn lookup_attachment_sha256(&self, attachment_id: Uuid) -> Option<String> {
        if let Some(sha) = self
            .state
            .pending_uploads
            .iter()
            .find(|att| att.id == attachment_id)
            .and_then(|att| att.sha256.as_deref())
            .map(str::trim)
            .filter(|sha| !sha.is_empty())
        {
            return Some(sha.to_string());
        }
        self.state
            .messages_by_chat
            .values()
            .flat_map(|msgs| msgs.iter())
            .flat_map(|msg| msg.attachments.iter())
            .find(|att| att.id == attachment_id)
            .and_then(|att| att.sha256.as_deref())
            .map(str::trim)
            .filter(|sha| !sha.is_empty())
            .map(ToString::to_string)
    }

    fn spawn_load_attachment(
        &mut self,
        http: HttpClient,
        attachment_id: Uuid,
        save_path: Option<String>,
    ) {
        if !self.in_flight_attachments.insert(attachment_id) {
            return;
        }
        self.state.attachment_states.insert(
            attachment_id,
            AttachmentLoadState::Loading { progress_pct: None },
        );
        self.commit();

        let task_id = self.next_attachment_task_id;
        self.next_attachment_task_id = self.next_attachment_task_id.wrapping_add(1);
        let tx = self.attachment_op_tx.clone();
        let progress_tx = tx.clone();
        let session_epoch = self.session_epoch;
        let epoch_rx = self.session_epoch_tx.subscribe();
        let session_cancel = Arc::clone(&self.session_cancel);
        let storage = Arc::clone(&self.storage);
        let part_storage = Arc::clone(&self.config.part_storage);
        let cache = self.state.attachment_cache.clone();
        let expected_sha256 = self.lookup_attachment_sha256(attachment_id);

        let handle = tokio::spawn(async move {
            let Some((result, cache_total_bytes)) =
                execute_streamed_download(StreamedDownloadRequest {
                    http,
                    storage,
                    part_storage,
                    cache,
                    attachment_id,
                    expected_sha256,
                    save_path,
                    session_epoch,
                    epoch_rx,
                    session_cancel,
                    progress_tx,
                })
                .await
            else {
                return;
            };
            let _ = tx.send(AttachmentOpOutcome::Download {
                session_epoch,
                task_id,
                attachment_id,
                result,
                cache_total_bytes,
            });
        });

        self.in_flight_download_tasks
            .insert(task_id, handle.abort_handle());
    }

    async fn handle_attachment_op_outcome(&mut self, outcome: AttachmentOpOutcome) {
        match outcome {
            AttachmentOpOutcome::UploadFromPath {
                session_epoch,
                task_id,
                result,
            } => {
                self.in_flight_upload_tasks.remove(&task_id);
                if session_epoch != self.session_epoch {
                    return;
                }
                match result {
                    Ok(attachment) => {
                        self.state.pending_uploads.push(attachment);
                        self.commit();
                    }
                    Err(err) => {
                        if !err.is_session_revoked() {
                            let code = http_error_telemetry_code(&err);
                            self.telemetry
                                .record_error(TelemetryEventKind::UploadError, &code);
                            self.flush_telemetry();
                        }
                        self.handle_http_failure("Failed to upload attachment", err)
                            .await;
                    }
                }
            }
            AttachmentOpOutcome::DownloadProgress {
                session_epoch,
                attachment_id,
                progress_pct,
            } => {
                if session_epoch != self.session_epoch {
                    return;
                }
                if matches!(
                    self.state.attachment_states.get(&attachment_id),
                    Some(AttachmentLoadState::Loading {
                        progress_pct: current
                    }) if *current != Some(progress_pct)
                ) {
                    self.state.attachment_states.insert(
                        attachment_id,
                        AttachmentLoadState::Loading {
                            progress_pct: Some(progress_pct),
                        },
                    );
                    self.commit();
                }
            }
            AttachmentOpOutcome::Download {
                session_epoch,
                task_id,
                attachment_id,
                result,
                cache_total_bytes,
            } => {
                self.in_flight_download_tasks.remove(&task_id);
                if session_epoch != self.session_epoch {
                    return;
                }
                self.in_flight_attachments.remove(&attachment_id);
                if let Some(total) = cache_total_bytes {
                    self.state.media_cache_bytes = total;
                }
                let next = match result {
                    Ok(dl) => AttachmentLoadState::Ready {
                        local_path: dl.local_path,
                    },
                    Err(err) => AttachmentLoadState::Failed(err),
                };
                self.state.attachment_states.insert(attachment_id, next);
                self.commit();
            }
            AttachmentOpOutcome::MediaCacheBytes {
                session_epoch,
                bytes,
            } => {
                if session_epoch != self.session_epoch {
                    return;
                }
                self.state.media_cache_bytes = bytes;
                self.commit();
            }
            AttachmentOpOutcome::MediaCacheCleared {
                session_epoch,
                result,
            } => {
                if session_epoch != self.session_epoch {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.state.media_cache_bytes = 0;
                    }
                    Err(err) => {
                        self.state
                            .set_status_banner(Some(format!("Failed to clear media cache: {err}")));
                    }
                }
                self.commit();
            }
        }
    }

    async fn handle_logout(&mut self) {
        let aborted_uploads = self.drain_and_abort_in_flight_uploads();
        self.bump_session_epoch();
        self.clear_outbox_for_session();
        self.telemetry_flush_deadline = None;
        if let Some(handle) = self.ws_handle.take() {
            handle.stop();
        }
        self.ws_rx = None;
        self.session_gen = self.session_gen.wrapping_add(1);
        self.last_typing_sent.clear();
        self.requested_link_preview_urls.clear();
        self.screen_sources.clear();
        self.screen_audio_sources.clear();

        if let Some(http) = self.http.take() {
            let (prev_call_id, last_quality) = self.capture_call_telemetry_state();
            let left_call_id = self
                .call_fsm
                .leave_call_local(
                    self.media.as_ref(),
                    self.notifications.as_ref(),
                    &mut self.state,
                )
                .await;
            if let Some(old_call_id) = prev_call_id
                && self.state.active_call.is_none()
            {
                self.telemetry.record_call_ended_with_context(
                    last_quality.rtt_ms,
                    last_quality.jitter_ms,
                    last_quality.rtt_ms.map(|_| last_quality.loss_pct),
                    Some(old_call_id),
                    None,
                );
            }
            let telemetry_batch = self.telemetry.take_batch();
            let telemetry_gen = telemetry_batch.as_ref().map(|(g, _)| *g);
            let tail_outcome = tokio::time::timeout(LOGOUT_NETWORK_BUDGET, async {
                if !aborted_uploads.is_empty() {
                    let mut abort_set = tokio::task::JoinSet::new();
                    for active in aborted_uploads {
                        abort_set.spawn(async move {
                            let _ = tokio::time::timeout(
                                RESUMABLE_UPLOAD_ABORT_TIMEOUT,
                                active.http.abort_resumable_upload(active.upload_id),
                            )
                            .await;
                        });
                    }
                    while abort_set.join_next().await.is_some() {}
                }
                if let Some(call_id) = left_call_id {
                    let _ = http.leave_call(call_id).await;
                }
                let batch_res = if let Some((generation, events)) = telemetry_batch {
                    let batch = TelemetryBatchRequest { events };
                    Some((generation, http.send_telemetry_batch(&batch).await))
                } else {
                    None
                };
                let _ = http.logout().await;
                batch_res
            })
            .await;

            match tail_outcome {
                Ok(Some((generation, Ok(_)))) => {
                    let _ = self.telemetry.on_batch_sent(generation);
                }
                Ok(Some((generation, Err(err)))) => {
                    tracing::debug!(error = %err, "failed to flush telemetry batch on logout");
                    let _ = self
                        .telemetry
                        .requeue_failed_batch(generation, !is_permanent_ingest_error(&err));
                }
                Ok(None) => {}
                Err(_) => {
                    tracing::debug!("timed out during logout network tail");
                    if let Some(generation) = telemetry_gen {
                        let _ = self.telemetry.requeue_failed_batch(generation, true);
                    }
                    http.clear_tokens().await;
                }
            }
        } else if !aborted_uploads.is_empty() {
            Self::spawn_abort_resumable_uploads(aborted_uploads);
        }

        self.reset_telemetry_for_session_change();
        self.reset_call_telemetry_runtime_state();
        self.pending_audio_input_rollback = None;
        self.pending_audio_output_rollback = None;
        self.call_fsm
            .force_reset(
                self.media.as_ref(),
                self.notifications.as_ref(),
                &mut self.state,
            )
            .await;
        self.on_call_ended_network_mode();
        let cache_to_clear = self.state.attachment_cache.take();
        self.clear_outbox_for_session();
        self.state.clear_local_session(self.secret_store.as_ref());
        if let Some(cache) = cache_to_clear {
            let _ = cache.clear_background().await;
        }
        self.clear_parts_background().await;
        self.last_unread_badge = Some(0);
        self.notifications.set_unread_badge(0);
        self.enter_suspend_if_needed();
        self.publish_snapshot();
    }

    fn handle_token_refresh_outcome(&mut self, outcome: TokenRefreshOutcome) {
        if outcome.session_epoch != self.session_epoch {
            return;
        }
        if let Some(http) = self.http.as_ref() {
            self.state.server_url = authed_server_url(http);
            self.state
                .on_tokens_refreshed(&outcome.tokens, self.secret_store.as_ref());
            self.publish_snapshot();
        }
    }

    async fn finish_auth(&mut self, client: HttpClient, res: Result<AuthResponse, HttpError>) {
        self.drain_queued_auth_duplicates();
        match res {
            Ok(auth) => self.complete_auth(client, auth).await,
            Err(err) => self.fail_auth(err),
        }
    }

    async fn load_messages_page(&mut self, http: &HttpClient, chat_id: Uuid, older: bool) {
        let msgs = self.state.messages_by_chat.get(&chat_id);
        let q = MessagesQuery {
            before_seq: older
                .then(|| msgs.and_then(|m| m.first()).map(|m| m.seq))
                .flatten(),
            after_seq: (!older)
                .then(|| msgs.and_then(|m| m.last()).map(|m| m.seq))
                .flatten(),
            limit: Some(50),
            ..Default::default()
        };
        match http.get_messages(chat_id, &q).await {
            Ok(page) => self.merge_messages_page(chat_id, page, older),
            Err(err) => {
                let ctx = if older {
                    "Failed to load older messages"
                } else {
                    "Failed to load newer messages"
                };
                self.handle_http_failure(ctx, err).await;
            }
        }
    }

    async fn jump_to_latest(&mut self, http: &HttpClient, chat_id: Uuid) {
        let has_newer = self
            .state
            .has_newer_by_chat
            .get(&chat_id)
            .copied()
            .unwrap_or(false);
        if !has_newer
            && self.state.around_seq.is_none()
            && self.state.history_loaded_chats.contains(&chat_id)
        {
            return;
        }
        self.state.around_seq = None;
        let q = MessagesQuery {
            limit: Some(50),
            ..Default::default()
        };
        match http.get_messages(chat_id, &q).await {
            Ok(page) => {
                self.state.replace_chat_messages(chat_id, page);
                self.commit();
            }
            Err(err) => {
                self.handle_http_failure("Failed to jump to latest messages", err)
                    .await;
            }
        }
    }

    async fn mark_chat_read(&mut self, http: &HttpClient, chat_id: Uuid, last_read_seq: i64) {
        match http
            .mark_read(chat_id, &MarkReadRequest { last_read_seq })
            .await
        {
            Ok(resp) => {
                if let Some(chat) = self.state.chats.get_mut(&chat_id) {
                    chat.last_read_seq = chat.last_read_seq.max(resp.last_read_seq);
                    chat.unread_count = resp.unread_count;
                }
                self.sync_unread_badge();
                self.commit();
            }
            Err(err) => self.handle_http_failure("Failed to mark read", err).await,
        }
    }

    async fn handle_attachment_upload_outcome(&mut self, result: Result<AttachmentDto, HttpError>) {
        match result {
            Ok(attachment) => {
                self.state.pending_uploads.push(attachment);
                self.commit();
            }
            Err(err) => {
                if !err.is_session_revoked() {
                    let code = http_error_telemetry_code(&err);
                    self.telemetry
                        .record_error(TelemetryEventKind::UploadError, &code);
                    self.flush_telemetry();
                }
                self.handle_http_failure("Failed to upload attachment", err)
                    .await;
            }
        }
    }

    async fn update_admin_user(
        &mut self,
        http: &HttpClient,
        user_id: Uuid,
        req: UpdateAdminUserRequest,
        ctx: &str,
    ) {
        match http.admin_update_user(user_id, &req).await {
            Ok(updated) => {
                if let Some(u) = self.state.admin_users.iter_mut().find(|u| u.id == user_id) {
                    *u = updated;
                }
                self.commit();
            }
            Err(err) => self.handle_http_failure(ctx, err).await,
        }
    }

    // -----------------------------------------------------------------------
    // CoreCommand dispatch
    // -----------------------------------------------------------------------

    async fn handle_command(
        &mut self,
        command: CoreCommand,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) {
        match command {
            CoreCommand::ProbeServerInfo { server_url } => {
                self.cancel_background_startup_checks();
                if self.state.auth_phase == AuthPhase::Authenticated {
                    return;
                }
                self.state.server_url = server_url.clone();
                self.state.auth_error = None;
                match HttpClient::new(&server_url) {
                    Ok(client) => match client.server_info().await {
                        Ok(info) => {
                            self.state.server_info = Some(info);
                            if let Ok(ready) = client.readyz().await {
                                self.state.livekit_degraded = ready.livekit != DependencyStatus::Ok;
                            }
                        }
                        Err(err) => self.state.auth_error = Some(err.to_string()),
                    },
                    Err(err) => self.state.auth_error = Some(err.to_string()),
                }
                self.commit();
            }
            CoreCommand::Register {
                server_url,
                username,
                display_name,
                password,
                invite_code,
            } => {
                if let Some(client) = self.begin_pre_login_auth(&server_url, shutdown_rx).await {
                    let req = RegisterRequest {
                        username,
                        display_name,
                        password,
                        device_label: self.config.device_label.clone(),
                        invite_code,
                    };
                    let res = client.register(&req).await;
                    self.finish_auth(client, res).await;
                }
            }
            CoreCommand::Login {
                server_url,
                username,
                password,
            } => {
                if let Some(client) = self.begin_pre_login_auth(&server_url, shutdown_rx).await {
                    let req = LoginRequest {
                        username,
                        password,
                        device_label: self.config.device_label.clone(),
                    };
                    let res = client.login(&req).await;
                    self.finish_auth(client, res).await;
                }
            }
            CoreCommand::GuestLogin {
                server_url,
                display_name,
                invite_code,
            } => {
                if let Some(client) = self.begin_pre_login_auth(&server_url, shutdown_rx).await {
                    let req = GuestLoginRequest {
                        display_name,
                        device_label: self.config.device_label.clone(),
                        invite_code,
                    };
                    let res = client.guest_login(&req).await;
                    self.finish_auth(client, res).await;
                }
            }
            CoreCommand::Logout => {
                self.handle_logout().await;
            }
            CoreCommand::SetWindowFocused(focused) => {
                self.window_focused = focused;
                self.sync_ws_ping_cadence();
            }
            CoreCommand::ClearAroundSeq => {
                if self.state.around_seq.is_some() {
                    self.state.around_seq = None;
                    self.commit();
                }
            }
            CoreCommand::UpdateClientSettings(settings) => {
                let mut settings = *settings;
                sanitize_settings(&mut settings);
                if let (
                    VoiceMode::PushToTalk {
                        active: live_active,
                    },
                    VoiceMode::PushToTalk { .. },
                ) = (self.state.settings.voice_mode, settings.voice_mode)
                {
                    settings.voice_mode = VoiceMode::PushToTalk {
                        active: live_active,
                    };
                }
                let vad_changed = (settings.vad_threshold - self.state.settings.vad_threshold)
                    .abs()
                    > f32::EPSILON;
                let voice_mode_kind_changed = matches!(
                    (&self.state.settings.voice_mode, &settings.voice_mode),
                    (VoiceMode::Vad { .. }, VoiceMode::PushToTalk { .. })
                        | (VoiceMode::PushToTalk { .. }, VoiceMode::Vad { .. })
                );
                let mic_gain_changed =
                    (settings.mic_gain - self.state.settings.mic_gain).abs() > f32::EPSILON;
                let _ = self.media.set_voice_mode(settings.voice_mode);
                let _ = self.media.set_input_gain(settings.mic_gain);
                let _ = self
                    .media
                    .set_master_output_volume(settings.master_output_volume);
                let _ = self
                    .media
                    .set_ai_noise_suppression(settings.ai_noise_suppression);
                let mut audio_devices_changed = false;
                if settings.selected_audio_input != self.state.settings.selected_audio_input {
                    match self
                        .media
                        .set_audio_input(settings.selected_audio_input.clone())
                    {
                        Ok(()) => {
                            record_pending_rollback(
                                &mut self.pending_audio_input_rollback,
                                &self.state.settings.selected_audio_input,
                                &settings.selected_audio_input,
                            );
                            audio_devices_changed = true;
                        }
                        Err(err) => {
                            self.state.set_status_banner(Some(format!(
                                "Failed to switch audio input: {err}"
                            )));
                            settings.selected_audio_input =
                                self.state.settings.selected_audio_input.clone();
                        }
                    }
                }
                if settings.selected_audio_output != self.state.settings.selected_audio_output {
                    match self
                        .media
                        .set_audio_output(settings.selected_audio_output.clone())
                    {
                        Ok(()) => {
                            record_pending_rollback(
                                &mut self.pending_audio_output_rollback,
                                &self.state.settings.selected_audio_output,
                                &settings.selected_audio_output,
                            );
                            audio_devices_changed = true;
                        }
                        Err(err) => {
                            self.state.set_status_banner(Some(format!(
                                "Failed to switch audio output: {err}"
                            )));
                            settings.selected_audio_output =
                                self.state.settings.selected_audio_output.clone();
                        }
                    }
                }
                let my_id = self.state.me.as_ref().map(|u| u.id);
                for (&peer_id, &gain) in &settings.peer_volumes {
                    if my_id != Some(peer_id) {
                        let _ = self.media.set_peer_volume(peer_id, gain);
                    }
                }
                for &removed_peer_id in self.state.settings.screen_volumes.keys() {
                    if !settings.screen_volumes.contains_key(&removed_peer_id) {
                        let _ = self
                            .media
                            .set_screen_share_volume(removed_peer_id, DEFAULT_PEER_VOLUME);
                    }
                }
                for (&peer_id, &gain) in &settings.screen_volumes {
                    let _ = self.media.set_screen_share_volume(peer_id, gain);
                }
                if let Some(active) = self.state.active_call.as_mut() {
                    for participant in &mut active.participants {
                        if let Some(&gain) = settings.peer_volumes.get(&participant.user_id) {
                            participant.local_volume = gain;
                        }
                        if let Some(&gain) = settings.screen_volumes.get(&participant.user_id) {
                            participant.screen_local_volume = gain;
                        } else if self
                            .state
                            .settings
                            .screen_volumes
                            .contains_key(&participant.user_id)
                        {
                            participant.screen_local_volume = DEFAULT_PEER_VOLUME;
                        }
                    }
                }
                let prev_telemetry_enabled = self.state.settings.telemetry_enabled;
                self.telemetry.set_enabled(settings.telemetry_enabled);
                if !settings.telemetry_enabled {
                    self.telemetry_flush_deadline = None;
                    self.save_telemetry_for_active_scope();
                }
                self.state.settings = settings;
                if !prev_telemetry_enabled
                    && self.state.settings.telemetry_enabled
                    && self.state.auth_phase == AuthPhase::Authenticated
                    && let Some(http) = self.http.clone()
                {
                    if let Some((server_url, user_id)) = self.active_telemetry_scope.clone() {
                        self.telemetry.load_persisted_for(
                            self.storage.as_ref(),
                            &server_url,
                            user_id,
                        );
                    }
                    self.maybe_dispatch_pending_crash_report(http);
                    if !self.telemetry.is_empty() {
                        self.flush_telemetry();
                    }
                }
                self.state
                    .refresh_active_call_participant_telemetry(Instant::now());
                if audio_devices_changed && self.state.mic_test_active {
                    self.restart_mic_test_loopback();
                }
                if vad_changed || mic_gain_changed || voice_mode_kind_changed {
                    self.maybe_send_peer_telemetry(true);
                }
                self.persist_settings();
                self.commit();
            }
            CoreCommand::SelectChat { chat_id } => {
                if self.state.selected_chat_id != chat_id {
                    if self.state.selected_chat_id.is_some() {
                        self.on_chat_switched_for_previews();
                    }
                    self.state.selected_chat_id = chat_id;
                    self.state.search_results.clear();
                    self.state.around_seq = None;
                    if let Some(id) = chat_id
                        && let Some(msgs) = self.state.messages_by_chat.get(&id)
                    {
                        let att_ids: HashSet<Uuid> = msgs
                            .iter()
                            .flat_map(|m| m.attachments.iter().map(|a| a.id))
                            .collect();
                        self.state.attachment_states.retain(|att_id, st| {
                            !(att_ids.contains(att_id)
                                && matches!(st, AttachmentLoadState::Failed(_)))
                        });
                    }
                    self.commit();
                }
                if let Some(id) = chat_id
                    && let Some(http) = self.http.clone()
                {
                    if !self.state.history_loaded_chats.contains(&id) {
                        let query = MessagesQuery {
                            limit: Some(self.current_resync_limit()),
                            ..Default::default()
                        };
                        match http.get_messages(id, &query).await {
                            Ok(page) => {
                                self.state.replace_chat_messages(id, page);
                                self.reconcile_outbox_after_resync(id);
                                self.publish_snapshot();
                            }
                            Err(err) => {
                                self.handle_http_failure("Failed to load messages", err)
                                    .await;
                                return;
                            }
                        }
                    }
                    let mark_read_target = self.state.chats.get(&id).and_then(|chat| {
                        let last_loaded_seq = self
                            .state
                            .messages_by_chat
                            .get(&id)
                            .and_then(|msgs| msgs.last())
                            .map_or(0, |m| m.seq);
                        let target_seq = chat.last_msg_seq.max(last_loaded_seq);
                        (chat.unread_count > 0 && target_seq > 0).then_some(target_seq)
                    });
                    if let Some(target_seq) = mark_read_target {
                        self.mark_chat_read(&http, id, target_seq).await;
                    }
                }
            }
            cmd @ (CoreCommand::StartCall { .. }
            | CoreCommand::AcceptCall { .. }
            | CoreCommand::DeclineCall { .. }
            | CoreCommand::JoinCall { .. }
            | CoreCommand::LeaveCall
            | CoreCommand::SetMuted(_)
            | CoreCommand::SetDeafened(_)
            | CoreCommand::SetCameraEnabled(_)
            | CoreCommand::SetVoiceMode(_)
            | CoreCommand::SetVadThreshold(_)
            | CoreCommand::SetPttActive(_)
            | CoreCommand::SetMicGain(_)
            | CoreCommand::SetMasterOutputVolume(_)
            | CoreCommand::SetPeerVolume { .. }
            | CoreCommand::StartScreenShare(_)
            | CoreCommand::UpdateScreenShare { .. }
            | CoreCommand::StopScreenShare
            | CoreCommand::DismissScreenAudioWarning
            | CoreCommand::SetScreenShareVolume { .. }
            | CoreCommand::ForcePttRelease) => {
                let (prev_call_id, last_quality) = self.capture_call_telemetry_state();
                let http = self.http.clone();
                let is_start_screen_share = matches!(cmd, CoreCommand::StartScreenShare(_));
                let is_stop_screen_share = matches!(cmd, CoreCommand::StopScreenShare);
                let notify_peer_telemetry = matches!(
                    cmd,
                    CoreCommand::SetVoiceMode(_)
                        | CoreCommand::SetVadThreshold(_)
                        | CoreCommand::SetMicGain(_)
                ) || matches!(
                    cmd,
                    CoreCommand::SetPeerVolume { user_id, .. }
                        if self.state.me.as_ref().is_some_and(|me| me.id == user_id)
                );
                let is_duplicate_active_call = match (&cmd, self.state.active_call.as_ref()) {
                    (CoreCommand::StartCall { chat_id, .. }, Some(active)) => {
                        active.chat_id == *chat_id
                    }
                    (
                        CoreCommand::AcceptCall { call_id, .. }
                        | CoreCommand::JoinCall { call_id, .. },
                        Some(active),
                    ) => active.call_id == *call_id,
                    _ => false,
                };
                let is_call_start_cmd = http.is_some()
                    && !is_duplicate_active_call
                    && matches!(
                        cmd,
                        CoreCommand::StartCall { .. }
                            | CoreCommand::AcceptCall { .. }
                            | CoreCommand::JoinCall { .. }
                    );
                if http.is_some()
                    && !is_duplicate_active_call
                    && let CoreCommand::StartCall { with_video, .. }
                    | CoreCommand::AcceptCall { with_video, .. }
                    | CoreCommand::JoinCall { with_video, .. } = &cmd
                {
                    self.on_call_starting_network_mode(*with_video);
                }
                if let CoreCommand::SetCameraEnabled(enabled) = &cmd {
                    self.survival_arbiter.set_local_camera_wanted(*enabled);
                }
                if matches!(cmd, CoreCommand::LeaveCall) {
                    self.on_call_ended_network_mode();
                    self.pending_audio_input_rollback = None;
                    self.pending_audio_output_rollback = None;
                    if !self.screen_sources.is_empty() || !self.screen_audio_sources.is_empty() {
                        self.screen_sources.clear();
                        self.screen_audio_sources.clear();
                        self.devices_dirty = true;
                    }
                }
                if is_stop_screen_share {
                    self.screen_telemetry.reset();
                }
                let notif: &dyn NotificationSink = if self.should_mute_ringtone() {
                    &self.muted_notifications
                } else {
                    self.notifications.as_ref()
                };
                let should_persist = self
                    .call_fsm
                    .dispatch_command(
                        cmd,
                        http.as_ref(),
                        self.media.as_ref(),
                        notif,
                        &mut self.state,
                    )
                    .await;
                if is_start_screen_share
                    && self
                        .state
                        .active_call
                        .as_ref()
                        .is_some_and(|c| c.local_screen_share.is_none())
                {
                    let code = screen_share_failed_code();
                    tracing::warn!(
                        call_id = ?prev_call_id,
                        code,
                        "local screen share failed to start"
                    );
                    if self.state.auth_phase == AuthPhase::Authenticated && self.http.is_some() {
                        self.record_rtc_error(
                            code,
                            prev_call_id,
                            Some("screen share start failed"),
                            None,
                        );
                    }
                }
                self.finish_call_telemetry_if_ended(prev_call_id, &last_quality);
                if (prev_call_id.is_some() || is_call_start_cmd) && self.state.active_call.is_none()
                {
                    self.on_call_ended_network_mode();
                }
                if should_persist {
                    self.persist_settings();
                }
                if notify_peer_telemetry {
                    self.maybe_send_peer_telemetry(true);
                }
                self.sync_ws_ping_cadence();
                self.enter_suspend_if_needed();
                self.publish_snapshot();
            }
            CoreCommand::RefreshScreenSources => {
                if self.state.active_call.is_some() {
                    if let Err(err) = self.media.refresh_screen_sources() {
                        self.state.set_status_banner(Some(format!(
                            "Failed to refresh screen sources: {err}"
                        )));
                        self.commit();
                    }
                } else {
                    self.screen_sources.clear();
                    self.screen_audio_sources.clear();
                    self.commit();
                }
            }
            CoreCommand::UpdateGlobalHotkeyStatus(status) => {
                if self.global_hotkey_status != status {
                    self.global_hotkey_status = status;
                    self.commit();
                }
            }
            CoreCommand::RefreshDevices => {
                if let Ok(inputs) = self.media.list_audio_inputs() {
                    self.audio_inputs = inputs;
                }
                if let Ok(outputs) = self.media.list_audio_outputs() {
                    self.audio_outputs = outputs;
                }
                if let Ok(cameras) = self.media.list_cameras() {
                    self.cameras = cameras;
                }
                self.devices_dirty = true;
                self.commit();
            }
            CoreCommand::SelectDevices {
                audio_in,
                audio_out,
                camera,
            } => {
                let mut audio_devices_changed = false;
                let audio_in_changed = audio_in != self.state.settings.selected_audio_input;
                if audio_in_changed {
                    match self.media.set_audio_input(audio_in.clone()) {
                        Ok(()) => {
                            record_pending_rollback(
                                &mut self.pending_audio_input_rollback,
                                &self.state.settings.selected_audio_input,
                                &audio_in,
                            );
                            self.state.settings.selected_audio_input = audio_in;
                            audio_devices_changed = true;
                        }
                        Err(err) => {
                            self.state.set_status_banner(Some(format!(
                                "Failed to switch audio input: {err}"
                            )));
                        }
                    }
                }
                if audio_out != self.state.settings.selected_audio_output
                    || (self.state.active_audio_output.is_some()
                        && audio_out != self.state.active_audio_output
                        && !audio_in_changed
                        && camera == self.state.settings.selected_camera)
                {
                    match self.media.set_audio_output(audio_out.clone()) {
                        Ok(()) => {
                            record_pending_rollback(
                                &mut self.pending_audio_output_rollback,
                                &self.state.settings.selected_audio_output,
                                &audio_out,
                            );
                            self.state.settings.selected_audio_output = audio_out;
                            audio_devices_changed = true;
                        }
                        Err(err) => {
                            self.state.set_status_banner(Some(format!(
                                "Failed to switch audio output: {err}"
                            )));
                        }
                    }
                }
                if camera != self.state.settings.selected_camera {
                    let call_camera_active = self
                        .state
                        .active_call
                        .as_ref()
                        .is_some_and(|call| call.camera_on);
                    if call_camera_active {
                        match self.media.set_camera_enabled(true, camera.clone()) {
                            Ok(()) => {
                                self.state.settings.selected_camera = camera;
                            }
                            Err(err) => {
                                self.state.set_status_banner(Some(format!(
                                    "Failed to switch camera: {err}"
                                )));
                            }
                        }
                    } else {
                        self.state.settings.selected_camera = camera;
                    }
                }
                if audio_devices_changed && self.state.mic_test_active {
                    self.restart_mic_test_loopback();
                }
                self.persist_settings();
                self.commit();
            }
            CoreCommand::SetMicTest(active) => {
                let res = if active {
                    let _ = self.media.set_input_gain(self.state.effective_mic_gain());
                    let _ = self.media.set_master_output_volume(sanitize_audio_gain(
                        self.state.settings.master_output_volume,
                    ));
                    self.media.start_mic_test_loopback(
                        self.state.settings.selected_audio_input.clone(),
                        self.state.settings.selected_audio_output.clone(),
                    )
                } else {
                    self.media.stop_mic_test()
                };
                match res {
                    Ok(()) => self.state.mic_test_active = active,
                    Err(err) => {
                        self.state
                            .set_status_banner(Some(format!("Mic test failed: {err}")));
                    }
                }
                self.commit();
            }
            CoreCommand::SetCameraPreview(active) => {
                let res = if active {
                    self.media
                        .start_camera_preview(self.state.settings.selected_camera.clone())
                } else {
                    self.media.stop_camera_preview()
                };
                match res {
                    Ok(()) => self.state.camera_preview_active = active,
                    Err(err) => {
                        self.state
                            .set_status_banner(Some(format!("Camera preview failed: {err}")));
                    }
                }
                self.commit();
            }
            CoreCommand::StartUpdateDownload => self.handle_start_update_download(),
            CoreCommand::CancelUpdateDownload => self.handle_cancel_update_download(),
            CoreCommand::RetryUpdate => self.handle_retry_update(shutdown_rx).await,
            CoreCommand::DismissUpdate => self.handle_dismiss_update(),
            CoreCommand::SendDiagnosticLog {
                summary,
                log_excerpt,
            } => self.handle_send_diagnostic_log(summary, log_excerpt),
            CoreCommand::RequestLinkPreviews { urls } => {
                let Some(http) = self.http.clone() else {
                    return;
                };
                if http.tokens().await.is_none() {
                    return;
                }
                let mut to_fetch = Vec::new();
                let mut batch_seen = HashSet::new();
                for url in urls {
                    if self.requested_link_preview_urls.contains(&url)
                        || self.state.link_previews.contains_key(&url)
                        || !batch_seen.insert(url.clone())
                    {
                        continue;
                    }
                    to_fetch.push(url);
                }
                if to_fetch.is_empty() {
                    return;
                }
                if self
                    .requested_link_preview_urls
                    .len()
                    .saturating_add(to_fetch.len())
                    > MAX_TRACKED_LINK_PREVIEW_URLS
                {
                    self.requested_link_preview_urls.clear();
                }
                for url in &to_fetch {
                    self.requested_link_preview_urls.insert(url.clone());
                }
                let session_gen = self.session_gen;
                for chunk in to_fetch.chunks(LINK_PREVIEW_BATCH_SIZE) {
                    let chunk_urls = chunk.to_vec();
                    let http = http.clone();
                    let tx = self.link_preview_tx.clone();
                    tokio::spawn(async move {
                        match http.fetch_link_previews(chunk_urls.clone()).await {
                            Ok(previews) => {
                                let _ = tx.send((session_gen, chunk_urls, Ok(previews)));
                            }
                            Err(err) => {
                                tracing::debug!(error = %err, "link preview fetch failed");
                                let _ = tx.send((session_gen, chunk_urls, Err(())));
                            }
                        }
                    });
                }
            }
            CoreCommand::SetAppForeground(foreground) => {
                self.handle_set_app_foreground(foreground);
            }
            CoreCommand::NetworkChanged {
                force_reconnect,
                transport,
            } => {
                self.handle_network_changed(force_reconnect, transport);
            }
            CoreCommand::SetNetworkModePreference(pref) => {
                self.handle_set_network_mode_preference(pref);
            }
            CoreCommand::SetScreenShareAudioOverride(enabled) => {
                self.handle_set_screen_audio_override(enabled);
            }
            CoreCommand::SetHwH264Disabled(disabled) => {
                self.handle_set_hw_h264_disabled(disabled);
            }
            CoreCommand::UploadAttachmentFromPath {
                chat_id,
                path,
                filename,
                mime_type,
                mode,
                delete_source,
            } => {
                self.spawn_upload_attachment_from_path_lowbw(
                    chat_id,
                    path,
                    filename,
                    mime_type,
                    mode,
                    delete_source,
                );
            }
            CoreCommand::TrimMemory {
                level,
                pinned_image_ids,
                pinned_avatar_ids,
            } => {
                self.state
                    .trim_memory(level, &pinned_image_ids, &pinned_avatar_ids);
                self.commit();
            }
            CoreCommand::ClearMediaCache => {
                self.spawn_clear_media_cache();
            }
            CoreCommand::RemovePendingUpload { attachment_id } => {
                if self.state.remove_pending_upload(attachment_id) {
                    self.commit();
                }
            }
            CoreCommand::CancelImagePreview { attachment_id } => {
                self.cancel_image_preview_lowbw(attachment_id);
            }
            authed => {
                let Some(http) = self.require_http() else {
                    return;
                };
                self.handle_authed_command(http, authed).await;
            }
        }
    }

    async fn handle_authed_command(&mut self, http: HttpClient, command: CoreCommand) {
        match command {
            CoreCommand::UpgradeGuest {
                username,
                password,
                display_name,
            } => {
                let req = UpgradeGuestRequest {
                    username,
                    password,
                    display_name,
                };
                match http.upgrade_guest(&req).await {
                    Ok(user) => {
                        self.state.apply_me_updated(user);
                        self.publish_snapshot();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to upgrade guest", err)
                            .await
                    }
                }
            }
            CoreCommand::UpdateProfile { display_name } => {
                match http
                    .update_profile(&UpdateProfileRequest { display_name })
                    .await
                {
                    Ok(user) => {
                        self.state.apply_me_updated(user);
                        self.publish_snapshot();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to update profile", err)
                            .await
                    }
                }
            }
            CoreCommand::LoadUsers => match http.list_users().await {
                Ok(users) => {
                    self.state.directory_users = users;
                    self.commit();
                }
                Err(err) => self.handle_http_failure("Failed to load users", err).await,
            },
            CoreCommand::CreateDm { peer_user_id } => {
                match http.create_dm(&CreateDmRequest { peer_user_id }).await {
                    Ok(chat) => self.insert_and_select_chat(chat),
                    Err(err) => self.handle_http_failure("Failed to create DM", err).await,
                }
            }
            CoreCommand::CreateGroup { title, member_ids } => {
                match http
                    .create_group(&CreateGroupRequest { title, member_ids })
                    .await
                {
                    Ok(chat) => self.insert_and_select_chat(chat),
                    Err(err) => {
                        self.handle_http_failure("Failed to create group", err)
                            .await
                    }
                }
            }
            CoreCommand::RenameGroup { chat_id, title } => {
                match http
                    .update_chat(chat_id, &UpdateChatRequest { title })
                    .await
                {
                    Ok(chat) => {
                        if let Some(summary) = self.state.chats.get_mut(&chat_id) {
                            summary.raw_title = chat.title.clone();
                            if let Some(t) = chat.title {
                                summary.title = t;
                            }
                        }
                        self.commit();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to rename group", err)
                            .await
                    }
                }
            }
            CoreCommand::AddMember { chat_id, user_id } => {
                match http
                    .add_chat_member(chat_id, &AddChatMemberRequest { user_id })
                    .await
                {
                    Ok(()) => {
                        if let Ok(chats) = http.list_chats().await {
                            self.state.replace_chats(chats);
                        }
                        self.publish_snapshot();
                    }
                    Err(err) => self.handle_http_failure("Failed to add member", err).await,
                }
            }
            CoreCommand::KickMember { chat_id, user_id } => {
                match http.remove_chat_member(chat_id, user_id).await {
                    Ok(()) => {
                        if let Some(members) = self.state.chat_members.get_mut(&chat_id) {
                            members.retain(|m| m.user_id != user_id);
                            if let Some(chat) = self.state.chats.get_mut(&chat_id) {
                                chat.member_count = members.len();
                            }
                        }
                        self.commit();
                    }
                    Err(err) => self.handle_http_failure("Failed to kick member", err).await,
                }
            }
            CoreCommand::LeaveChat { chat_id } => {
                let Some(my_id) = self.state.me.as_ref().map(|u| u.id) else {
                    return;
                };
                match http.remove_chat_member(chat_id, my_id).await {
                    Ok(()) => {
                        let (prev_call_id, last_quality) = self.capture_call_telemetry_state();
                        self.state.remove_chat(chat_id);
                        self.reconcile_outbox_on_chat_removed(chat_id);
                        let notif: &dyn NotificationSink = if self.should_mute_ringtone() {
                            &self.muted_notifications
                        } else {
                            self.notifications.as_ref()
                        };
                        let leave_frame = ServerWsFrame::ChatMemberChanged {
                            chat_id,
                            event_seq: 0,
                            user_id: my_id,
                            change: rudis_proto::ChatMemberChangeKind::Left,
                            role: None,
                        };
                        self.call_fsm
                            .on_ws_frame(&leave_frame, self.media.as_ref(), notif, &mut self.state)
                            .await;
                        self.finish_call_telemetry_if_ended(prev_call_id, &last_quality);
                        if prev_call_id.is_some() && self.state.active_call.is_none() {
                            self.on_call_ended_network_mode();
                        }
                        self.sync_unread_badge();
                        self.publish_snapshot();
                    }
                    Err(err) => self.handle_http_failure("Failed to leave chat", err).await,
                }
            }
            CoreCommand::MarkRead {
                chat_id,
                last_read_seq,
            } => {
                self.mark_chat_read(&http, chat_id, last_read_seq).await;
            }
            CoreCommand::SetMute {
                chat_id,
                muted_until,
            } => match http
                .mute_chat(chat_id, &MuteChatRequest { muted_until })
                .await
            {
                Ok(()) => {
                    if let Some(chat) = self.state.chats.get_mut(&chat_id) {
                        chat.muted_until = muted_until;
                    }
                    self.sync_unread_badge();
                    self.commit();
                }
                Err(err) => {
                    self.handle_http_failure("Failed to update chat mute", err)
                        .await
                }
            },
            CoreCommand::LoadOlderMessages { chat_id } => {
                self.load_messages_page(&http, chat_id, true).await;
            }
            CoreCommand::LoadNewerMessages { chat_id } => {
                self.load_messages_page(&http, chat_id, false).await;
            }
            CoreCommand::SendTyping { chat_id } => {
                let now = Instant::now();
                let throttle = self.typing_send_throttle();
                let should_send = self
                    .last_typing_sent
                    .get(&chat_id)
                    .is_none_or(|&last| now.saturating_duration_since(last) >= throttle);
                if should_send
                    && let Some(ws) = self.ws_handle.as_ref()
                    && ws.send_frame(ClientWsFrame::Typing { chat_id })
                {
                    self.last_typing_sent.insert(chat_id, now);
                }
            }
            CoreCommand::SendMessage {
                chat_id,
                body,
                reply_to_id,
                attachment_ids,
            } => {
                self.handle_send_message_outbox(chat_id, body, reply_to_id, attachment_ids);
            }
            CoreCommand::RetryOutbox { client_msg_id } => {
                self.handle_retry_outbox(client_msg_id);
            }
            CoreCommand::EditMessage {
                chat_id,
                message_id,
                body,
            } => match http
                .edit_message(chat_id, message_id, &EditMessageRequest { body })
                .await
            {
                Ok(msg) => {
                    if let Some(msgs) = self.state.messages_by_chat.get_mut(&chat_id)
                        && let Some(existing) = msgs.iter_mut().find(|m| m.id == msg.id)
                    {
                        *existing = msg;
                    }
                    self.commit();
                }
                Err(err) => {
                    self.handle_http_failure("Failed to edit message", err)
                        .await
                }
            },
            CoreCommand::DeleteMessage {
                chat_id,
                message_id,
            } => {
                if let Err(err) = http.delete_message(chat_id, message_id).await {
                    self.handle_http_failure("Failed to delete message", err)
                        .await;
                }
            }
            CoreCommand::ToggleReaction {
                chat_id,
                message_id,
                emoji,
            } => {
                let reacted = self.state.me.as_ref().is_some_and(|me| {
                    self.state
                        .messages_by_chat
                        .get(&chat_id)
                        .and_then(|msgs| msgs.iter().find(|m| m.id == message_id))
                        .is_some_and(|m| {
                            m.reactions
                                .iter()
                                .any(|r| r.emoji == emoji && r.user_ids.contains(&me.id))
                        })
                });
                let res = if reacted {
                    http.remove_reaction(chat_id, message_id, &emoji).await
                } else {
                    http.add_reaction(chat_id, message_id, &emoji).await
                };
                if let Err(err) = res {
                    self.handle_http_failure("Failed to toggle reaction", err)
                        .await;
                }
            }
            CoreCommand::SearchMessages { chat_id, query } => {
                let req = SearchMessagesQuery {
                    q: query,
                    limit: Some(30),
                };
                match http.search_messages(chat_id, &req).await {
                    Ok(results) => {
                        self.state.search_results = results.messages;
                        self.commit();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to search messages", err)
                            .await;
                    }
                }
            }
            CoreCommand::JumpAroundSeq { chat_id, seq } => {
                let in_loaded_window = self.state.history_loaded_chats.contains(&chat_id)
                    && self
                        .state
                        .messages_by_chat
                        .get(&chat_id)
                        .is_some_and(|msgs| {
                            let has_older = self
                                .state
                                .has_older_by_chat
                                .get(&chat_id)
                                .copied()
                                .unwrap_or(false);
                            let has_newer = self
                                .state
                                .has_newer_by_chat
                                .get(&chat_id)
                                .copied()
                                .unwrap_or(false);
                            is_seq_in_loaded_window(msgs, has_older, has_newer, seq)
                        });
                if in_loaded_window {
                    self.state.around_seq = Some(seq);
                    self.commit();
                    return;
                }
                let q = MessagesQuery {
                    around_seq: Some(seq),
                    limit: Some(50),
                    ..Default::default()
                };
                match http.get_messages(chat_id, &q).await {
                    Ok(page) => {
                        self.state.replace_chat_messages(chat_id, page);
                        self.state.around_seq = Some(seq);
                        self.commit();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to jump to message", err)
                            .await
                    }
                }
            }
            CoreCommand::JumpToLatest { chat_id } => {
                self.jump_to_latest(&http, chat_id).await;
            }
            CoreCommand::UploadAttachment {
                chat_id,
                filename,
                mime_type,
                bytes,
                mode,
            } => {
                self.spawn_upload_attachment_lowbw(http, chat_id, filename, mime_type, bytes, mode);
            }
            CoreCommand::DownloadAttachment {
                attachment_id,
                save_path,
            } => {
                self.spawn_load_attachment(http, attachment_id, save_path);
            }
            CoreCommand::RequestImagePreview {
                attachment_id,
                user_initiated,
            } => {
                self.spawn_request_image_preview_lowbw(http, attachment_id, user_initiated);
            }
            CoreCommand::RequestImageOriginal { attachment_id } => {
                self.spawn_request_image_original_lowbw(http, attachment_id);
            }
            CoreCommand::LoadGifTrending => {
                self.spawn_gif_catalog(http, String::new());
            }
            CoreCommand::SearchGifs { query } => {
                self.spawn_gif_catalog(http, query.trim().to_string());
            }
            CoreCommand::LoadMoreGifs => {
                self.spawn_gif_load_more(http);
            }
            CoreCommand::LoadGifCategories => {
                self.spawn_gif_categories(http);
            }
            CoreCommand::LoadGifFavorites => {
                self.spawn_load_gif_favorites(http);
            }
            CoreCommand::ToggleFavoriteGif {
                gif_key,
                title,
                attachment_id,
                gif_url,
                preview_url,
                width,
                height,
            } => {
                self.spawn_toggle_favorite_gif(
                    http,
                    ToggleFavoriteGifParams {
                        gif_key,
                        title,
                        attachment_id,
                        gif_url,
                        preview_url,
                        width,
                        height,
                    },
                );
            }
            CoreCommand::RequestGifPreview {
                key,
                url,
                attachment_id,
            } => {
                self.spawn_request_gif_preview(http, key, url, attachment_id);
            }
            CoreCommand::PromoteGifPreviewAnimation { key } => {
                self.spawn_promote_gif_preview_animation(key);
            }
            CoreCommand::SendGif {
                chat_id,
                gif_url,
                attachment_id,
                title,
                gif_key,
                reply_to_id,
            } => {
                self.spawn_send_gif(
                    http,
                    SendGifParams {
                        chat_id,
                        gif_url,
                        attachment_id,
                        title,
                        gif_key,
                        reply_to_id,
                    },
                );
            }
            CoreCommand::LoadStickerTrending => {
                self.spawn_sticker_catalog(http, String::new());
            }
            CoreCommand::SearchStickers { query } => {
                self.spawn_sticker_catalog(http, query.trim().to_string());
            }
            CoreCommand::LoadMoreStickers => {
                self.spawn_sticker_load_more(http);
            }
            CoreCommand::SendSticker {
                chat_id,
                sticker_url,
                title,
                reply_to_id,
            } => {
                self.spawn_send_sticker(http, chat_id, sticker_url, title, reply_to_id);
            }
            CoreCommand::RequestUserAvatar {
                user_id,
                avatar_hash,
            } => {
                self.spawn_request_user_avatar(http, user_id, avatar_hash);
            }
            CoreCommand::UploadMyAvatar { bytes, filename } => {
                self.spawn_upload_my_avatar(http, bytes, filename);
            }
            CoreCommand::DeleteMyAvatar => {
                self.spawn_delete_my_avatar(http);
            }
            CoreCommand::AdminLoadOverview => {
                match http.admin_overview().await {
                    Ok(overview) => self.state.admin_overview = Some(overview),
                    Err(err) => {
                        self.handle_http_failure("Failed to load admin overview", err)
                            .await;
                        return;
                    }
                }
                if let Ok(invites) = http.admin_list_invites().await {
                    self.state.admin_invites = invites;
                }
                if let Ok(users) = http.admin_list_users().await {
                    self.state.admin_users = users;
                }
                self.commit();
            }
            CoreCommand::AdminLoadTelemetry { hours } => {
                let clamped_hours = hours.clamp(1, 720);
                self.state.admin_telemetry_hours = clamped_hours;
                self.state.admin_telemetry_loading = true;
                self.state.admin_telemetry_error = None;
                self.commit();
                match http.admin_telemetry(clamped_hours).await {
                    Ok(summary) => {
                        self.state.admin_telemetry = Some(summary);
                        self.state.admin_telemetry_loading = false;
                        self.state.admin_telemetry_error = None;
                        self.commit();
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.state.admin_telemetry_loading = false;
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        if self
                            .state
                            .admin_telemetry
                            .as_ref()
                            .is_some_and(|summary| summary.window_hours != clamped_hours)
                        {
                            self.state.admin_telemetry = None;
                        }
                        self.state.admin_telemetry_loading = false;
                        self.state.admin_telemetry_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
            CoreCommand::AdminUpdateSettings(req) => match http.admin_update_settings(&req).await {
                Ok(settings) => {
                    if let Some(overview) = self.state.admin_overview.as_mut() {
                        overview.settings = settings;
                    }
                    self.commit();
                }
                Err(err) => {
                    self.handle_http_failure("Failed to update admin settings", err)
                        .await;
                }
            },
            CoreCommand::AdminCreateInvite(req) => match http.admin_create_invite(&req).await {
                Ok(resp) => {
                    self.state.last_created_invite_plaintext = Some(resp.plaintext_code);
                    self.state.admin_invites.insert(0, resp.invite);
                    self.commit();
                }
                Err(err) => {
                    self.handle_http_failure("Failed to create invite", err)
                        .await
                }
            },
            CoreCommand::AdminRevokeInvite { invite_id } => {
                match http.admin_revoke_invite(invite_id).await {
                    Ok(()) => {
                        self.state.admin_invites.retain(|i| i.id != invite_id);
                        self.commit();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to revoke invite", err)
                            .await
                    }
                }
            }
            CoreCommand::AdminRotateStaticInvite => match http.admin_rotate_static_invite().await {
                Ok(resp) => {
                    if let Some(overview) = self.state.admin_overview.as_mut() {
                        overview.static_invite_code = resp.static_invite_code.clone();
                    }
                    self.state.last_created_invite_plaintext = Some(resp.static_invite_code);
                    self.commit();
                }
                Err(err) => {
                    self.handle_http_failure("Failed to rotate static invite", err)
                        .await;
                }
            },
            CoreCommand::AdminSetUserRole { user_id, is_admin } => {
                self.update_admin_user(
                    &http,
                    user_id,
                    UpdateAdminUserRequest {
                        is_admin: Some(is_admin),
                        disabled: None,
                    },
                    "Failed to update user role",
                )
                .await;
            }
            CoreCommand::AdminSetUserDisabled { user_id, disabled } => {
                self.update_admin_user(
                    &http,
                    user_id,
                    UpdateAdminUserRequest {
                        is_admin: None,
                        disabled: Some(disabled),
                    },
                    "Failed to update user status",
                )
                .await;
            }
            CoreCommand::AdminRevokeUserSessions { user_id } => {
                if let Err(err) = http.admin_revoke_user_sessions(user_id).await {
                    self.handle_http_failure("Failed to revoke user sessions", err)
                        .await;
                }
            }
            CoreCommand::AdminDeleteUser { user_id } => {
                match http.admin_delete_user(user_id).await {
                    Ok(()) => {
                        self.state.admin_users.retain(|u| u.id != user_id);
                        self.commit();
                    }
                    Err(err) => self.handle_http_failure("Failed to delete user", err).await,
                }
            }
            CoreCommand::AdminSetRemoteMic {
                call_id,
                target_user_id,
                vad_threshold_db,
                mic_gain,
            } => {
                if !self.state.me.as_ref().is_some_and(|u| u.is_admin) {
                    tracing::warn!(
                        %call_id,
                        %target_user_id,
                        "ignoring AdminSetRemoteMic from non-admin user"
                    );
                    return;
                }
                if self
                    .state
                    .active_call
                    .as_ref()
                    .is_none_or(|c| c.call_id != call_id)
                {
                    tracing::warn!(
                        %call_id,
                        %target_user_id,
                        "ignoring AdminSetRemoteMic for non-active call"
                    );
                    return;
                }
                let sanitized_vad = vad_threshold_db.and_then(|db| {
                    db.is_finite()
                        .then(|| db.clamp(VAD_THRESHOLD_MIN_DB, VAD_THRESHOLD_MAX_DB))
                });
                let sanitized_gain = mic_gain
                    .and_then(|g| g.is_finite().then(|| g.clamp(MIC_GAIN_MIN, MIC_GAIN_MAX)));
                if sanitized_vad.is_none() && sanitized_gain.is_none() {
                    tracing::warn!(
                        %call_id,
                        %target_user_id,
                        "ignoring AdminSetRemoteMic with no valid fields"
                    );
                    return;
                }
                if let Some(dispatch) = self.remote_audio_queue.enqueue(
                    call_id,
                    target_user_id,
                    sanitized_vad,
                    sanitized_gain,
                ) {
                    self.spawn_remote_audio_request(http, call_id, target_user_id, dispatch);
                }
            }
            _ => {}
        }
    }
}

fn is_seq_in_loaded_window(
    msgs: &[MessageDto],
    has_older: bool,
    has_newer: bool,
    seq: i64,
) -> bool {
    let (Some(first), Some(last)) = (msgs.first(), msgs.last()) else {
        return false;
    };
    if !msgs.iter().any(|m| m.seq == seq) {
        return false;
    }
    let not_clipped_older = !has_older || seq > first.seq;
    let not_clipped_newer = !has_newer || seq < last.seq;
    not_clipped_older && not_clipped_newer
}

fn record_pending_rollback(
    slot: &mut Option<Option<String>>,
    previous: &Option<String>,
    next: &Option<String>,
) {
    match slot {
        None => *slot = Some(previous.clone()),
        Some(origin) if origin == next => *slot = None,
        Some(_) => {}
    }
}

fn authed_server_url(http: &HttpClient) -> String {
    http.base_url().as_str().trim_end_matches('/').to_string()
}

fn is_permanent_ingest_error(err: &HttpError) -> bool {
    matches!(err.status(), Some(400 | 413 | 422)) || matches!(err, HttpError::Validation(_))
}

fn http_error_telemetry_code(err: &HttpError) -> String {
    match err {
        HttpError::Api { status, error } => format!("api_{status}_{:?}", error.code),
        HttpError::HttpStatus { status, .. } => format!("http_{status}"),
        HttpError::InvalidJson { status, .. } => format!("invalid_json_{status}"),
        HttpError::Transport(_) => "transport".to_owned(),
        HttpError::InvalidUrl(_) => "invalid_url".to_owned(),
        HttpError::NoSession => "no_session".to_owned(),
        HttpError::Validation(_) => "validation".to_owned(),
    }
}

const MEDIA_WORKER_LOG_FILENAME: &str = "rudis-media-worker.log";
const MEDIA_WORKER_CRASH_LOG_LINES: usize = 120;
const MEDIA_WORKER_CRASH_LOG_BYTES: usize = 12 * 1024;

fn read_media_worker_log_tail(client_log_path: Option<&Path>) -> Option<String> {
    let dir = client_log_path?.parent()?;
    if dir.as_os_str().is_empty() {
        return None;
    }
    let worker_log_path = dir.join(MEDIA_WORKER_LOG_FILENAME);
    let tail = read_tail_sanitized_log(
        &worker_log_path,
        MEDIA_WORKER_CRASH_LOG_LINES,
        MEDIA_WORKER_CRASH_LOG_BYTES,
    );
    let trimmed = tail.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn build_media_worker_crash_extra_context(reason: &str, client_log_path: Option<&Path>) -> String {
    match read_media_worker_log_tail(client_log_path) {
        Some(worker_tail) => format!(
            "worker_reason: {reason}\n--- {MEDIA_WORKER_LOG_FILENAME} (tail) ---\n{worker_tail}"
        ),
        None => format!("worker_reason: {reason}"),
    }
}

fn device_backend_label(device_id: Option<&str>) -> String {
    let Some(id) = device_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return "default".to_owned();
    };
    let prefix = id.split(':').next().unwrap_or(id);
    let cleaned: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(24)
        .collect();
    if cleaned.is_empty() {
        "system".to_owned()
    } else {
        cleaned.to_ascii_lowercase()
    }
}

fn build_call_sample_metrics(
    transport: &str,
    screen_codec: Option<&str>,
    screen_hw_encoder: Option<bool>,
    screen_bitrate_kbps: Option<u32>,
    pipeline: &crate::traits::CallPipelineTelemetry,
) -> Option<serde_json::Value> {
    let mut map = serde_json::Map::new();
    let trimmed_transport = transport.trim();
    if !trimmed_transport.is_empty() {
        map.insert(
            "transport".to_owned(),
            serde_json::Value::String(trimmed_transport.to_owned()),
        );
    }
    if let Some(codec) = screen_codec.map(str::trim).filter(|s| !s.is_empty()) {
        map.insert(
            "screen_codec".to_owned(),
            serde_json::Value::String(codec.to_owned()),
        );
    }
    if let Some(hw) = screen_hw_encoder {
        map.insert("screen_hw_encoder".to_owned(), serde_json::Value::Bool(hw));
    }
    if let Some(kbps) = screen_bitrate_kbps {
        map.insert(
            "screen_bitrate_kbps".to_owned(),
            serde_json::Value::from(kbps),
        );
    }
    if let Some(ms) = pipeline.audio_capture_ms.filter(|v| v.is_finite()) {
        map.insert(
            "audio_capture_ms".to_owned(),
            serde_json::Value::from(f64::from((ms * 10.0).round() / 10.0)),
        );
    }
    if let Some(ms) = pipeline.audio_encode_ms.filter(|v| v.is_finite()) {
        map.insert(
            "audio_encode_ms".to_owned(),
            serde_json::Value::from(f64::from((ms * 10.0).round() / 10.0)),
        );
    }
    map.insert(
        "playout_underruns".to_owned(),
        serde_json::Value::from(pipeline.playout_underrun_events),
    );
    let soft_drops = pipeline
        .capture_overflow_events
        .saturating_add(pipeline.mixer_overflow_events)
        .saturating_add(pipeline.playout_overflow_events)
        .saturating_add(pipeline.video_dropped_frames);
    map.insert("soft_drops".to_owned(), serde_json::Value::from(soft_drops));
    Some(serde_json::Value::Object(map))
}

fn sanitize_settings(settings: &mut ClientSettingsView) {
    let vad = sanitize_vad_threshold(settings.vad_threshold);
    settings.vad_threshold = vad;
    match settings.voice_mode {
        VoiceMode::Vad { threshold_db } => {
            let db = sanitize_vad_threshold(threshold_db);
            settings.vad_threshold = db;
            settings.voice_mode = VoiceMode::Vad { threshold_db: db };
        }
        VoiceMode::PushToTalk { .. } => {
            settings.voice_mode = VoiceMode::PushToTalk { active: false };
        }
    }
    settings.mic_gain = sanitize_audio_gain(settings.mic_gain);
    settings.master_output_volume = sanitize_audio_gain(settings.master_output_volume);
    for gain in settings.peer_volumes.values_mut() {
        *gain = clamp_peer_volume(*gain);
    }
    for gain in settings.screen_volumes.values_mut() {
        *gain = clamp_peer_volume(*gain);
    }
    if settings
        .sidebar_width_dp
        .is_some_and(|w| !w.is_finite() || w <= 0.0)
    {
        settings.sidebar_width_dp = None;
    }
    if settings
        .members_width_dp
        .is_some_and(|w| !w.is_finite() || w <= 0.0)
    {
        settings.members_width_dp = None;
    }
    settings.call_panel_height_dp = settings
        .call_panel_height_dp
        .filter(|h| h.is_finite() && *h > 0.0)
        .map(|h| h.clamp(MIN_CALL_PANEL_HEIGHT_DP, MAX_CALL_PANEL_HEIGHT_DP));
    if settings.hotkeys.is_none() {
        let push_to_talk = parse_legacy_ptt_key(&settings.ptt_key).unwrap_or(HotkeyBinding {
            key: HotkeyKey::KeyV,
            modifiers: ModifierSet::default(),
        });
        settings.hotkeys = Some(GlobalHotkeysConfig {
            push_to_talk: Some(push_to_talk),
            toggle_mute: None,
            toggle_deafen: None,
        });
    }
    if let Some(hotkeys) = settings.hotkeys.as_mut() {
        let mut seen_bindings = HashSet::new();
        if let Some(binding) = hotkeys.push_to_talk.as_ref() {
            seen_bindings.insert(binding.clone());
        }
        if let Some(binding) = hotkeys.toggle_mute.as_ref()
            && !seen_bindings.insert(binding.clone())
        {
            hotkeys.toggle_mute = None;
        }
        if let Some(binding) = hotkeys.toggle_deafen.as_ref()
            && !seen_bindings.insert(binding.clone())
        {
            hotkeys.toggle_deafen = None;
        }
        settings.ptt_key = hotkeys
            .push_to_talk
            .as_ref()
            .map(HotkeyBinding::display_label)
            .unwrap_or_default();
    }
    let mut seen = HashSet::new();
    let mut cleaned = Vec::with_capacity(settings.recent_emojis.len().min(MAX_RECENT_EMOJIS));
    for emoji in settings.recent_emojis.drain(..) {
        let trimmed = emoji.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_RECENT_EMOJI_BYTES {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            cleaned.push(trimmed.to_string());
            if cleaned.len() >= MAX_RECENT_EMOJIS {
                break;
            }
        }
    }
    settings.recent_emojis = cleaned;
}

struct StreamedDownloadRequest {
    http: HttpClient,
    storage: Arc<dyn StateStorage>,
    part_storage: Arc<dyn PartFileStorage>,
    cache: Option<AttachmentCache>,
    attachment_id: Uuid,
    expected_sha256: Option<String>,
    save_path: Option<String>,
    session_epoch: u64,
    epoch_rx: watch::Receiver<u64>,
    session_cancel: Arc<AtomicBool>,
    progress_tx: mpsc::UnboundedSender<AttachmentOpOutcome>,
}

enum DownloadFailure {
    Cancelled,
    Error(String),
}

fn fallback_temp_download_path(attachment_id: Uuid) -> PathBuf {
    std::env::temp_dir().join(format!("rudis-dl-{attachment_id}-{}.part", Uuid::new_v4()))
}

/// Bridges [`PartFileStorage::commit_atomic`] with [`StateStorage`] when the configured
/// `part_storage` is backed by a separate store (e.g., `MemoryPartFileStorage` in tests)
/// while remaining zero-copy when both point to the same platform storage instance.
struct StorageSyncedPartStorage {
    inner: Arc<dyn PartFileStorage>,
    storage: Arc<dyn StateStorage>,
    session_cancel: Arc<AtomicBool>,
}

impl std::fmt::Debug for StorageSyncedPartStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageSyncedPartStorage")
            .field("inner", &self.inner)
            .finish()
    }
}

impl PartFileStorage for StorageSyncedPartStorage {
    fn file_len(&self, key: &str) -> Result<u64, StorageError> {
        self.inner.file_len(key)
    }

    fn append_chunk(&self, key: &str, chunk: &[u8]) -> Result<u64, StorageError> {
        self.inner.append_chunk(key, chunk)
    }

    fn truncate(&self, key: &str, len: u64) -> Result<(), StorageError> {
        self.inner.truncate(key, len)
    }

    fn read_chunk(&self, key: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.inner.read_chunk(key, offset, buf)
    }

    fn commit_atomic(&self, key: &str, dest_rel_path: &str) -> Result<(), StorageError> {
        if self.session_cancel.load(Ordering::Acquire) {
            return Err(StorageError::Io("session cancelled".to_string()));
        }
        let same_backing = std::ptr::eq(
            Arc::as_ptr(&self.inner).cast::<()>(),
            Arc::as_ptr(&self.storage).cast::<()>(),
        );
        if same_backing {
            return self.inner.commit_atomic(key, dest_rel_path);
        }

        if let Some(abs_dest) = self.storage.resolve_path(dest_rel_path) {
            if let Some(parent) = abs_dest.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(|err| {
                    StorageError::Io(format!("create download destination dir failed: {err}"))
                })?;
            }
            let temp_path = abs_dest.with_extension(format!("sync.{}", Uuid::new_v4()));
            let copy_res = (|| -> Result<(), StorageError> {
                use std::io::Write as _;
                let mut file = std::fs::File::create(&temp_path).map_err(|err| {
                    StorageError::Io(format!("create sync temp file failed: {err}"))
                })?;
                let mut buf = vec![0u8; 64 * 1024];
                let mut offset = 0u64;
                loop {
                    let n = self.inner.read_chunk(key, offset, &mut buf)?;
                    if n == 0 {
                        break;
                    }
                    file.write_all(&buf[..n]).map_err(|err| {
                        StorageError::Io(format!("write sync temp file failed: {err}"))
                    })?;
                    offset = offset.saturating_add(n as u64);
                }
                file.flush()
                    .map_err(|err| StorageError::Io(format!("flush sync temp file failed: {err}")))
            })();
            if let Err(err) = copy_res {
                let _ = std::fs::remove_file(&temp_path);
                return Err(err);
            }
            if let Err(err) = self.inner.commit_atomic(key, dest_rel_path) {
                let _ = std::fs::remove_file(&temp_path);
                return Err(err);
            }
            if self.session_cancel.load(Ordering::Acquire) {
                let _ = std::fs::remove_file(&temp_path);
                return Err(StorageError::Io("session cancelled".to_string()));
            }
            if std::fs::metadata(&abs_dest).is_ok() {
                let _ = std::fs::remove_file(&temp_path);
                return Ok(());
            }
            if let Err(rename_err) = std::fs::rename(&temp_path, &abs_dest) {
                let _ = std::fs::remove_file(&abs_dest);
                if std::fs::rename(&temp_path, &abs_dest).is_err() {
                    std::fs::copy(&temp_path, &abs_dest).map_err(|copy_err| {
                        let _ = std::fs::remove_file(&temp_path);
                        StorageError::Io(format!(
                            "sync committed file failed (rename: {rename_err}; copy: {copy_err})"
                        ))
                    })?;
                    let _ = std::fs::remove_file(&temp_path);
                }
            }
            return Ok(());
        }

        let mut bytes = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut offset = 0u64;
        loop {
            let n = self.inner.read_chunk(key, offset, &mut buf)?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
            offset = offset.saturating_add(n as u64);
        }
        self.inner.commit_atomic(key, dest_rel_path)?;
        if self.session_cancel.load(Ordering::Acquire) {
            return Err(StorageError::Io("session cancelled".to_string()));
        }
        self.storage.write_file(dest_rel_path, &bytes)
    }

    fn delete_part(&self, key: &str) -> Result<(), StorageError> {
        self.inner.delete_part(key)
    }

    fn read_meta(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.read_meta(key)
    }

    fn write_meta(&self, key: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.inner.write_meta(key, bytes)
    }

    fn clear_all(&self) -> Result<(), StorageError> {
        self.inner.clear_all()
    }
}

async fn clear_parts_storage_background(
    part_storage: Arc<dyn PartFileStorage>,
    storage: Arc<dyn StateStorage>,
) -> Result<(), StorageError> {
    tokio::task::spawn_blocking(move || {
        let part_res = part_storage.clear_all();
        let dir_res = storage.remove_dir_all(".parts");
        part_res.and(dir_res)
    })
    .await
    .map_err(|err| StorageError::Io(format!("clear parts task failed: {err}")))?
}

async fn download_resumable_cancellable(
    req: &mut StreamedDownloadRequest,
    dest_rel_path: &str,
) -> Result<u64, DownloadFailure> {
    if *req.epoch_rx.borrow() != req.session_epoch {
        return Err(DownloadFailure::Cancelled);
    }
    let part_key = req.attachment_id.to_string();
    let spec = ResumableDownloadSpec {
        attachment_id: req.attachment_id,
        part_key: &part_key,
        dest_rel_path,
        expected_sha256: req.expected_sha256.as_deref(),
        if_range_etag: None,
        max_allowed_bytes: u64::try_from(MAX_ATTACHMENT_BYTES_SETTING).unwrap_or(0),
    };
    let part_storage = StorageSyncedPartStorage {
        inner: Arc::clone(&req.part_storage),
        storage: Arc::clone(&req.storage),
        session_cancel: Arc::clone(&req.session_cancel),
    };
    let progress_tx = req.progress_tx.clone();
    let session_epoch = req.session_epoch;
    let attachment_id = req.attachment_id;
    let mut last_pct: Option<u8> = None;

    let dl_outcome = tokio::select! {
        biased;
        _ = req.epoch_rx.wait_for(|&e| e != session_epoch) => None,
        res = req.http.download_attachment_resumable(&spec, &part_storage, |written, total| {
            if let Some(total) = total
                && total > 0
            {
                let pct = ((written.min(total).saturating_mul(100)) / total).min(100) as u8;
                if last_pct != Some(pct) {
                    last_pct = Some(pct);
                    let _ = progress_tx.send(AttachmentOpOutcome::DownloadProgress {
                        session_epoch,
                        attachment_id,
                        progress_pct: pct,
                    });
                }
            }
        }) => Some(res),
    };
    match dl_outcome {
        None => Err(DownloadFailure::Cancelled),
        Some(Ok(outcome)) => {
            if *req.epoch_rx.borrow() != session_epoch {
                return Err(DownloadFailure::Cancelled);
            }
            Ok(outcome.total_bytes)
        }
        Some(Err(err)) => Err(DownloadFailure::Error(err.to_string())),
    }
}

async fn ensure_attachment_cached(
    req: &mut StreamedDownloadRequest,
    cache: &AttachmentCache,
) -> Result<(String, Option<u64>), DownloadFailure> {
    let attachment_id = req.attachment_id;
    if *req.epoch_rx.borrow() != req.session_epoch {
        return Err(DownloadFailure::Cancelled);
    }
    let check_cache = cache.clone();
    let hit = tokio::task::spawn_blocking(move || check_cache.has_cached(attachment_id))
        .await
        .unwrap_or(false);
    if *req.epoch_rx.borrow() != req.session_epoch {
        return Err(DownloadFailure::Cancelled);
    }
    if hit {
        return Ok((cache.rel_path_for(attachment_id), None));
    }

    let rel_path = cache.rel_path_for(attachment_id);
    let total_written = download_resumable_cancellable(req, &rel_path).await?;
    if *req.epoch_rx.borrow() != req.session_epoch {
        let _ = cache
            .finalize_committed_file_background(attachment_id)
            .await;
        return Err(DownloadFailure::Cancelled);
    }
    if total_written == 0 {
        let _ = cache.remove_background(attachment_id).await;
    }
    let total_bytes = cache
        .finalize_committed_file_background(attachment_id)
        .await
        .map_err(|err| DownloadFailure::Error(err.to_string()))?;
    Ok((rel_path, Some(total_bytes)))
}

async fn read_cached_bytes(
    cache: &AttachmentCache,
    attachment_id: Uuid,
) -> Result<Option<Vec<u8>>, String> {
    let cache = cache.clone();
    tokio::task::spawn_blocking(move || cache.get(attachment_id))
        .await
        .map_err(|err| format!("attachment cache read task failed: {err}"))?
        .map_err(|err| err.to_string())
}

async fn execute_streamed_download(
    mut req: StreamedDownloadRequest,
) -> Option<(Result<DownloadedAttachment, String>, Option<u64>)> {
    let cache = req.cache.clone();
    let Some(rel_save_path) = req.save_path.take() else {
        return match cache.as_ref() {
            Some(cache) => match ensure_attachment_cached(&mut req, cache).await {
                Ok((rel_path, total)) => Some((
                    Ok(DownloadedAttachment {
                        local_path: Some(rel_path),
                    }),
                    total,
                )),
                Err(DownloadFailure::Cancelled) => None,
                Err(DownloadFailure::Error(err)) => Some((Err(err), None)),
            },
            None => {
                let dest = format!("cache/unscoped/{}.bin", req.attachment_id);
                match download_resumable_cancellable(&mut req, &dest).await {
                    Ok(_) => Some((Ok(DownloadedAttachment { local_path: None }), None)),
                    Err(DownloadFailure::Cancelled) => None,
                    Err(DownloadFailure::Error(err)) => Some((Err(err), None)),
                }
            }
        };
    };

    if let Some(cache) = cache.as_ref() {
        let cache_total = match ensure_attachment_cached(&mut req, cache).await {
            Ok((_, total)) => total,
            Err(DownloadFailure::Cancelled) => return None,
            Err(DownloadFailure::Error(err)) => return Some((Err(err), None)),
        };
        if *req.epoch_rx.borrow() != req.session_epoch {
            return None;
        }
        if let (Some(src_abs), Some(dest_abs)) = (
            cache.resolve_path(req.attachment_id),
            req.storage.resolve_path(&rel_save_path),
        ) {
            if let Some(parent) = dest_abs.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = tokio::fs::create_dir_all(parent).await
            {
                return Some((Err(err.to_string()), cache_total));
            }
            if *req.epoch_rx.borrow() != req.session_epoch {
                return None;
            }
            return match tokio::fs::copy(&src_abs, &dest_abs).await {
                Ok(_) => Some((
                    Ok(DownloadedAttachment {
                        local_path: Some(rel_save_path),
                    }),
                    cache_total,
                )),
                Err(err) => Some((Err(err.to_string()), cache_total)),
            };
        }
        let bytes = match read_cached_bytes(cache, req.attachment_id).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return Some((Err("cached attachment missing".to_string()), cache_total));
            }
            Err(err) => return Some((Err(err), cache_total)),
        };
        if *req.epoch_rx.borrow() != req.session_epoch {
            return None;
        }
        let storage = Arc::clone(&req.storage);
        let session_cancel = Arc::clone(&req.session_cancel);
        let save_rel = rel_save_path.clone();
        let write_res = tokio::task::spawn_blocking(move || {
            if session_cancel.load(Ordering::Acquire) {
                return Err(StorageError::Io("session cancelled".to_string()));
            }
            storage.write_file(&save_rel, &bytes)
        })
        .await
        .map_err(|err| format!("save attachment task failed: {err}"))
        .and_then(|res| res.map_err(|err| err.to_string()));
        return match write_res {
            Ok(()) => Some((
                Ok(DownloadedAttachment {
                    local_path: Some(rel_save_path),
                }),
                cache_total,
            )),
            Err(err) => Some((Err(err), cache_total)),
        };
    }

    match download_resumable_cancellable(&mut req, &rel_save_path).await {
        Ok(_) => Some((
            Ok(DownloadedAttachment {
                local_path: Some(rel_save_path),
            }),
            None,
        )),
        Err(DownloadFailure::Cancelled) => None,
        Err(DownloadFailure::Error(err)) => Some((Err(err), None)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use crate::traits::{DeviceId, MediaEngineError};
    use crate::ui_contract::ActiveCallState;

    use super::*;

    #[test]
    fn sanitize_settings_deduplicates_trims_and_caps_recent_emojis() {
        let mut settings = ClientSettingsView {
            recent_emojis: vec![
                "".to_string(),
                "   ".to_string(),
                "😀".to_string(),
                "🔥".to_string(),
                " 😀 ".to_string(),
                "x".repeat(33),
            ],
            ..ClientSettingsView::default()
        };
        for i in 0..30 {
            settings.recent_emojis.push(format!("e{i}"));
        }

        sanitize_settings(&mut settings);

        assert_eq!(settings.recent_emojis.len(), MAX_RECENT_EMOJIS);
        assert_eq!(settings.recent_emojis[0], "😀");
        assert_eq!(settings.recent_emojis[1], "🔥");
        assert_eq!(settings.recent_emojis[2], "e0");
        assert!(!settings.recent_emojis.iter().any(|e| e.is_empty()));
        assert!(!settings.recent_emojis.iter().any(|e| e.len() > 32));
        let unique: HashSet<&str> = settings.recent_emojis.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), settings.recent_emojis.len());
    }

    #[test]
    fn client_settings_deserializes_without_recent_emojis_field() {
        let mut value = serde_json::to_value(ClientSettingsView {
            notifications_enabled: false,
            recent_emojis: vec!["😀".to_string()],
            ..ClientSettingsView::default()
        })
        .expect("serialize settings");
        let obj = value.as_object_mut().expect("settings json object");
        obj.remove("recent_emojis");
        assert!(!obj.contains_key("recent_emojis"));

        let parsed: ClientSettingsView =
            serde_json::from_value(value).expect("legacy settings json without recent_emojis");
        assert!(parsed.recent_emojis.is_empty());
        assert!(!parsed.notifications_enabled);
        assert!((parsed.mic_gain - 1.0).abs() < 1e-6);
        assert!((parsed.master_output_volume - 1.0).abs() < 1e-6);
        assert!(!parsed.autoscroll_on_typing);
    }

    #[tokio::test]
    async fn runtime_persists_gains_runs_mic_test_loopback_and_tracks_pipeline_telemetry() {
        use crate::traits::{
            CallPipelineTelemetry, CountingUiWaker, InMemorySecretStore, InMemoryStorage,
            MockMediaEngine, NoopNotificationSink,
        };

        let storage = Arc::new(InMemoryStorage::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let media = Arc::new(MockMediaEngine::new());
        let notifications = Arc::new(NoopNotificationSink);
        let waker = Arc::new(CountingUiWaker::new());

        let runtime = CoreRuntime::new(
            Arc::clone(&storage) as Arc<dyn StateStorage>,
            Arc::clone(&secrets) as Arc<dyn SecretStore>,
            Arc::clone(&media) as Arc<dyn MediaEngine>,
            notifications,
            waker,
        )
        .expect("spawn runtime");

        runtime.set_client_log_path(Some("/tmp/rudis-test.log".to_string()));
        assert_eq!(
            runtime.snapshot().client_log_path.as_deref(),
            Some("/tmp/rudis-test.log")
        );

        let mut rx = runtime.subscribe_snapshots();
        runtime.send_command(CoreCommand::SelectDevices {
            audio_in: Some("mic-1".to_string()),
            audio_out: Some("spk-1".to_string()),
            camera: None,
        });
        runtime.send_command(CoreCommand::SetMicGain(1.4));
        runtime.send_command(CoreCommand::SetMasterOutputVolume(0.8));
        runtime.send_command(CoreCommand::SetMicTest(true));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = runtime.snapshot();
            if snap.mic_test_active
                && (snap.settings.mic_gain - 1.4).abs() < 1e-6
                && (snap.settings.master_output_volume - 0.8).abs() < 1e-6
            {
                break;
            }
            assert!(
                tokio::time::timeout_at(deadline, rx.changed())
                    .await
                    .is_ok(),
                "timed out waiting for mic test and gains"
            );
        }

        let msnap = media.snapshot();
        assert!(msnap.mic_test_active);
        assert_eq!(msnap.selected_audio_input.as_deref(), Some("mic-1"));
        assert_eq!(msnap.mic_test_output_device.as_deref(), Some("spk-1"));
        assert!((msnap.input_gain - 1.4).abs() < 1e-6);
        assert!((msnap.master_output_volume - 0.8).abs() < 1e-6);

        // Switching output device while mic test is active restarts loopback with new output
        runtime.send_command(CoreCommand::SelectDevices {
            audio_in: Some("mic-1".to_string()),
            audio_out: Some("spk-2".to_string()),
            camera: None,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if media.snapshot().mic_test_output_device.as_deref() == Some("spk-2") {
                break;
            }
            assert!(
                tokio::time::timeout_at(deadline, rx.changed())
                    .await
                    .is_ok(),
                "timed out waiting for loopback device switch"
            );
        }

        // Verify persistence in storage
        let raw = storage
            .read_file(SETTINGS_STORAGE_PATH)
            .expect("read settings")
            .expect("settings written");
        let persisted: ClientSettingsView = serde_json::from_slice(&raw).expect("parse settings");
        assert!((persisted.mic_gain - 1.4).abs() < 1e-6);
        assert!((persisted.master_output_volume - 0.8).abs() < 1e-6);

        // record_video_render_ms is preserved when PipelineTelemetry arrives
        runtime.record_video_render_ms(3.5);
        media.emit_event(MediaEvent::PipelineTelemetry(CallPipelineTelemetry {
            audio_capture_ms: Some(12.0),
            network_rtt_ms: Some(25),
            video_decode_ms: Some(5.0),
            video_render_ms: None,
            ..CallPipelineTelemetry::default()
        }));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = runtime.snapshot();
            if snap.call_pipeline_telemetry.network_rtt_ms == Some(25) {
                assert_eq!(snap.call_pipeline_telemetry.audio_capture_ms, Some(12.0));
                assert_eq!(snap.call_pipeline_telemetry.video_decode_ms, Some(5.0));
                assert_eq!(snap.call_pipeline_telemetry.video_render_ms, Some(3.5));
                break;
            }
            assert!(
                tokio::time::timeout_at(deadline, rx.changed())
                    .await
                    .is_ok(),
                "timed out waiting for pipeline telemetry snapshot"
            );
        }
    }

    #[test]
    fn remote_audio_control_queue_serializes_coalesces_and_drops_stale_seq() {
        let call_id = Uuid::new_v4();
        let target_a = Uuid::new_v4();
        let target_b = Uuid::new_v4();
        let mut queue = RemoteAudioControlQueue::default();

        // First request dispatches immediately.
        let d1 = queue.enqueue(call_id, target_a, Some(-35.0), None);
        assert_eq!(
            d1,
            Some(RemoteAudioDispatch {
                seq: 1,
                req: UpdateRemoteAudioRequest {
                    vad_threshold_db: Some(-35.0),
                    mic_gain: None,
                },
            })
        );

        // Subsequent updates while seq=1 is in flight do not spawn parallel HTTP and coalesce fields.
        assert_eq!(queue.enqueue(call_id, target_a, None, Some(1.4)), None);
        assert_eq!(queue.enqueue(call_id, target_a, Some(-30.0), None), None);
        assert_eq!(queue.enqueue(call_id, target_a, None, Some(1.8)), None);

        // Another target in the same call runs independently.
        let d_other = queue.enqueue(call_id, target_b, Some(-40.0), None);
        assert_eq!(
            d_other,
            Some(RemoteAudioDispatch {
                seq: 1,
                req: UpdateRemoteAudioRequest {
                    vad_threshold_db: Some(-40.0),
                    mic_gain: None,
                },
            })
        );

        // Completing seq=1 while pending seq=4 exists suppresses stale apply and dispatches coalesced seq=4.
        let c1 = queue.complete(call_id, target_a, 1);
        assert_eq!(
            c1,
            RemoteAudioCompletion {
                apply_result: false,
                next: Some(RemoteAudioDispatch {
                    seq: 4,
                    req: UpdateRemoteAudioRequest {
                        vad_threshold_db: Some(-30.0),
                        mic_gain: Some(1.8),
                    },
                }),
            }
        );

        // Out-of-order / stale seq completions are ignored without disturbing in-flight seq=4.
        assert_eq!(
            queue.complete(call_id, target_a, 1),
            RemoteAudioCompletion {
                apply_result: false,
                next: None,
            }
        );
        assert_eq!(
            queue.complete(call_id, target_a, 2),
            RemoteAudioCompletion {
                apply_result: false,
                next: None,
            }
        );

        // Completing latest seq=4 with no pending applies result and clears in-flight state.
        assert_eq!(
            queue.complete(call_id, target_a, 4),
            RemoteAudioCompletion {
                apply_result: true,
                next: None,
            }
        );

        // Clearing queue (on call leave) drops in-flight slots so late completions are ignored.
        queue.clear();
        assert_eq!(
            queue.complete(call_id, target_b, 1),
            RemoteAudioCompletion {
                apply_result: false,
                next: None,
            }
        );
    }

    fn make_test_worker() -> (CoreWorker, watch::Receiver<Arc<AppStateSnapshot>>) {
        let state = AppState::new();
        let initial_snapshot = Arc::new(state.snapshot());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let _keep_tx = cmd_tx;
        let (_meta_notify_tx, meta_notify_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
        let worker = CoreWorker::new(
            state,
            WorkerDeps {
                storage: Arc::new(crate::traits::InMemoryStorage::new()),
                secret_store: Arc::new(crate::traits::InMemorySecretStore::new()),
                media: Arc::new(crate::traits::MockMediaEngine::new()),
                notifications: Arc::new(crate::traits::NoopNotificationSink),
                waker: Arc::new(crate::traits::CountingUiWaker::new()),
                snapshot_tx,
                cmd_rx,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default(),
        );
        (worker, snapshot_rx)
    }

    #[test]
    fn settings_migration_legacy_ptt_key_to_hotkeys() {
        let mut value = serde_json::to_value(ClientSettingsView {
            ptt_key: "Space".to_string(),
            hotkeys: None,
            ..ClientSettingsView::default()
        })
        .expect("serialize legacy settings");
        let obj = value.as_object_mut().expect("settings object");
        obj.remove("hotkeys");

        let mut parsed: ClientSettingsView =
            serde_json::from_value(value).expect("deserialize legacy settings");
        assert!(parsed.hotkeys.is_none());

        sanitize_settings(&mut parsed);
        let hotkeys = parsed.hotkeys.as_ref().expect("migrated hotkeys");
        assert_eq!(
            hotkeys.push_to_talk,
            Some(crate::traits::HotkeyBinding {
                key: crate::traits::HotkeyKey::Space,
                modifiers: crate::traits::ModifierSet::default(),
            })
        );
        assert_eq!(hotkeys.toggle_mute, None);
        assert_eq!(hotkeys.toggle_deafen, None);
        assert_eq!(parsed.ptt_key, "Space");

        // Empty or garbage legacy ptt_key falls back to KeyV when hotkeys is None.
        for bad in ["", "   ", "???", "InvalidKeyName"] {
            let mut bad_settings = ClientSettingsView {
                ptt_key: bad.to_string(),
                hotkeys: None,
                ..ClientSettingsView::default()
            };
            sanitize_settings(&mut bad_settings);
            assert_eq!(
                bad_settings
                    .hotkeys
                    .as_ref()
                    .and_then(|h| h.push_to_talk.as_ref()),
                Some(&crate::traits::HotkeyBinding {
                    key: crate::traits::HotkeyKey::KeyV,
                    modifiers: crate::traits::ModifierSet::default(),
                }),
                "bad ptt_key {bad:?} should fall back to KeyV"
            );
        }
    }

    #[test]
    fn settings_migration_respects_explicit_none_ptt_without_legacy_field() {
        let mut value = serde_json::to_value(ClientSettingsView {
            hotkeys: Some(crate::traits::GlobalHotkeysConfig {
                push_to_talk: None,
                toggle_mute: Some(crate::traits::HotkeyBinding {
                    key: crate::traits::HotkeyKey::KeyM,
                    modifiers: crate::traits::ModifierSet {
                        ctrl: true,
                        ..crate::traits::ModifierSet::default()
                    },
                }),
                toggle_deafen: None,
            }),
            ..ClientSettingsView::default()
        })
        .expect("serialize new settings");
        let obj = value.as_object_mut().expect("settings object");
        obj.remove("ptt_key");
        assert!(!obj.contains_key("ptt_key"));

        let mut parsed: ClientSettingsView =
            serde_json::from_value(value).expect("deserialize new settings without ptt_key");
        sanitize_settings(&mut parsed);

        let hotkeys = parsed.hotkeys.as_ref().expect("hotkeys preserved");
        assert_eq!(hotkeys.push_to_talk, None);
        assert_eq!(
            hotkeys.toggle_mute,
            Some(crate::traits::HotkeyBinding {
                key: crate::traits::HotkeyKey::KeyM,
                modifiers: crate::traits::ModifierSet {
                    ctrl: true,
                    ..crate::traits::ModifierSet::default()
                },
            })
        );
        assert_eq!(parsed.ptt_key, "");
    }

    #[test]
    fn sanitize_settings_clamps_screen_volumes_and_panel_height_and_dedups_hotkeys() {
        let u_neg = Uuid::new_v4();
        let u_high = Uuid::new_v4();
        let u_nan = Uuid::new_v4();
        let u_inf = Uuid::new_v4();
        let u_ninf = Uuid::new_v4();
        let u_ok = Uuid::new_v4();

        let shared_binding = crate::traits::HotkeyBinding {
            key: crate::traits::HotkeyKey::KeyV,
            modifiers: crate::traits::ModifierSet::default(),
        };
        let second_binding = crate::traits::HotkeyBinding {
            key: crate::traits::HotkeyKey::KeyM,
            modifiers: crate::traits::ModifierSet {
                ctrl: true,
                ..crate::traits::ModifierSet::default()
            },
        };

        let mut settings = ClientSettingsView {
            screen_volumes: HashMap::from([
                (u_neg, -0.5),
                (u_high, 4.2),
                (u_nan, f32::NAN),
                (u_inf, f32::INFINITY),
                (u_ninf, f32::NEG_INFINITY),
                (u_ok, 1.35),
            ]),
            call_panel_height_dp: Some(f32::NAN),
            hotkeys: Some(crate::traits::GlobalHotkeysConfig {
                push_to_talk: Some(shared_binding.clone()),
                toggle_mute: Some(shared_binding.clone()),
                toggle_deafen: Some(shared_binding.clone()),
            }),
            ..ClientSettingsView::default()
        };

        sanitize_settings(&mut settings);

        assert_eq!(settings.screen_volumes.get(&u_neg), Some(&0.0));
        assert_eq!(settings.screen_volumes.get(&u_high), Some(&2.0));
        assert_eq!(settings.screen_volumes.get(&u_nan), Some(&1.0));
        assert_eq!(settings.screen_volumes.get(&u_inf), Some(&2.0));
        assert_eq!(settings.screen_volumes.get(&u_ninf), Some(&0.0));
        assert_eq!(settings.screen_volumes.get(&u_ok), Some(&1.35));
        assert_eq!(settings.call_panel_height_dp, None);

        // Dedup priority: push_to_talk > toggle_mute > toggle_deafen.
        let hk = settings.hotkeys.as_ref().expect("hotkeys present");
        assert_eq!(hk.push_to_talk, Some(shared_binding.clone()));
        assert_eq!(hk.toggle_mute, None);
        assert_eq!(hk.toggle_deafen, None);

        // Dedup priority between toggle_mute and toggle_deafen.
        settings.hotkeys = Some(crate::traits::GlobalHotkeysConfig {
            push_to_talk: Some(shared_binding.clone()),
            toggle_mute: Some(second_binding.clone()),
            toggle_deafen: Some(second_binding.clone()),
        });
        sanitize_settings(&mut settings);
        let hk2 = settings.hotkeys.as_ref().expect("hotkeys present");
        assert_eq!(hk2.push_to_talk, Some(shared_binding));
        assert_eq!(hk2.toggle_mute, Some(second_binding));
        assert_eq!(hk2.toggle_deafen, None);

        // call_panel_height_dp edge cases.
        for bad_h in [f32::INFINITY, f32::NEG_INFINITY, 0.0, -50.0] {
            settings.call_panel_height_dp = Some(bad_h);
            sanitize_settings(&mut settings);
            assert_eq!(settings.call_panel_height_dp, None);
        }
        settings.call_panel_height_dp = Some(15.0);
        sanitize_settings(&mut settings);
        assert_eq!(settings.call_panel_height_dp, Some(80.0));

        settings.call_panel_height_dp = Some(9999.0);
        sanitize_settings(&mut settings);
        assert_eq!(settings.call_panel_height_dp, Some(2000.0));

        settings.call_panel_height_dp = Some(340.0);
        sanitize_settings(&mut settings);
        assert_eq!(settings.call_panel_height_dp, Some(340.0));
    }

    #[tokio::test]
    async fn runtime_screen_audio_warning_set_and_dismissed() {
        let (mut worker, snapshot_rx) = make_test_worker();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        worker.state.active_call = Some(crate::ui_contract::ActiveCallState {
            call_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            kind: rudis_proto::CallKind::Dm,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        });

        let cfg = crate::traits::ScreenShareConfig {
            source_id: "monitor:0".to_string(),
            source_kind: crate::traits::ScreenSourceKind::Monitor,
            resolution: crate::traits::ScreenResolution::P720,
            fps: crate::traits::ScreenFrameRate::Fps60,
            content_type: crate::traits::ScreenContentType::Smoothness,
            audio_mode: crate::traits::ScreenAudioMode::Application {
                pid: Some(1234),
                stream_id: None,
                label: Some("Game".to_string()),
            },
        };

        worker
            .handle_command(CoreCommand::StartScreenShare(cfg), &mut shutdown_rx)
            .await;
        worker
            .handle_media_event(MediaEvent::ScreenShareStarted {
                width: 1280,
                height: 720,
                fps: 60,
                audio_active: true,
            })
            .await;
        {
            let snap = snapshot_rx.borrow();
            let local = snap
                .active_call
                .as_ref()
                .and_then(|c| c.local_screen_share.as_ref())
                .expect("local_screen_share started");
            assert!(!local.starting);
            assert!(local.audio_active);
            assert_eq!(local.audio_warning, None);
        }

        worker
            .handle_media_event(MediaEvent::ScreenAudioUnavailable {
                reason: "Application audio isolation failed".to_string(),
            })
            .await;
        {
            let snap = snapshot_rx.borrow();
            let local = snap
                .active_call
                .as_ref()
                .and_then(|c| c.local_screen_share.as_ref())
                .expect("local_screen_share still active");
            assert!(!local.audio_active);
            assert_eq!(
                local.audio_warning.as_deref(),
                Some("Application audio isolation failed")
            );
        }

        worker
            .handle_command(CoreCommand::DismissScreenAudioWarning, &mut shutdown_rx)
            .await;
        {
            let snap = snapshot_rx.borrow();
            let local = snap
                .active_call
                .as_ref()
                .and_then(|c| c.local_screen_share.as_ref())
                .expect("local_screen_share remains active after dismiss");
            assert_eq!(local.audio_warning, None);
        }
    }

    #[tokio::test]
    async fn runtime_connection_quality_carries_optional_screen_stats() {
        let (mut worker, snapshot_rx) = make_test_worker();
        worker.state.active_call = Some(crate::ui_contract::ActiveCallState {
            call_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        });

        worker
            .handle_media_event(MediaEvent::ConnectionQualityChanged {
                rtt_ms: 28,
                jitter_ms: 5,
                loss_pct: 0.4,
                transport: "udp".to_string(),
                screen_codec: Some("H264".to_string()),
                screen_hw_encoder: Some(true),
                screen_bitrate_kbps: Some(4200),
                available_incoming_bitrate_kbps: None,
            })
            .await;

        {
            let snap = snapshot_rx.borrow();
            assert_eq!(snap.connection_quality.rtt_ms, Some(28));
            assert_eq!(
                snap.connection_quality.screen_codec.as_deref(),
                Some("H264")
            );
            assert_eq!(snap.connection_quality.screen_hw_encoder, Some(true));
            assert_eq!(snap.connection_quality.screen_bitrate_kbps, Some(4200));
        }

        // Stopping screen share clears optional screen stats from connection_quality.
        worker
            .handle_media_event(MediaEvent::ScreenShareStopped { reason: None })
            .await;
        {
            let snap = snapshot_rx.borrow();
            assert_eq!(snap.connection_quality.screen_codec, None);
            assert_eq!(snap.connection_quality.screen_hw_encoder, None);
            assert_eq!(snap.connection_quality.screen_bitrate_kbps, None);
        }
    }

    #[tokio::test]
    async fn runtime_clears_screen_sources_on_ws_call_ended_and_ignores_late_update() {
        let (mut worker, snapshot_rx) = make_test_worker();
        let call_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        worker.state.active_call = Some(crate::ui_contract::ActiveCallState {
            call_id,
            chat_id,
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        });

        let video = vec![crate::traits::ScreenSourceInfo {
            id: "monitor:0".to_string(),
            kind: crate::traits::ScreenSourceKind::Monitor,
            title: "Display 1".to_string(),
            app_name: None,
            pid: None,
            width: 1920,
            height: 1080,
            is_primary: true,
        }];
        let audio = vec![crate::traits::AudioAppSourceInfo {
            id: "app:1".to_string(),
            pid: Some(4242),
            stream_id: None,
            label: "Game".to_string(),
        }];

        worker
            .handle_media_event(MediaEvent::ScreenSourcesUpdated {
                video: video.clone(),
                audio: audio.clone(),
            })
            .await;
        {
            let snap = snapshot_rx.borrow();
            assert_eq!(snap.screen_sources.len(), 1);
            assert_eq!(snap.screen_audio_sources.len(), 1);
        }

        // Ending the call via WS CallEnded must clear cached screen sources.
        worker
            .handle_ws_event(WsSyncEvent::Frame(ServerWsFrame::CallEnded {
                call_id,
                chat_id,
                end_reason: Some("ended".to_string()),
            }))
            .await;
        {
            let snap = snapshot_rx.borrow();
            assert!(snap.active_call.is_none());
            assert!(snap.screen_sources.is_empty());
            assert!(snap.screen_audio_sources.is_empty());
        }

        // Late ScreenSourcesUpdated after the call ended must be ignored.
        worker
            .handle_media_event(MediaEvent::ScreenSourcesUpdated { video, audio })
            .await;
        {
            let snap = snapshot_rx.borrow();
            assert!(snap.screen_sources.is_empty());
            assert!(snap.screen_audio_sources.is_empty());
        }
    }

    #[test]
    fn persist_settings_strips_transient_ptt_active() {
        let (mut worker, _snapshot_rx) = make_test_worker();
        worker.state.settings.voice_mode = VoiceMode::PushToTalk { active: true };

        worker.persist_settings();

        let raw = worker
            .storage
            .read_file(SETTINGS_STORAGE_PATH)
            .expect("read persisted settings")
            .expect("settings.json written");
        let persisted: ClientSettingsView =
            serde_json::from_slice(&raw).expect("deserialize persisted settings");
        assert_eq!(
            persisted.voice_mode,
            VoiceMode::PushToTalk { active: false }
        );
        // Persisting must not clobber the live in-memory PTT state.
        assert_eq!(
            worker.state.settings.voice_mode,
            VoiceMode::PushToTalk { active: true }
        );
    }

    #[test]
    fn with_config_clears_transient_ptt_active_loaded_from_storage() {
        let storage = Arc::new(crate::traits::InMemoryStorage::new());
        let bad_settings = ClientSettingsView {
            voice_mode: VoiceMode::PushToTalk { active: true },
            ..ClientSettingsView::default()
        };
        let bytes = serde_json::to_vec(&bad_settings).expect("serialize bad settings");
        storage
            .write_file(SETTINGS_STORAGE_PATH, &bytes)
            .expect("write settings.json");

        let runtime = CoreRuntime::with_config(
            storage,
            Arc::new(crate::traits::InMemorySecretStore::new()),
            Arc::new(crate::traits::MockMediaEngine::new()),
            Arc::new(crate::traits::NoopNotificationSink),
            Arc::new(crate::traits::CountingUiWaker::new()),
            CoreRuntimeConfig::default(),
        )
        .expect("spawn runtime");

        assert_eq!(
            runtime.snapshot().settings.voice_mode,
            VoiceMode::PushToTalk { active: false }
        );
    }

    #[tokio::test]
    async fn update_client_settings_preserves_live_ptt_active_and_resets_from_vad() {
        let media = Arc::new(crate::traits::MockMediaEngine::new());
        let storage = Arc::new(crate::traits::InMemoryStorage::new());
        let state = AppState::new();
        let initial_snapshot = Arc::new(state.snapshot());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let _keep_tx = cmd_tx;
        let (_meta_notify_tx, meta_notify_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
        let mut worker = CoreWorker::new(
            state,
            WorkerDeps {
                storage: Arc::clone(&storage) as Arc<dyn StateStorage>,
                secret_store: Arc::new(crate::traits::InMemorySecretStore::new()),
                media: Arc::clone(&media) as Arc<dyn MediaEngine>,
                notifications: Arc::new(crate::traits::NoopNotificationSink),
                waker: Arc::new(crate::traits::CountingUiWaker::new()),
                snapshot_tx,
                cmd_rx,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default(),
        );
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        // Stale UI snapshot with active: true after SetPttActive(false) must not re-activate PTT.
        worker.state.settings.voice_mode = VoiceMode::PushToTalk { active: true };
        let stale_active = worker.state.settings.clone();
        worker
            .handle_command(CoreCommand::SetPttActive(false), &mut shutdown_rx)
            .await;
        assert_eq!(
            snapshot_rx.borrow().settings.voice_mode,
            VoiceMode::PushToTalk { active: false }
        );

        worker
            .handle_command(
                CoreCommand::UpdateClientSettings(Box::new(stale_active)),
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(
            snapshot_rx.borrow().settings.voice_mode,
            VoiceMode::PushToTalk { active: false }
        );
        assert_eq!(
            media.snapshot().voice_mode,
            VoiceMode::PushToTalk { active: false }
        );

        // Stale UI snapshot with active: false while PTT is held must preserve live active: true,
        // while persisting active: false to storage.
        worker
            .handle_command(CoreCommand::SetPttActive(true), &mut shutdown_rx)
            .await;
        let stale_inactive = ClientSettingsView {
            voice_mode: VoiceMode::PushToTalk { active: false },
            call_panel_height_dp: Some(320.0),
            ..ClientSettingsView::default()
        };
        worker
            .handle_command(
                CoreCommand::UpdateClientSettings(Box::new(stale_inactive)),
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(
            snapshot_rx.borrow().settings.voice_mode,
            VoiceMode::PushToTalk { active: true }
        );
        assert_eq!(
            media.snapshot().voice_mode,
            VoiceMode::PushToTalk { active: true }
        );
        let raw = storage
            .read_file(SETTINGS_STORAGE_PATH)
            .expect("read settings.json")
            .expect("settings.json exists");
        let persisted: ClientSettingsView =
            serde_json::from_slice(&raw).expect("parse persisted settings");
        assert_eq!(
            persisted.voice_mode,
            VoiceMode::PushToTalk { active: false }
        );

        // Switching from Vad to PushToTalk { active: true } must force active: false.
        worker.state.settings.voice_mode = VoiceMode::Vad {
            threshold_db: -42.0,
        };
        let from_vad = ClientSettingsView {
            voice_mode: VoiceMode::PushToTalk { active: true },
            ..ClientSettingsView::default()
        };
        worker
            .handle_command(
                CoreCommand::UpdateClientSettings(Box::new(from_vad)),
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(
            snapshot_rx.borrow().settings.voice_mode,
            VoiceMode::PushToTalk { active: false }
        );
        assert_eq!(
            media.snapshot().voice_mode,
            VoiceMode::PushToTalk { active: false }
        );
    }

    #[test]
    fn client_settings_deserializes_without_autoscroll_on_typing_field() {
        let mut value = serde_json::to_value(ClientSettingsView {
            autoscroll_on_typing: true,
            ..ClientSettingsView::default()
        })
        .expect("serialize settings");
        let obj = value.as_object_mut().expect("settings json object");
        obj.remove("autoscroll_on_typing");
        assert!(!obj.contains_key("autoscroll_on_typing"));

        let parsed: ClientSettingsView = serde_json::from_value(value)
            .expect("legacy settings json without autoscroll_on_typing");
        assert!(!parsed.autoscroll_on_typing);
    }

    #[test]
    fn is_seq_in_loaded_window_respects_clipped_edges() {
        let chat_id = Uuid::new_v4();
        let sender_id = Uuid::new_v4();
        let make_msg = |seq: i64| MessageDto {
            id: Uuid::new_v4(),
            chat_id,
            seq,
            sender_id,
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: format!("msg {seq}"),
            attachments: Vec::new(),
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: None,
        };
        let msgs = vec![make_msg(10), make_msg(11), make_msg(12)];

        assert!(!is_seq_in_loaded_window(&[], false, false, 10));
        assert!(!is_seq_in_loaded_window(&msgs, false, false, 9));
        assert!(!is_seq_in_loaded_window(&msgs, false, false, 13));

        // Full history: both edges are safe without refetch.
        assert!(is_seq_in_loaded_window(&msgs, false, false, 10));
        assert!(is_seq_in_loaded_window(&msgs, false, false, 11));
        assert!(is_seq_in_loaded_window(&msgs, false, false, 12));

        // Clipped older edge: seq == first.seq must refetch.
        assert!(!is_seq_in_loaded_window(&msgs, true, false, 10));
        assert!(is_seq_in_loaded_window(&msgs, true, false, 11));
        assert!(is_seq_in_loaded_window(&msgs, true, false, 12));

        // Clipped newer edge: seq == last.seq must refetch.
        assert!(is_seq_in_loaded_window(&msgs, false, true, 10));
        assert!(is_seq_in_loaded_window(&msgs, false, true, 11));
        assert!(!is_seq_in_loaded_window(&msgs, false, true, 12));

        // Both edges clipped: only interior messages are safe.
        assert!(!is_seq_in_loaded_window(&msgs, true, true, 10));
        assert!(is_seq_in_loaded_window(&msgs, true, true, 11));
        assert!(!is_seq_in_loaded_window(&msgs, true, true, 12));
    }

    #[tokio::test]
    async fn runtime_remote_audio_control_persists_settings_and_marks_peer_telemetry_dirty() {
        let (mut worker, _snapshot_rx) = make_test_worker();
        let me_id = Uuid::new_v4();
        let admin_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        worker.state.me = Some(rudis_proto::UserDto {
            id: me_id,
            username: Some("me".to_owned()),
            display_name: "Me".to_owned(),
            kind: rudis_proto::UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        });
        worker.state.active_call = Some(crate::ui_contract::ActiveCallState {
            call_id,
            chat_id,
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        });

        worker
            .handle_ws_event(WsSyncEvent::Frame(ServerWsFrame::CallRemoteAudioControl {
                call_id,
                actor_user_id: admin_id,
                target_user_id: me_id,
                vad_threshold_db_tenths: Some(-280),
                mic_gain_permille: Some(1400),
            }))
            .await;

        assert_eq!(worker.state.settings.vad_threshold, -28.0);
        assert!((worker.state.settings.mic_gain - 1.4).abs() < 1e-6);
        assert!(worker.peer_telemetry_dirty);
        let persisted = worker
            .storage
            .read_file(SETTINGS_STORAGE_PATH)
            .expect("read settings")
            .expect("settings persisted after CallRemoteAudioControl");
        let parsed: ClientSettingsView =
            serde_json::from_slice(&persisted).expect("valid persisted settings json");
        assert_eq!(parsed.vad_threshold, -28.0);
        assert!((parsed.mic_gain - 1.4).abs() < 1e-6);
    }

    #[tokio::test]
    async fn runtime_update_client_settings_resets_removed_screen_volume_to_default() {
        let (mut worker, _snapshot_rx) = make_test_worker();
        let peer_id = Uuid::new_v4();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        worker.state.settings.screen_volumes.insert(peer_id, 0.4);
        worker.state.active_call = Some(crate::ui_contract::ActiveCallState {
            call_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: vec![crate::ui_contract::CallParticipantView {
                user_id: peer_id,
                display_name: "Peer".to_owned(),
                state: rudis_proto::CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: DEFAULT_PEER_VOLUME,
                screen_sharing: true,
                screen_width: 1920,
                screen_height: 1080,
                screen_fps: 30,
                screen_audio_active: true,
                screen_local_volume: 0.4,
                rtt_ms: None,
                vad_threshold_db: None,
                mic_gain: None,
            }],
        });

        let mut next_settings = worker.state.settings.clone();
        next_settings.screen_volumes.remove(&peer_id);
        worker
            .handle_command(
                CoreCommand::UpdateClientSettings(Box::new(next_settings)),
                &mut shutdown_rx,
            )
            .await;

        assert!(!worker.state.settings.screen_volumes.contains_key(&peer_id));
        assert_eq!(
            worker
                .state
                .active_call
                .as_ref()
                .and_then(|c| c.participants.first())
                .map(|p| p.screen_local_volume),
            Some(DEFAULT_PEER_VOLUME)
        );
    }

    #[tokio::test]
    async fn runtime_leave_call_publishes_cleared_screen_sources() {
        let (mut worker, snapshot_rx) = make_test_worker();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        worker.screen_sources.push(ScreenSourceInfo {
            id: "mon-1".to_owned(),
            kind: crate::traits::ScreenSourceKind::Monitor,
            title: "Primary".to_owned(),
            app_name: None,
            pid: None,
            width: 1920,
            height: 1080,
            is_primary: true,
        });
        worker.devices_dirty = true;
        worker.publish_snapshot();
        assert_eq!(snapshot_rx.borrow().screen_sources.len(), 1);

        // LeaveCall without an active call still clears cached screen_sources and publishes snapshot.
        worker
            .handle_command(CoreCommand::LeaveCall, &mut shutdown_rx)
            .await;
        assert!(worker.screen_sources.is_empty());
        assert!(snapshot_rx.borrow().screen_sources.is_empty());
    }

    #[tokio::test]
    async fn runtime_screen_share_telemetry_records_abnormal_and_ignores_normal_stop() {
        let (mut worker, _snapshot_rx) = make_test_worker();
        worker.state.auth_phase = AuthPhase::Authenticated;
        worker.telemetry.set_enabled(true);
        worker.state.active_call = Some(crate::ui_contract::ActiveCallState {
            call_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: Some(crate::traits::LocalScreenShareState {
                config: crate::traits::ScreenShareConfig {
                    source_id: "mon-1".to_owned(),
                    source_kind: crate::traits::ScreenSourceKind::Monitor,
                    resolution: crate::traits::ScreenResolution::P1080,
                    fps: crate::traits::ScreenFrameRate::Fps30,
                    content_type: crate::traits::ScreenContentType::Smoothness,
                    audio_mode: crate::traits::ScreenAudioMode::None,
                },
                width: 1920,
                height: 1080,
                fps: 30,
                audio_active: true,
                audio_warning: None,
                starting: false,
            }),
            participants: Vec::new(),
        });

        let call_id = worker
            .state
            .active_call
            .as_ref()
            .expect("active call")
            .call_id;

        // Normal stop records a non-error ScreenShareEvent (no error_code).
        worker
            .handle_media_event(MediaEvent::ScreenShareStopped { reason: None })
            .await;

        // Audio fallback and abnormal stop emit ScreenShareEvent telemetry with error codes.
        worker
            .handle_media_event(MediaEvent::ScreenAudioUnavailable {
                reason: "PipeWire app capture unavailable".to_owned(),
            })
            .await;
        worker
            .handle_media_event(MediaEvent::ScreenShareStopped {
                reason: Some("Target window closed".to_owned()),
            })
            .await;

        let (_, events) = worker
            .telemetry
            .take_batch()
            .expect("expected screen share telemetry events");
        assert!(
            rudis_proto::validate_telemetry_batch(&TelemetryBatchRequest {
                events: events.clone(),
            })
            .is_ok()
        );
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].kind, TelemetryEventKind::ScreenShareEvent);
        assert_eq!(events[0].error_code, None);
        assert_eq!(events[0].call_id, Some(call_id));
        assert_eq!(events[1].kind, TelemetryEventKind::ScreenShareEvent);
        assert_eq!(
            events[1].error_code.as_deref(),
            Some(screen_audio_fallback_code())
        );
        assert_eq!(events[1].call_id, Some(call_id));
        assert_eq!(events[2].kind, TelemetryEventKind::ScreenShareEvent);
        assert!(
            events[2]
                .error_code
                .as_deref()
                .is_some_and(|c| c.ends_with("screen_window_closed"))
        );
        assert_eq!(events[2].call_id, Some(call_id));
    }

    #[test]
    fn permanent_ingest_error_distinguishes_poison_pill_from_retryable() {
        assert!(is_permanent_ingest_error(&HttpError::HttpStatus {
            status: 400,
            body: "bad request".to_owned(),
        }));
        assert!(is_permanent_ingest_error(&HttpError::HttpStatus {
            status: 413,
            body: "too large".to_owned(),
        }));
        assert!(is_permanent_ingest_error(&HttpError::HttpStatus {
            status: 422,
            body: "unprocessable".to_owned(),
        }));
        assert!(is_permanent_ingest_error(&HttpError::Validation(
            "invalid".to_owned()
        )));
        assert!(!is_permanent_ingest_error(&HttpError::HttpStatus {
            status: 429,
            body: "rate limited".to_owned(),
        }));
        assert!(!is_permanent_ingest_error(&HttpError::HttpStatus {
            status: 503,
            body: "unavailable".to_owned(),
        }));
        assert!(!is_permanent_ingest_error(&HttpError::Transport(
            "timeout".to_owned()
        )));
    }

    #[tokio::test]
    async fn crash_report_auto_dispatch_respects_telemetry_consent_and_scope() {
        let (mut worker, _snapshot_rx) = make_test_worker();
        worker.state.settings.telemetry_enabled = false;
        worker.state.auth_phase = AuthPhase::Authenticated;
        worker.active_telemetry_scope = Some(("https://rudis.test".to_owned(), Uuid::new_v4()));

        // With telemetry_enabled = false, media worker crash must not persist or auto-upload.
        worker.dispatch_media_worker_crash_report("worker_exited", None);
        tokio::task::yield_now().await;
        assert!(
            worker
                .storage
                .list_files(PENDING_CRASH_DIR)
                .expect("list crash dir")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn runtime_send_diagnostic_log_without_auth_reports_failed_status() {
        let (mut worker, snapshot_rx) = make_test_worker();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        worker
            .handle_command(
                CoreCommand::SendDiagnosticLog {
                    summary: None,
                    log_excerpt: None,
                },
                &mut shutdown_rx,
            )
            .await;
        assert!(matches!(
            snapshot_rx.borrow().diagnostic_report_status,
            DiagnosticReportStatus::Failed(_)
        ));
    }

    struct CountingCorruptedSecretStore {
        load_calls: AtomicUsize,
    }

    impl CountingCorruptedSecretStore {
        fn new() -> Self {
            Self {
                load_calls: AtomicUsize::new(0),
            }
        }
    }

    impl SecretStore for CountingCorruptedSecretStore {
        fn save_secret(&self, _key: &str, _bytes: &[u8]) -> Result<(), SecretStoreError> {
            Ok(())
        }

        fn load_secret(&self, _key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
            let n = self.load_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(SecretStoreError::Corrupted(
                    "AndroidKeyStore key invalidated".to_owned(),
                ))
            } else {
                Ok(None)
            }
        }

        fn delete_secret(&self, _key: &str) -> Result<(), SecretStoreError> {
            Ok(())
        }
    }

    struct RecordingCameraMedia {
        inner: crate::traits::MockMediaEngine,
        camera_calls: Mutex<Vec<(bool, Option<DeviceId>)>>,
        audio_output_calls: Mutex<Vec<Option<DeviceId>>>,
        fail_camera: Mutex<Option<String>>,
    }

    impl RecordingCameraMedia {
        fn new() -> Self {
            Self {
                inner: crate::traits::MockMediaEngine::new(),
                camera_calls: Mutex::new(Vec::new()),
                audio_output_calls: Mutex::new(Vec::new()),
                fail_camera: Mutex::new(None),
            }
        }

        fn set_fail_camera(&self, err: Option<String>) {
            *self.fail_camera.lock().unwrap_or_else(|e| e.into_inner()) = err;
        }

        fn camera_calls(&self) -> Vec<(bool, Option<DeviceId>)> {
            self.camera_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn audio_output_calls(&self) -> Vec<Option<DeviceId>> {
            self.audio_output_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    impl MediaEngine for RecordingCameraMedia {
        fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            self.inner.list_audio_inputs()
        }

        fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            self.inner.list_audio_outputs()
        }

        fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            self.inner.list_cameras()
        }

        fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
            self.inner.set_audio_input(device_id)
        }

        fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
            self.audio_output_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(device_id.clone());
            self.inner.set_audio_output(device_id)
        }

        fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
            self.inner.start_mic_test(device_id)
        }

        fn stop_mic_test(&self) -> Result<(), MediaEngineError> {
            self.inner.stop_mic_test()
        }

        fn start_camera_preview(
            &self,
            device_id: Option<DeviceId>,
        ) -> Result<(), MediaEngineError> {
            self.inner.start_camera_preview(device_id)
        }

        fn stop_camera_preview(&self) -> Result<(), MediaEngineError> {
            self.inner.stop_camera_preview()
        }

        fn join_room(
            &self,
            params: crate::traits::JoinParams,
        ) -> crate::traits::BoxFuture<'_, Result<(), MediaEngineError>> {
            self.inner.join_room(params)
        }

        fn refresh_token(
            &self,
            token: String,
        ) -> crate::traits::BoxFuture<'_, Result<(), MediaEngineError>> {
            self.inner.refresh_token(token)
        }

        fn leave_room(&self) -> crate::traits::BoxFuture<'_, Result<(), MediaEngineError>> {
            self.inner.leave_room()
        }

        fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError> {
            self.inner.set_mic_muted(muted)
        }

        fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError> {
            self.inner.set_deafened(deafened)
        }

        fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError> {
            self.inner.set_voice_mode(mode)
        }

        fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
            self.inner.set_peer_volume(user_id, gain)
        }

        fn set_camera_enabled(
            &self,
            enabled: bool,
            device_id: Option<DeviceId>,
        ) -> Result<(), MediaEngineError> {
            self.camera_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((enabled, device_id.clone()));
            if let Some(msg) = self
                .fail_camera
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return Err(MediaEngineError::OperationFailed(msg));
            }
            self.inner.set_camera_enabled(enabled, device_id)
        }

        fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent> {
            self.inner.subscribe_events()
        }

        fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
            self.inner.poll_video_frames(sink);
        }
    }

    #[tokio::test]
    async fn test_snapshot_if_changed_skips_same_revision() {
        let runtime = CoreRuntime::with_config(
            Arc::new(crate::traits::InMemoryStorage::new()),
            Arc::new(crate::traits::InMemorySecretStore::new()),
            Arc::new(crate::traits::MockMediaEngine::new()),
            Arc::new(crate::traits::NoopNotificationSink),
            Arc::new(crate::traits::CountingUiWaker::new()),
            CoreRuntimeConfig::default(),
        )
        .expect("spawn runtime");
        let mut rx = runtime.subscribe_snapshots();
        let initial = Arc::clone(&rx.borrow());
        let mut last_rev = initial.revision;
        assert!(runtime.snapshot_if_changed(&mut last_rev).is_none());

        assert!(runtime.send_command(CoreCommand::SelectDevices {
            audio_in: None,
            audio_out: None,
            camera: Some("cam-1".to_owned()),
        }));
        tokio::time::timeout(Duration::from_secs(2), rx.changed())
            .await
            .expect("snapshot update timeout")
            .expect("watch channel open");

        let updated = runtime
            .snapshot_if_changed(&mut last_rev)
            .expect("expected new Arc snapshot");
        assert!(updated.revision > initial.revision);
        assert_eq!(last_rev, updated.revision);
        assert!(Arc::ptr_eq(&updated, &rx.borrow()));
        assert!(runtime.snapshot_if_changed(&mut last_rev).is_none());
    }

    #[tokio::test]
    async fn test_corrupted_secret_store_read_once_shows_warning_on_auth() {
        let secret_store = Arc::new(CountingCorruptedSecretStore::new());
        let runtime = CoreRuntime::with_config(
            Arc::new(crate::traits::InMemoryStorage::new()),
            Arc::clone(&secret_store) as Arc<dyn SecretStore>,
            Arc::new(crate::traits::MockMediaEngine::new()),
            Arc::new(crate::traits::NoopNotificationSink),
            Arc::new(crate::traits::CountingUiWaker::new()),
            CoreRuntimeConfig::default(),
        )
        .expect("spawn runtime");

        let mut rx = runtime.subscribe_snapshots();
        assert!(runtime.send_command(CoreCommand::RefreshDevices));
        tokio::time::timeout(Duration::from_secs(2), rx.changed())
            .await
            .expect("startup + refresh timeout")
            .expect("watch channel open");

        assert_eq!(secret_store.load_calls.load(Ordering::SeqCst), 1);
        let snap = runtime.snapshot();
        assert_eq!(snap.auth_phase, AuthPhase::LoggedOut);
        assert!(snap.secret_store_warning.is_some());
    }

    #[tokio::test]
    async fn test_select_devices_switches_active_camera_and_rolls_back_on_error() {
        let media = Arc::new(RecordingCameraMedia::new());
        let mut worker = CoreWorker::new(
            AppState::new(),
            WorkerDeps {
                storage: Arc::new(crate::traits::InMemoryStorage::new()),
                secret_store: Arc::new(crate::traits::InMemorySecretStore::new()),
                media: Arc::clone(&media) as Arc<dyn MediaEngine>,
                notifications: Arc::new(crate::traits::NoopNotificationSink),
                waker: Arc::new(crate::traits::CountingUiWaker::new()),
                snapshot_tx: watch::channel(Arc::new(AppState::new().snapshot())).0,
                cmd_rx: mpsc::unbounded_channel().1,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx: mpsc::unbounded_channel().1,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default(),
        );
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        worker.state.settings.selected_camera = Some("front".to_owned());
        worker.state.active_call = Some(ActiveCallState {
            call_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: true,
            local_screen_share: None,
            participants: Vec::new(),
        });

        worker
            .handle_command(
                CoreCommand::SelectDevices {
                    audio_in: None,
                    audio_out: None,
                    camera: Some("back".to_owned()),
                },
                &mut shutdown_rx,
            )
            .await;

        assert_eq!(media.camera_calls(), vec![(true, Some("back".to_owned()))]);
        assert_eq!(
            worker.state.settings.selected_camera.as_deref(),
            Some("back")
        );
        assert!(worker.state.status_banner.is_none());

        media.set_fail_camera(Some("camera busy".to_owned()));
        worker
            .handle_command(
                CoreCommand::SelectDevices {
                    audio_in: None,
                    audio_out: None,
                    camera: Some("wide".to_owned()),
                },
                &mut shutdown_rx,
            )
            .await;

        assert_eq!(
            worker.state.settings.selected_camera.as_deref(),
            Some("back")
        );
        assert!(worker.state.status_banner.is_some());
        assert!(
            worker
                .state
                .active_call
                .as_ref()
                .is_some_and(|c| c.camera_on)
        );
    }

    #[tokio::test]
    async fn test_audio_output_switched_event_updates_snapshot() {
        let (mut worker, snapshot_rx) = make_test_worker();
        worker
            .handle_media_event(MediaEvent::AudioOutputSwitched(Some(
                "bluetooth".to_owned(),
            )))
            .await;
        assert_eq!(
            snapshot_rx.borrow().active_audio_output.as_deref(),
            Some("bluetooth")
        );
    }

    #[tokio::test]
    async fn test_select_audio_output_reapplies_when_active_output_diverged() {
        let media = Arc::new(RecordingCameraMedia::new());
        let mut worker = CoreWorker::new(
            AppState::new(),
            WorkerDeps {
                storage: Arc::new(crate::traits::InMemoryStorage::new()),
                secret_store: Arc::new(crate::traits::InMemorySecretStore::new()),
                media: Arc::clone(&media) as Arc<dyn MediaEngine>,
                notifications: Arc::new(crate::traits::NoopNotificationSink),
                waker: Arc::new(crate::traits::CountingUiWaker::new()),
                snapshot_tx: watch::channel(Arc::new(AppState::new().snapshot())).0,
                cmd_rx: mpsc::unbounded_channel().1,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx: mpsc::unbounded_channel().1,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default(),
        );
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        worker.state.settings.selected_audio_output = Some("speaker".to_owned());
        worker.state.active_audio_output = Some("bluetooth:1".to_owned());

        worker
            .handle_command(
                CoreCommand::SelectDevices {
                    audio_in: None,
                    audio_out: Some("speaker".to_owned()),
                    camera: None,
                },
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(media.audio_output_calls(), vec![Some("speaker".to_owned())]);

        // Changing camera must NOT re-apply audio_out when selected_audio_output did not change.
        worker
            .handle_command(
                CoreCommand::SelectDevices {
                    audio_in: None,
                    audio_out: Some("speaker".to_owned()),
                    camera: Some("cam-1".to_owned()),
                },
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(media.audio_output_calls(), vec![Some("speaker".to_owned())]);

        // UpdateClientSettings with the same selected_audio_output must NOT re-apply audio_out.
        let mut updated_settings = worker.state.settings.clone();
        updated_settings.selected_audio_output = Some("speaker".to_owned());
        worker
            .handle_command(
                CoreCommand::UpdateClientSettings(Box::new(updated_settings)),
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(media.audio_output_calls(), vec![Some("speaker".to_owned())]);
    }

    #[test]
    fn test_for_android_config_limits() {
        let cfg = CoreRuntimeConfig::for_android(
            "Pixel 9".to_owned(),
            Some("https://rudis.test".to_owned()),
            "Android 15 (API 35)".to_owned(),
        );
        assert_eq!(cfg.decoded_image_cache_bytes, 16 * 1024 * 1024);
        assert_eq!(cfg.gif_compact_cache_bytes, 16 * 1024 * 1024);
        assert_eq!(cfg.gif_animated_cache_bytes, 16 * 1024 * 1024);
        assert_eq!(cfg.avatar_image_cache_bytes, 8 * 1024 * 1024);
        assert_eq!(cfg.max_decoded_image_dim, Some(1600));
        assert_eq!(cfg.target_platform, "android-aarch64");
        assert_eq!(cfg.os_version.as_deref(), Some("Android 15 (API 35)"));
        assert_eq!(cfg.device_label, "Pixel 9");
        assert_eq!(
            cfg.default_server_url.as_deref(),
            Some("https://rudis.test")
        );
    }

    #[test]
    fn test_state_storage_default_exists_and_resolve_path() {
        let storage = crate::traits::InMemoryStorage::new();
        assert_eq!(storage.resolve_path("cache/item.bin"), None);
        assert!(!storage.exists_file("cache/item.bin"));
        storage
            .write_file("cache/item.bin", b"payload")
            .expect("write file");
        assert!(storage.exists_file("cache/item.bin"));
        assert_eq!(storage.resolve_path("cache/item.bin"), None);
    }

    #[tokio::test]
    async fn test_select_devices_camera_outside_call_or_camera_off_does_not_enable_camera() {
        let media = Arc::new(RecordingCameraMedia::new());
        let mut worker = CoreWorker::new(
            AppState::new(),
            WorkerDeps {
                storage: Arc::new(crate::traits::InMemoryStorage::new()),
                secret_store: Arc::new(crate::traits::InMemorySecretStore::new()),
                media: Arc::clone(&media) as Arc<dyn MediaEngine>,
                notifications: Arc::new(crate::traits::NoopNotificationSink),
                waker: Arc::new(crate::traits::CountingUiWaker::new()),
                snapshot_tx: watch::channel(Arc::new(AppState::new().snapshot())).0,
                cmd_rx: mpsc::unbounded_channel().1,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx: mpsc::unbounded_channel().1,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default(),
        );
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        worker
            .handle_command(
                CoreCommand::SelectDevices {
                    audio_in: None,
                    audio_out: None,
                    camera: Some("front".to_owned()),
                },
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(
            worker.state.settings.selected_camera.as_deref(),
            Some("front")
        );
        assert!(media.camera_calls().is_empty());

        worker.state.active_call = Some(ActiveCallState {
            call_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            kind: rudis_proto::CallKind::Group,
            status: rudis_proto::CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        });
        worker
            .handle_command(
                CoreCommand::SelectDevices {
                    audio_in: None,
                    audio_out: None,
                    camera: Some("back".to_owned()),
                },
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(
            worker.state.settings.selected_camera.as_deref(),
            Some("back")
        );
        assert!(media.camera_calls().is_empty());
    }

    #[test]
    fn is_media_worker_crash_reason_matches_exit_status_suffixes_and_rejects_normal_leave() {
        assert!(is_media_worker_crash_reason("worker_exited"));
        assert!(is_media_worker_crash_reason(
            "worker_exited:signal=11(SIGSEGV)"
        ));
        assert!(is_media_worker_crash_reason("worker_exited:code=1"));
        assert!(is_media_worker_crash_reason("worker_crashed"));
        assert!(!is_media_worker_crash_reason("user_left"));
        assert!(!is_media_worker_crash_reason("normal_disconnect"));
    }

    #[test]
    fn read_media_worker_log_tail_reads_truncates_and_handles_missing_file() {
        assert_eq!(read_media_worker_log_tail(None), None);

        let dir = std::env::temp_dir().join(format!("rudis-worker-log-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp log dir");
        let desktop_log = dir.join("rudis-desktop.log");
        let worker_log = dir.join(MEDIA_WORKER_LOG_FILENAME);

        // Missing worker log returns None gracefully.
        assert_eq!(read_media_worker_log_tail(Some(&desktop_log)), None);
        assert_eq!(
            build_media_worker_crash_extra_context(
                "worker_exited:signal=11(SIGSEGV)",
                Some(&desktop_log)
            ),
            "worker_reason: worker_exited:signal=11(SIGSEGV)"
        );

        // Existing small worker log is returned and embedded in extra_context.
        std::fs::write(&worker_log, "line1: started\nline2: crash near audio\n")
            .expect("write small worker log");
        let small_tail =
            read_media_worker_log_tail(Some(&desktop_log)).expect("expected small worker tail");
        assert!(small_tail.contains("line1: started"));
        assert!(small_tail.contains("line2: crash near audio"));
        let extra = build_media_worker_crash_extra_context(
            "worker_exited:signal=11(SIGSEGV)",
            Some(&desktop_log),
        );
        assert!(extra.contains("worker_reason: worker_exited:signal=11(SIGSEGV)"));
        assert!(extra.contains("--- rudis-media-worker.log (tail) ---"));
        assert!(extra.contains("line2: crash near audio"));

        // Oversized worker log (> 12 KiB) is truncated from the head, preserving the tail.
        let mut big = String::new();
        for idx in 0..400 {
            big.push_str(&format!(
                "worker-entry-{idx:04}: payload-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"
            ));
        }
        assert!(big.len() > MEDIA_WORKER_CRASH_LOG_BYTES);
        std::fs::write(&worker_log, &big).expect("write oversized worker log");

        let big_tail =
            read_media_worker_log_tail(Some(&desktop_log)).expect("expected truncated worker tail");
        assert!(big_tail.len() <= MEDIA_WORKER_CRASH_LOG_BYTES);
        assert!(big_tail.contains("worker-entry-0399"));
        assert!(!big_tail.contains("worker-entry-0000"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_refresh_outcome_ignores_stale_session_epoch_and_drains_on_session_change() {
        use rudis_proto::{UserDto, UserKind};

        let (mut worker, _snapshot_rx) = make_test_worker();
        let http = HttpClient::new("http://127.0.0.1:1").expect("build http client");
        worker.http = Some(http);

        // Session A active at epoch 1.
        worker.bump_session_epoch();
        let epoch_a = worker.session_epoch;
        let user_a = Uuid::new_v4();
        let session_a = Uuid::new_v4();
        worker.state.on_authenticated(
            "http://127.0.0.1:1".to_string(),
            AuthResponse {
                user: UserDto {
                    id: user_a,
                    username: Some("alice".to_string()),
                    display_name: "Alice".to_string(),
                    kind: UserKind::Registered,
                    is_admin: false,
                    disabled_at: None,
                    created_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                tokens: AuthTokensDto {
                    access_token: "access-a".to_string(),
                    refresh_token: "refresh-a".to_string(),
                    expires_in_secs: 900,
                    session_id: session_a,
                },
            },
            worker.secret_store.as_ref(),
            Arc::clone(&worker.storage),
        );

        // Queue a pending refresh from session A before switching sessions.
        let stale_session_a_rotated = Uuid::new_v4();
        worker
            .token_refresh_tx
            .send(TokenRefreshOutcome {
                session_epoch: epoch_a,
                tokens: SessionTokens {
                    access_token: "access-a-rotated".to_string(),
                    refresh_token: "refresh-a-rotated".to_string(),
                    session_id: stale_session_a_rotated,
                    expires_in_secs: 900,
                },
            })
            .expect("queue stale token refresh");

        // Switch to session B: bump_session_epoch must advance epoch and drain queued refreshes.
        worker.bump_session_epoch();
        let epoch_b = worker.session_epoch;
        assert!(epoch_b > epoch_a);
        assert!(
            worker.token_refresh_rx.try_recv().is_err(),
            "bump_session_epoch must drain stale token_refresh_rx items"
        );

        let user_b = Uuid::new_v4();
        let session_b = Uuid::new_v4();
        worker.state.on_authenticated(
            "http://127.0.0.1:1".to_string(),
            AuthResponse {
                user: UserDto {
                    id: user_b,
                    username: Some("bob".to_string()),
                    display_name: "Bob".to_string(),
                    kind: UserKind::Registered,
                    is_admin: false,
                    disabled_at: None,
                    created_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                tokens: AuthTokensDto {
                    access_token: "access-b".to_string(),
                    refresh_token: "refresh-b".to_string(),
                    expires_in_secs: 900,
                    session_id: session_b,
                },
            },
            worker.secret_store.as_ref(),
            Arc::clone(&worker.storage),
        );

        // Late in-flight refresh from session A arrives after session B is active: must be ignored.
        worker.handle_token_refresh_outcome(TokenRefreshOutcome {
            session_epoch: epoch_a,
            tokens: SessionTokens {
                access_token: "access-a-late".to_string(),
                refresh_token: "refresh-a-late".to_string(),
                session_id: stale_session_a_rotated,
                expires_in_secs: 900,
            },
        });
        assert_eq!(worker.state.session_id, Some(session_b));
        let stored_after_stale = AppState::load_stored_session(worker.secret_store.as_ref())
            .expect("session B stored secret");
        assert_eq!(stored_after_stale.user_id, user_b);
        assert_eq!(stored_after_stale.session_id, session_b);
        assert_eq!(stored_after_stale.refresh_token, "refresh-b");

        // Fresh refresh matching current session B epoch must be applied.
        let session_b_rotated = Uuid::new_v4();
        worker.handle_token_refresh_outcome(TokenRefreshOutcome {
            session_epoch: epoch_b,
            tokens: SessionTokens {
                access_token: "access-b-rotated".to_string(),
                refresh_token: "refresh-b-rotated".to_string(),
                session_id: session_b_rotated,
                expires_in_secs: 900,
            },
        });
        assert_eq!(worker.state.session_id, Some(session_b_rotated));
        let stored_after_fresh = AppState::load_stored_session(worker.secret_store.as_ref())
            .expect("rotated session B stored secret");
        assert_eq!(stored_after_fresh.user_id, user_b);
        assert_eq!(stored_after_fresh.session_id, session_b_rotated);
        assert_eq!(stored_after_fresh.refresh_token, "refresh-b-rotated");
    }

    #[tokio::test]
    async fn shutdown_drains_pending_token_refreshes_for_current_epoch_and_ignores_stale() {
        use rudis_proto::{UserDto, UserKind};

        let (mut worker, _snapshot_rx) = make_test_worker();
        let user_id = Uuid::new_v4();
        let initial_session_id = Uuid::new_v4();
        let stale_epoch = worker.session_epoch;
        worker.bump_session_epoch();
        let current_epoch = worker.session_epoch;

        let http = HttpClient::new("http://127.0.0.1:1").expect("http client");
        worker.http = Some(http);
        worker.state.on_authenticated(
            "http://127.0.0.1:1".to_string(),
            AuthResponse {
                user: UserDto {
                    id: user_id,
                    username: Some("alice".to_string()),
                    display_name: "Alice".to_string(),
                    kind: UserKind::Registered,
                    is_admin: false,
                    disabled_at: None,
                    created_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                tokens: AuthTokensDto {
                    access_token: "access-1".to_string(),
                    refresh_token: "refresh-1".to_string(),
                    expires_in_secs: 900,
                    session_id: initial_session_id,
                },
            },
            worker.secret_store.as_ref(),
            Arc::clone(&worker.storage),
        );

        let stale_session_id = Uuid::new_v4();
        let rotated_session_id = Uuid::new_v4();
        worker
            .token_refresh_tx
            .send(TokenRefreshOutcome {
                session_epoch: stale_epoch,
                tokens: SessionTokens {
                    access_token: "access-stale".to_string(),
                    refresh_token: "refresh-stale".to_string(),
                    session_id: stale_session_id,
                    expires_in_secs: 900,
                },
            })
            .expect("queue stale refresh");
        worker
            .token_refresh_tx
            .send(TokenRefreshOutcome {
                session_epoch: current_epoch,
                tokens: SessionTokens {
                    access_token: "access-rotated".to_string(),
                    refresh_token: "refresh-rotated".to_string(),
                    session_id: rotated_session_id,
                    expires_in_secs: 900,
                },
            })
            .expect("queue current refresh");

        let (shutdown_tx, shutdown_rx) = watch::channel(true);
        drop(shutdown_tx);
        worker.run(shutdown_rx).await;

        assert_eq!(worker.state.session_id, Some(rotated_session_id));
        let stored = AppState::load_stored_session(worker.secret_store.as_ref())
            .expect("rotated session must be persisted on shutdown");
        assert_eq!(stored.user_id, user_id);
        assert_eq!(stored.session_id, rotated_session_id);
        assert_eq!(stored.refresh_token, "refresh-rotated");
    }

    #[tokio::test]
    async fn call_start_and_accept_switch_ws_ping_to_active_when_unfocused_or_backgrounded_and_restore_on_leave()
     {
        use axum::extract::Path;
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::{Json, Router};
        use rudis_proto::{
            CallDto, CallKind, CallParticipantDto, CallParticipantState, CallStatus,
            StartCallResponse, UserDto, UserKind,
        };
        use tokio::net::TcpListener;

        let user_id = Uuid::new_v4();
        let peer_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();
        let start_call_id = Uuid::new_v4();
        let accept_call_id = Uuid::new_v4();

        let make_response = move |call_id: Uuid| {
            Json(StartCallResponse {
                call: CallDto {
                    id: call_id,
                    chat_id,
                    kind: CallKind::Dm,
                    status: CallStatus::Active,
                    started_by: user_id,
                    livekit_room: format!("room-{call_id}"),
                    started_at: Utc::now(),
                    activated_at: Some(Utc::now()),
                    ended_at: None,
                    end_reason: None,
                    participants: vec![CallParticipantDto {
                        user_id,
                        state: CallParticipantState::Joined,
                        joined_at: Some(Utc::now()),
                        muted: false,
                        deafened: false,
                        camera_on: false,
                    }],
                },
                livekit_url: "ws://127.0.0.1:7880".to_string(),
                token: "test-token".to_string(),
                expires_in_secs: 300,
            })
        };

        let app = Router::new()
            .route(
                "/api/v1/chats/{chat_id}/calls",
                post(move || async move { make_response(start_call_id) }),
            )
            .route(
                "/api/v1/calls/{call_id}/accept",
                post(move |Path(call_id): Path<Uuid>| async move { make_response(call_id) }),
            )
            .route(
                "/api/v1/calls/{call_id}/leave",
                post(|| async { StatusCode::NO_CONTENT }),
            );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind call mock server");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let server_url = format!("http://{addr}");
        let http = HttpClient::new(&server_url).expect("http client");
        http.set_tokens(Some(SessionTokens {
            access_token: "access-token".to_string(),
            refresh_token: "refresh-token".to_string(),
            session_id: Uuid::new_v4(),
            expires_in_secs: 900,
        }))
        .await;

        let (mut worker, _snapshot_rx) = make_test_worker();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        worker.http = Some(http.clone());
        worker.state.on_authenticated(
            server_url,
            AuthResponse {
                user: UserDto {
                    id: user_id,
                    username: Some("alice".to_string()),
                    display_name: "Alice".to_string(),
                    kind: UserKind::Registered,
                    is_admin: false,
                    disabled_at: None,
                    created_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                tokens: AuthTokensDto {
                    access_token: "access-token".to_string(),
                    refresh_token: "refresh-token".to_string(),
                    expires_in_secs: 900,
                    session_id: Uuid::new_v4(),
                },
            },
            worker.secret_store.as_ref(),
            Arc::clone(&worker.storage),
        );
        worker.spawn_ws_sync(http);

        // Case 1: window unfocused -> WS ping is background (30s), StartCall switches it to active
        // (10s), and LeaveCall restores it to background (30s).
        worker
            .handle_command(CoreCommand::SetWindowFocused(false), &mut shutdown_rx)
            .await;
        assert!(
            !worker
                .ws_handle
                .as_ref()
                .expect("ws_handle present")
                .is_ping_interval_active(),
            "unfocused idle state must use background 30s WS ping"
        );

        worker
            .handle_command(
                CoreCommand::StartCall {
                    chat_id,
                    with_video: false,
                },
                &mut shutdown_rx,
            )
            .await;
        assert!(
            worker.state.active_call.is_some(),
            "StartCall must activate active_call"
        );
        assert!(
            worker
                .ws_handle
                .as_ref()
                .expect("ws_handle present")
                .is_ping_interval_active(),
            "StartCall while unfocused must switch WS ping to active 10s"
        );

        worker
            .handle_command(CoreCommand::LeaveCall, &mut shutdown_rx)
            .await;
        assert!(worker.state.active_call.is_none());
        assert!(
            !worker
                .ws_handle
                .as_ref()
                .expect("ws_handle present")
                .is_ping_interval_active(),
            "LeaveCall while unfocused must restore WS ping to background 30s"
        );

        // Case 2: app backgrounded with incoming call (so WS stays alive) -> WS ping is background
        // (30s), AcceptCall switches it to active (10s), and LeaveCall restores background (30s)
        // when returning to unfocused foreground.
        worker.state.incoming_call = Some(crate::ui_contract::IncomingCallState {
            call_id: accept_call_id,
            chat_id,
            caller_id: peer_id,
            caller_name: "Bob".to_string(),
            with_video: false,
            received_at: Utc::now(),
        });
        worker
            .handle_command(CoreCommand::SetAppForeground(false), &mut shutdown_rx)
            .await;
        assert!(
            worker.ws_handle.is_some(),
            "incoming call must keep WS alive while app is in background"
        );
        assert!(
            !worker
                .ws_handle
                .as_ref()
                .expect("ws_handle present")
                .is_ping_interval_active(),
            "backgrounded incoming-call state before accept must use 30s WS ping"
        );

        worker
            .handle_command(
                CoreCommand::AcceptCall {
                    call_id: accept_call_id,
                    with_video: false,
                },
                &mut shutdown_rx,
            )
            .await;
        assert!(
            worker.state.active_call.is_some(),
            "AcceptCall must activate active_call"
        );
        assert!(
            worker
                .ws_handle
                .as_ref()
                .expect("ws_handle present")
                .is_ping_interval_active(),
            "AcceptCall while app_in_background must switch WS ping to active 10s"
        );

        // Bring app back to unfocused foreground and leave the call -> must restore 30s cadence.
        worker
            .handle_command(CoreCommand::SetAppForeground(true), &mut shutdown_rx)
            .await;
        worker
            .handle_command(CoreCommand::LeaveCall, &mut shutdown_rx)
            .await;
        assert!(worker.state.active_call.is_none());
        assert!(
            !worker
                .ws_handle
                .as_ref()
                .expect("ws_handle present")
                .is_ping_interval_active(),
            "LeaveCall after AcceptCall must restore WS ping to background 30s"
        );

        if let Some(ws) = worker.ws_handle.take() {
            ws.stop();
        }
        server_task.abort();
    }

    #[test]
    fn maybe_notify_message_not_suppressed_when_app_in_background() {
        struct RecordingNotificationSink {
            notified: AtomicUsize,
            sounds: AtomicUsize,
        }

        impl NotificationSink for RecordingNotificationSink {
            fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {
                self.notified.fetch_add(1, Ordering::Relaxed);
            }
            fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {}
            fn stop_ringtone(&self) {}
            fn play_message_sound(&self) {
                self.sounds.fetch_add(1, Ordering::Relaxed);
            }
            fn set_unread_badge(&self, _count: u32) {}
        }

        let sink = Arc::new(RecordingNotificationSink {
            notified: AtomicUsize::new(0),
            sounds: AtomicUsize::new(0),
        });
        let mut state = AppState::new();
        let chat_id = Uuid::new_v4();
        let sender_id = Uuid::new_v4();
        state.selected_chat_id = Some(chat_id);
        state.settings.notifications_enabled = true;
        state.settings.sounds_enabled = true;

        let initial_snapshot = Arc::new(state.snapshot());
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_meta_notify_tx, meta_notify_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, _snapshot_rx) = watch::channel(initial_snapshot);
        let mut worker = CoreWorker::new(
            state,
            WorkerDeps {
                storage: Arc::new(crate::traits::InMemoryStorage::new()),
                secret_store: Arc::new(crate::traits::InMemorySecretStore::new()),
                media: Arc::new(crate::traits::MockMediaEngine::new()),
                notifications: Arc::clone(&sink) as Arc<dyn NotificationSink>,
                waker: Arc::new(crate::traits::CountingUiWaker::new()),
                snapshot_tx,
                cmd_rx,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default(),
        );

        // Foreground + focused on selected chat -> suppressed.
        worker.window_focused = true;
        worker.app_in_background = false;
        worker.maybe_notify_message(chat_id, sender_id, "hello", false);
        assert_eq!(sink.notified.load(Ordering::Relaxed), 0);
        assert_eq!(sink.sounds.load(Ordering::Relaxed), 0);

        // Android background: window_focused stays true, app_in_background is true -> must notify.
        worker.window_focused = true;
        worker.app_in_background = true;
        worker.maybe_notify_message(chat_id, sender_id, "hello in bg", false);
        assert_eq!(sink.notified.load(Ordering::Relaxed), 1);
        assert_eq!(sink.sounds.load(Ordering::Relaxed), 1);

        // Unfocused foreground -> must notify.
        worker.window_focused = false;
        worker.app_in_background = false;
        worker.maybe_notify_message(chat_id, sender_id, "hello unfocused", false);
        assert_eq!(sink.notified.load(Ordering::Relaxed), 2);
        assert_eq!(sink.sounds.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn spawn_load_attachment_deduplicates_in_flight_and_clears_on_completion() {
        let (mut worker, _snapshot_rx) = make_test_worker();
        let http = HttpClient::new("http://127.0.0.1:1").expect("http client");
        let attachment_id = Uuid::new_v4();
        let epoch = worker.session_epoch;

        worker.spawn_load_attachment(http.clone(), attachment_id, None);
        assert_eq!(worker.in_flight_download_tasks.len(), 1);
        assert!(worker.in_flight_attachments.contains(&attachment_id));

        // Duplicate requests while in flight must not spawn extra tasks.
        worker.spawn_load_attachment(http.clone(), attachment_id, None);
        worker.spawn_load_attachment(http.clone(), attachment_id, None);
        assert_eq!(worker.in_flight_download_tasks.len(), 1);

        // Stale outcome from another session epoch must not clear the current in-flight guard.
        let first_task_id = *worker
            .in_flight_download_tasks
            .keys()
            .next()
            .expect("task id");
        worker
            .handle_attachment_op_outcome(AttachmentOpOutcome::Download {
                session_epoch: epoch.wrapping_add(99),
                task_id: u64::MAX,
                attachment_id,
                result: Err("stale".to_string()),
                cache_total_bytes: None,
            })
            .await;
        assert!(worker.in_flight_attachments.contains(&attachment_id));

        // Completing the download clears the guard and allows a subsequent request.
        worker
            .handle_attachment_op_outcome(AttachmentOpOutcome::Download {
                session_epoch: epoch,
                task_id: first_task_id,
                attachment_id,
                result: Ok(DownloadedAttachment {
                    local_path: Some("cache/att.bin".to_string()),
                }),
                cache_total_bytes: None,
            })
            .await;
        assert!(!worker.in_flight_attachments.contains(&attachment_id));
        assert!(worker.in_flight_download_tasks.is_empty());

        worker.spawn_load_attachment(http, attachment_id, None);
        assert_eq!(worker.in_flight_download_tasks.len(), 1);
        assert!(worker.in_flight_attachments.contains(&attachment_id));

        // Session epoch bump (logout / session revoked) aborts tasks and clears the guard.
        worker.bump_session_epoch();
        assert!(worker.in_flight_attachments.is_empty());
        assert!(worker.in_flight_download_tasks.is_empty());
    }

    #[tokio::test]
    async fn logout_session_revoked_and_clear_media_cache_clear_part_storage() {
        let part_storage = Arc::new(crate::traits::MemoryPartFileStorage::new());
        let state = AppState::new();
        let initial_snapshot = Arc::new(state.snapshot());
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_meta_notify_tx, meta_notify_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, _snapshot_rx) = watch::channel(initial_snapshot);
        let mut worker = CoreWorker::new(
            state,
            WorkerDeps {
                storage: Arc::new(crate::traits::InMemoryStorage::new()),
                secret_store: Arc::new(crate::traits::InMemorySecretStore::new()),
                media: Arc::new(crate::traits::MockMediaEngine::new()),
                notifications: Arc::new(crate::traits::NoopNotificationSink),
                waker: Arc::new(crate::traits::CountingUiWaker::new()),
                snapshot_tx,
                cmd_rx,
                render_telemetry: Arc::new(SharedRenderTelemetry::default()),
                client_log_path: Arc::new(Mutex::new(None)),
                telemetry_retry_base_delay: Arc::new(Mutex::new(
                    DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
                )),
                effective_network_mode: Arc::new(Mutex::new(EffectiveNetworkMode::Normal)),
                meta_notify_rx,
                startup_stored_session: Ok(None),
            },
            CoreRuntimeConfig::default()
                .with_part_storage(Arc::clone(&part_storage) as Arc<dyn PartFileStorage>),
        );

        part_storage.append_chunk("att-logout", b"chunk").unwrap();
        part_storage.write_meta("att-logout", b"meta").unwrap();
        worker.handle_logout().await;
        assert_eq!(part_storage.file_len("att-logout").unwrap(), 0);
        assert_eq!(part_storage.read_meta("att-logout").unwrap(), None);

        part_storage.append_chunk("att-revoked", b"chunk").unwrap();
        part_storage.write_meta("att-revoked", b"meta").unwrap();
        worker
            .handle_session_revoked("Session revoked".to_string())
            .await;
        assert_eq!(part_storage.file_len("att-revoked").unwrap(), 0);
        assert_eq!(part_storage.read_meta("att-revoked").unwrap(), None);

        part_storage.append_chunk("att-cache", b"chunk").unwrap();
        part_storage.write_meta("att-cache", b"meta").unwrap();
        let http = HttpClient::new("http://127.0.0.1:1").expect("http client");
        let in_flight_id = Uuid::new_v4();
        worker.spawn_load_attachment(http, in_flight_id, None);
        assert_eq!(worker.in_flight_download_tasks.len(), 1);
        assert!(worker.in_flight_attachments.contains(&in_flight_id));
        assert!(matches!(
            worker.state.attachment_states.get(&in_flight_id),
            Some(AttachmentLoadState::Loading { .. })
        ));
        worker.spawn_clear_media_cache();
        assert!(worker.in_flight_download_tasks.is_empty());
        assert!(worker.in_flight_attachments.is_empty());
        assert_eq!(
            worker.state.attachment_states.get(&in_flight_id),
            Some(&AttachmentLoadState::Idle)
        );
        let outcome = tokio::time::timeout(Duration::from_secs(2), worker.attachment_op_rx.recv())
            .await
            .expect("clear media cache outcome")
            .expect("channel open");
        worker.handle_attachment_op_outcome(outcome).await;
        assert_eq!(part_storage.file_len("att-cache").unwrap(), 0);
        assert_eq!(part_storage.read_meta("att-cache").unwrap(), None);
    }

    #[tokio::test]
    async fn remove_pending_upload_removes_matching_and_ignores_missing() {
        let (mut worker, snapshot_rx) = make_test_worker();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let chat_id = Uuid::new_v4();
        let uploader_id = Uuid::new_v4();
        let keep_id = Uuid::new_v4();
        let remove_id = Uuid::new_v4();
        let missing_id = Uuid::new_v4();

        let make_att = |id: Uuid, name: &str| AttachmentDto {
            id,
            chat_id,
            uploader_id,
            kind: rudis_proto::AttachmentKind::File,
            original_filename: name.to_string(),
            mime_type: "application/octet-stream".to_string(),
            size_bytes: 128,
            width: None,
            height: None,
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        };

        worker
            .state
            .pending_uploads
            .push(make_att(keep_id, "keep.bin"));
        worker
            .state
            .pending_uploads
            .push(make_att(remove_id, "remove.bin"));
        worker.commit();
        let rev_before = snapshot_rx.borrow().revision;

        // Removing a non-existent attachment ID is a safe no-op and does not bump revision.
        worker
            .handle_command(
                CoreCommand::RemovePendingUpload {
                    attachment_id: missing_id,
                },
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(worker.state.pending_uploads.len(), 2);
        assert_eq!(snapshot_rx.borrow().revision, rev_before);

        // Removing an existing attachment ID removes only that entry and publishes a new snapshot.
        worker
            .handle_command(
                CoreCommand::RemovePendingUpload {
                    attachment_id: remove_id,
                },
                &mut shutdown_rx,
            )
            .await;
        assert_eq!(worker.state.pending_uploads.len(), 1);
        assert_eq!(worker.state.pending_uploads[0].id, keep_id);
        let snap = snapshot_rx.borrow().clone();
        assert!(snap.revision > rev_before);
        assert_eq!(snap.pending_uploads.len(), 1);
        assert_eq!(snap.pending_uploads[0].id, keep_id);
    }

    #[tokio::test]
    async fn clear_media_cache_aborts_downloads_and_previews_but_preserves_uploads() {
        let (mut worker, _snapshot_rx) = make_test_worker();
        let http = HttpClient::new("http://127.0.0.1:1").expect("http client");
        worker.http = Some(http.clone());

        let chat_id = Uuid::new_v4();
        let download_id = Uuid::new_v4();
        let preview_id = Uuid::new_v4();

        // Spawn a download, an image preview guard, an in-memory upload, and a from-path upload.
        worker.spawn_load_attachment(http.clone(), download_id, None);
        let preview_cancel_token = worker.active_chat_cancel.clone();
        worker.in_flight_image_previews.insert(preview_id);
        worker.state.attachment_states.insert(
            preview_id,
            AttachmentLoadState::Loading { progress_pct: None },
        );
        worker.spawn_upload_attachment_lowbw(
            http,
            chat_id,
            "mem.bin".to_string(),
            "application/octet-stream".to_string(),
            vec![1, 2, 3],
            rudis_proto::AttachmentUploadMode::File,
        );
        worker.spawn_upload_attachment_from_path_lowbw(
            chat_id,
            PathBuf::from("/nonexistent/rudis-test-upload.bin"),
            "path.bin".to_string(),
            "application/octet-stream".to_string(),
            rudis_proto::AttachmentUploadMode::File,
            false,
        );

        assert_eq!(worker.in_flight_download_tasks.len(), 1);
        assert_eq!(worker.in_flight_upload_tasks.len(), 2);
        assert!(worker.in_flight_image_previews.contains(&preview_id));
        assert!(!preview_cancel_token.is_cancelled());

        // Clearing media cache aborts downloads & cancels previews, but leaves uploads untouched.
        worker.spawn_clear_media_cache();
        assert!(worker.in_flight_download_tasks.is_empty());
        assert!(worker.in_flight_attachments.is_empty());
        assert!(worker.in_flight_image_previews.is_empty());
        assert!(preview_cancel_token.is_cancelled());
        assert!(!worker.active_chat_cancel.is_cancelled());
        assert_eq!(
            worker.state.attachment_states.get(&preview_id),
            Some(&AttachmentLoadState::Idle)
        );
        assert_eq!(worker.in_flight_upload_tasks.len(), 2);

        // Logout / session epoch bump aborts both download and upload tasks.
        worker.bump_session_epoch();
        assert!(worker.in_flight_download_tasks.is_empty());
        assert!(worker.in_flight_upload_tasks.is_empty());
    }
}
