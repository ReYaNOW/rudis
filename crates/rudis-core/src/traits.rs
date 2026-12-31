//! Frozen platform-independent traits and test mocks for `rudis-core`.
//!
//! This module contains zero dependencies on `rudis-platform`, `winit`, `glow`, or `livekit`.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;
use uuid::Uuid;

/// Heap-allocated `Send` future used for object-safe async trait methods on `Arc<dyn MediaEngine>`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opaque platform device identifier (audio input, audio output, or camera).
pub type DeviceId = String;

/// Errors returned by [`MediaEngine`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MediaEngineError {
    #[error("media engine unavailable: {0}")]
    Unavailable(String),
    #[error("device not found: {0}")]
    DeviceNotFound(String),
    #[error("not connected to a room")]
    NotInRoom,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("media operation failed: {0}")]
    OperationFailed(String),
}

/// Errors returned by [`StateStorage`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorageError {
    #[error("invalid relative storage path: {0}")]
    InvalidPath(String),
    #[error("storage I/O error: {0}")]
    Io(String),
}

/// Errors returned by [`SecretStore`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SecretStoreError {
    #[error("system secret store unavailable: {0}")]
    Unavailable(String),
    #[error("secret store I/O error: {0}")]
    Io(String),
}

/// Audio or video hardware device descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDevice {
    pub id: DeviceId,
    pub name: String,
    pub is_default: bool,
}

/// Voice transmission mode.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum VoiceMode {
    Vad { threshold_db: f32 },
    PushToTalk { active: bool },
}

impl Default for VoiceMode {
    fn default() -> Self {
        Self::Vad {
            threshold_db: -42.0,
        }
    }
}

/// Parameters required to join a LiveKit call room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinParams {
    pub url: String,
    pub token: String,
    pub local_user_id: Uuid,
    pub with_video: bool,
    pub audio_in: Option<DeviceId>,
    pub audio_out: Option<DeviceId>,
    pub camera: Option<DeviceId>,
}

/// Real-time audio/video pipeline latency and xrun telemetry reported by [`MediaEngine`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CallPipelineTelemetry {
    // Audio pipeline latencies (ms); None = unmeasured (never fake 0.0)
    pub audio_capture_ms: Option<f32>,
    pub audio_capture_queue_ms: Option<f32>,
    pub audio_encode_ms: Option<f32>,
    pub network_rtt_ms: Option<u32>,
    pub audio_jitter_ms: Option<u32>,
    pub audio_jitter_buffer_ms: Option<f32>,
    pub audio_playout_delay_ms: Option<f32>,
    pub audio_playout_queue_ms: Option<f32>,
    pub audio_decode_ms: Option<f32>,
    pub audio_loss_pct: Option<f32>,
    // Audio xruns / queue drops / backend errors (cumulative counters)
    pub capture_overflow_events: u64,
    pub capture_dropped_samples: u64,
    pub mixer_overflow_events: u64,
    pub mixer_dropped_samples: u64,
    pub playout_overflow_events: u64,
    pub playout_dropped_samples: u64,
    pub playout_underrun_events: u64,
    pub audio_backend_errors: u64,
    pub actual_callback_ms: Option<f32>,
    // Video pipeline latencies (ms) + drops
    pub video_capture_ms: Option<f32>,
    pub video_encode_ms: Option<f32>,
    pub video_jitter_buffer_ms: Option<f32>,
    pub video_decode_ms: Option<f32>,
    pub video_render_ms: Option<f32>,
    pub video_dropped_frames: u64,
}

/// Events emitted asynchronously by [`MediaEngine`].
#[derive(Clone, Debug, PartialEq)]
pub enum MediaEvent {
    Connected,
    Reconnecting,
    Disconnected {
        reason: String,
    },
    SpeakingChanged {
        user_id: Uuid,
        speaking: bool,
    },
    LocalMicLevel(f32),
    RemoteAudioLevel {
        user_id: Uuid,
        level: f32,
    },
    ConnectionQualityChanged {
        rtt_ms: u32,
        jitter_ms: u32,
        loss_pct: f32,
        transport: String,
    },
    PipelineTelemetry(CallPipelineTelemetry),
    AudioInputSwitched(Option<DeviceId>),
    AudioOutputSwitched(Option<DeviceId>),
    Error(String),
}

/// Logical video stream slot rendered by the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoSlot {
    LocalPreview,
    Remote(Uuid),
}

/// Premultiplied RGBA8 video frame delivered to the UI without per-frame copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiVideoFrame {
    pub slot: VideoSlot,
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub premul_rgba: Arc<[u8]>,
}

/// Non-blocking sink invoked on the UI thread during [`MediaEngine::poll_video_frames`].
pub trait FrameSink {
    fn on_frame(&mut self, frame: &UiVideoFrame);
}

/// Platform-independent real-time media engine trait (implemented by `rudis-rtc`).
///
/// All methods take `&self` so callers can share `Arc<dyn MediaEngine>` across UI and async tasks.
pub trait MediaEngine: Send + Sync + 'static {
    fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError>;
    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError>;
    fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError>;

    fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;
    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;

    fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;
    fn start_mic_test_loopback(
        &self,
        input_device_id: Option<DeviceId>,
        _output_device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        self.start_mic_test(input_device_id)
    }
    fn stop_mic_test(&self) -> Result<(), MediaEngineError>;

    fn start_camera_preview(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError>;
    fn stop_camera_preview(&self) -> Result<(), MediaEngineError>;

    fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>>;
    fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>>;
    fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>>;

    fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError>;
    fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError>;
    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError>;
    fn set_input_gain(&self, _gain: f32) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_master_output_volume(&self, _gain: f32) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError>;
    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError>;

    fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent>;
    fn poll_video_frames(&self, sink: &mut dyn FrameSink);
}

/// File metadata returned by [`StateStorage::list_files`] for scoped LRU cache eviction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFileEntry {
    pub rel_path: String,
    pub size_bytes: u64,
    pub modified_unix_ms: u64,
}

/// Platform-independent file and scoped cache storage trait.
///
/// Implementations in `rudis-desktop` route writes through `rudis-platform` atomic replacement.
pub trait StateStorage: Send + Sync + 'static {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError>;
    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError>;
    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError>;
    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError>;
    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError>;
}

/// Platform-independent secret storage trait (OS keyring / sealed secret in `rudis-desktop`).
pub trait SecretStore: Send + Sync + 'static {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError>;
    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError>;
    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError>;
}

/// Platform-independent desktop notification, ringtone, and unread badge sink.
pub trait NotificationSink: Send + Sync + 'static {
    fn notify_message(&self, chat_id: Uuid, title: &str, body: &str);
    fn start_ringtone(&self, call_id: Uuid, caller_name: &str);
    fn stop_ringtone(&self);
    fn play_message_sound(&self);
    fn set_unread_badge(&self, count: u32);
    fn play_mute_sound(&self) {}
    fn play_unmute_sound(&self) {}
    fn play_deafen_sound(&self) {}
    fn play_undeafen_sound(&self) {}
    fn play_call_join_sound(&self) {}
    fn play_call_leave_sound(&self) {}
}

/// Platform-independent handle used by background tasks to wake the UI event loop.
pub trait UiWaker: Send + Sync + 'static {
    fn wake(&self);
}

/// Errors returned by [`UpdateInstaller`] and update HTTP operations.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CoreUpdateError {
    #[error("{0}")]
    Message(String),
}

impl CoreUpdateError {
    /// Creates a new [`CoreUpdateError`] with the given message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

/// Kind of staged update artifact downloaded for installation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreStagedArtifactKind {
    ZipArchive,
    WindowsInstaller,
}

/// Writability and elevation status of the current application install target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreUpdateTargetAccess {
    Writable,
    ReadOnlyRequiresElevation { install_dir: PathBuf },
    Unsupported { reason: String },
}

/// Opaque platform-prepared update payload passed from `rudis-core` back to `rudis-desktop`.
#[derive(Clone)]
pub struct CorePreparedUpdate(pub Arc<dyn std::any::Any + Send + Sync>);

impl std::fmt::Debug for CorePreparedUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CorePreparedUpdate").finish_non_exhaustive()
    }
}

/// Platform-independent update staging and installation bridge implemented by `rudis-desktop`.
pub trait UpdateInstaller: Send + Sync + std::fmt::Debug + 'static {
    fn check_install_target(&self) -> CoreUpdateTargetAccess;
    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError>;
    fn prepare_update(
        &self,
        staged_archive: &Path,
        kind: CoreStagedArtifactKind,
        version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError>;
    fn take_last_update_error(&self) -> Option<String>;
    fn cleanup_stale_staging(&self);
    fn notify_restart_ready(&self, prepared: CorePreparedUpdate);
}

// ---------------------------------------------------------------------------
// Test & headless mocks
// ---------------------------------------------------------------------------

/// No-op [`UpdateInstaller`] suitable for tests and headless runtimes.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopUpdateInstaller;

impl UpdateInstaller for NoopUpdateInstaller {
    fn check_install_target(&self) -> CoreUpdateTargetAccess {
        CoreUpdateTargetAccess::Unsupported {
            reason: "updates are not configured for this runtime".to_string(),
        }
    }

    fn staging_root(&self) -> Result<PathBuf, CoreUpdateError> {
        Err(CoreUpdateError::new(
            "updates are not configured for this runtime",
        ))
    }

    fn prepare_update(
        &self,
        _staged_archive: &Path,
        _kind: CoreStagedArtifactKind,
        _version: &str,
    ) -> Result<CorePreparedUpdate, CoreUpdateError> {
        Err(CoreUpdateError::new(
            "updates are not configured for this runtime",
        ))
    }

    fn take_last_update_error(&self) -> Option<String> {
        None
    }

    fn cleanup_stale_staging(&self) {}

    fn notify_restart_ready(&self, _prepared: CorePreparedUpdate) {}
}

/// No-op [`NotificationSink`] suitable for headless and unit tests.
#[derive(Debug, Default)]
pub struct NoopNotificationSink;

impl NotificationSink for NoopNotificationSink {
    fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {}
    fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {}
    fn stop_ringtone(&self) {}
    fn play_message_sound(&self) {}
    fn set_unread_badge(&self, _count: u32) {}
}

/// Counting [`UiWaker`] useful for asserting UI wakeups in tests.
#[derive(Debug, Default)]
pub struct CountingUiWaker {
    wakes: AtomicUsize,
}

impl CountingUiWaker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn wake_count(&self) -> usize {
        self.wakes.load(Ordering::SeqCst)
    }
}

impl UiWaker for CountingUiWaker {
    fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct MockMediaState {
    audio_inputs: Vec<MediaDevice>,
    audio_outputs: Vec<MediaDevice>,
    cameras: Vec<MediaDevice>,
    selected_audio_input: Option<DeviceId>,
    selected_audio_output: Option<DeviceId>,
    mic_test_active: bool,
    mic_test_output_device: Option<DeviceId>,
    camera_preview_active: bool,
    active_room: Option<JoinParams>,
    refreshed_tokens: Vec<String>,
    leave_count: usize,
    muted: bool,
    deafened: bool,
    voice_mode: VoiceMode,
    input_gain: f32,
    master_output_volume: f32,
    peer_volumes: HashMap<Uuid, f32>,
    camera_enabled: bool,
    selected_camera: Option<DeviceId>,
    frames: Vec<UiVideoFrame>,
    fail_join_error: Option<String>,
}

impl Default for MockMediaState {
    fn default() -> Self {
        Self {
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            cameras: Vec::new(),
            selected_audio_input: None,
            selected_audio_output: None,
            mic_test_active: false,
            mic_test_output_device: None,
            camera_preview_active: false,
            active_room: None,
            refreshed_tokens: Vec::new(),
            leave_count: 0,
            muted: false,
            deafened: false,
            voice_mode: VoiceMode::default(),
            input_gain: 1.0,
            master_output_volume: 1.0,
            peer_volumes: HashMap::new(),
            camera_enabled: false,
            selected_camera: None,
            frames: Vec::new(),
            fail_join_error: None,
        }
    }
}

/// Snapshot of recorded [`MockMediaEngine`] state for assertions in tests.
#[derive(Clone, Debug, PartialEq)]
pub struct MockMediaSnapshot {
    pub selected_audio_input: Option<DeviceId>,
    pub selected_audio_output: Option<DeviceId>,
    pub selected_camera: Option<DeviceId>,
    pub mic_test_active: bool,
    pub mic_test_output_device: Option<DeviceId>,
    pub camera_preview_active: bool,
    pub active_room: Option<JoinParams>,
    pub refreshed_tokens: Vec<String>,
    pub leave_count: usize,
    pub muted: bool,
    pub deafened: bool,
    pub voice_mode: VoiceMode,
    pub input_gain: f32,
    pub master_output_volume: f32,
    pub peer_volumes: HashMap<Uuid, f32>,
    pub camera_enabled: bool,
}

/// In-memory [`MediaEngine`] implementation for unit, core, UI, and headless tests.
#[derive(Debug)]
pub struct MockMediaEngine {
    state: Mutex<MockMediaState>,
    events_tx: broadcast::Sender<MediaEvent>,
}

impl Default for MockMediaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MockMediaEngine {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            state: Mutex::new(MockMediaState::default()),
            events_tx,
        }
    }

    pub fn set_devices(
        &self,
        audio_inputs: Vec<MediaDevice>,
        audio_outputs: Vec<MediaDevice>,
        cameras: Vec<MediaDevice>,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.audio_inputs = audio_inputs;
        st.audio_outputs = audio_outputs;
        st.cameras = cameras;
    }

    pub fn set_fail_join(&self, error: Option<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.fail_join_error = error;
    }

    pub fn emit_event(&self, event: MediaEvent) {
        let _ = self.events_tx.send(event);
    }

    pub fn set_video_frames(&self, frames: Vec<UiVideoFrame>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.frames = frames;
    }

    pub fn snapshot(&self) -> MockMediaSnapshot {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        MockMediaSnapshot {
            selected_audio_input: st.selected_audio_input.clone(),
            selected_audio_output: st.selected_audio_output.clone(),
            selected_camera: st.selected_camera.clone(),
            mic_test_active: st.mic_test_active,
            mic_test_output_device: st.mic_test_output_device.clone(),
            camera_preview_active: st.camera_preview_active,
            active_room: st.active_room.clone(),
            refreshed_tokens: st.refreshed_tokens.clone(),
            leave_count: st.leave_count,
            muted: st.muted,
            deafened: st.deafened,
            voice_mode: st.voice_mode,
            input_gain: st.input_gain,
            master_output_volume: st.master_output_volume,
            peer_volumes: st.peer_volumes.clone(),
            camera_enabled: st.camera_enabled,
        }
    }
}

impl MediaEngine for MockMediaEngine {
    fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.audio_inputs.clone())
    }

    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.audio_outputs.clone())
    }

    fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.cameras.clone())
    }

    fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.selected_audio_input = device_id;
        Ok(())
    }

    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.selected_audio_output = device_id;
        Ok(())
    }

    fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if device_id.is_some() {
            st.selected_audio_input = device_id;
        }
        st.mic_test_active = true;
        Ok(())
    }

    fn start_mic_test_loopback(
        &self,
        input_device_id: Option<DeviceId>,
        output_device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if input_device_id.is_some() {
            st.selected_audio_input = input_device_id;
        }
        st.mic_test_output_device = output_device_id;
        st.mic_test_active = true;
        Ok(())
    }

    fn stop_mic_test(&self) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.mic_test_active = false;
        Ok(())
    }

    fn start_camera_preview(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if device_id.is_some() {
            st.selected_camera = device_id;
        }
        st.camera_preview_active = true;
        Ok(())
    }

    fn stop_camera_preview(&self) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.camera_preview_active = false;
        Ok(())
    }

    fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = &st.fail_join_error {
                return Err(MediaEngineError::OperationFailed(err.clone()));
            }
            st.camera_enabled = params.with_video;
            st.selected_audio_input = params.audio_in.clone();
            st.selected_audio_output = params.audio_out.clone();
            st.selected_camera = params.camera.clone();
            st.active_room = Some(params);
            drop(st);
            let _ = self.events_tx.send(MediaEvent::Connected);
            Ok(())
        })
    }

    fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.active_room.is_none() {
                return Err(MediaEngineError::NotInRoom);
            }
            st.refreshed_tokens.push(token);
            Ok(())
        })
    }

    fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_room = None;
            st.camera_enabled = false;
            st.leave_count = st.leave_count.saturating_add(1);
            drop(st);
            let _ = self.events_tx.send(MediaEvent::Disconnected {
                reason: "local_leave".to_string(),
            });
            Ok(())
        })
    }

    fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.muted = muted;
        Ok(())
    }

    fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.deafened = deafened;
        if deafened {
            st.muted = true;
        }
        Ok(())
    }

    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.voice_mode = mode;
        Ok(())
    }

    fn set_input_gain(&self, gain: f32) -> Result<(), MediaEngineError> {
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(MediaEngineError::InvalidArgument(
                "input gain must be in 0.0..=2.0".to_string(),
            ));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.input_gain = gain;
        Ok(())
    }

    fn set_master_output_volume(&self, gain: f32) -> Result<(), MediaEngineError> {
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(MediaEngineError::InvalidArgument(
                "master output volume must be in 0.0..=2.0".to_string(),
            ));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.master_output_volume = gain;
        Ok(())
    }

    fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
        if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
            return Err(MediaEngineError::InvalidArgument(
                "peer volume gain must be in 0.0..=2.0".to_string(),
            ));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.peer_volumes.insert(user_id, gain);
        Ok(())
    }

    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.camera_enabled = enabled;
        if device_id.is_some() {
            st.selected_camera = device_id;
        }
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent> {
        self.events_tx.subscribe()
    }

    fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
        let frames = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.frames.clone()
        };
        for frame in &frames {
            sink.on_frame(frame);
        }
    }
}

#[derive(Clone, Debug)]
struct InMemoryBlob {
    bytes: Vec<u8>,
    modified_unix_ms: u64,
}

fn normalize_rel_path(path: &str, allow_empty: bool) -> Result<String, StorageError> {
    if path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return Err(StorageError::InvalidPath(path.to_string()));
    }
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        if allow_empty {
            return Ok(String::new());
        }
        return Err(StorageError::InvalidPath("empty path".to_string()));
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(StorageError::InvalidPath(path.to_string()));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

/// In-memory [`StateStorage`] implementation for tests.
#[derive(Debug, Default)]
pub struct InMemoryStorage {
    files: Mutex<BTreeMap<String, InMemoryBlob>>,
    clock_ms: AtomicU64,
}

impl InMemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl StateStorage for InMemoryStorage {
    fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let key = normalize_rel_path(rel_path, false)?;
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        Ok(files.get(&key).map(|blob| blob.bytes.clone()))
    }

    fn write_file(&self, rel_path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let key = normalize_rel_path(rel_path, false)?;
        let ts = self.clock_ms.fetch_add(1, Ordering::SeqCst) + 1;
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.insert(
            key,
            InMemoryBlob {
                bytes: bytes.to_vec(),
                modified_unix_ms: ts,
            },
        );
        Ok(())
    }

    fn delete_file(&self, rel_path: &str) -> Result<(), StorageError> {
        let key = normalize_rel_path(rel_path, false)?;
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.remove(&key);
        Ok(())
    }

    fn list_files(&self, rel_dir: &str) -> Result<Vec<StoredFileEntry>, StorageError> {
        let dir = normalize_rel_path(rel_dir, true)?;
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for (path, blob) in files.iter() {
            if prefix.is_empty() || path.starts_with(&prefix) {
                out.push(StoredFileEntry {
                    rel_path: path.clone(),
                    size_bytes: blob.bytes.len() as u64,
                    modified_unix_ms: blob.modified_unix_ms,
                });
            }
        }
        Ok(out)
    }

    fn remove_dir_all(&self, rel_dir: &str) -> Result<(), StorageError> {
        let dir = normalize_rel_path(rel_dir, true)?;
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if dir.is_empty() {
            files.clear();
            return Ok(());
        }
        let prefix = format!("{dir}/");
        files.retain(|path, _| path != &dir && !path.starts_with(&prefix));
        Ok(())
    }
}

/// In-memory [`SecretStore`] implementation for tests, with optional unavailability simulation.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    secrets: Mutex<HashMap<String, Vec<u8>>>,
    unavailable: AtomicBool,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.store(unavailable, Ordering::SeqCst);
    }

    fn check_available(&self) -> Result<(), SecretStoreError> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(SecretStoreError::Unavailable(
                "mock secret store disabled".to_string(),
            ));
        }
        Ok(())
    }
}

impl SecretStore for InMemorySecretStore {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError> {
        self.check_available()?;
        let mut map = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(key.to_string(), bytes.to_vec());
        Ok(())
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        self.check_available()?;
        let map = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        Ok(map.get(key).cloned())
    }

    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError> {
        self.check_available()?;
        let mut map = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
        Ok(())
    }
}
