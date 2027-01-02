//! Dormant LiveKit voice and video engine for Rudis (Fallback O2: `rudis-media-worker` child
//! process via `rudis-platform::ManagedChild`).
//!
//! Constructing [`LiveKitMediaEngine`] and calling `list_audio_inputs`, `list_audio_outputs`, or
//! `list_cameras` never spawns `rudis-media-worker`, never initializes `LkRuntime`, and starts no
//! WebRTC threads.

pub mod audio;
pub mod ipc;
#[cfg(target_os = "linux")]
pub mod pulse_linux;
#[cfg(feature = "screen-capture")]
pub mod screen_capture;
#[cfg(feature = "worker")]
pub mod stats;
pub mod video;

pub use crate::ipc::{
    SYNTHETIC_AUDIO_INPUT_ID, SYNTHETIC_AUDIO_OUTPUT_ID, SYNTHETIC_CAMERA_ID,
    SYNTHETIC_SCREEN_AUDIO_ID, SYNTHETIC_SCREEN_ID,
};

/// Environment variable passing the host `rudis-desktop` PID to `rudis-media-worker`
/// so window enumeration and self-window exclusion filter out Rudis UI windows.
pub const RUDIS_HOST_PID_ENV: &str = "RUDIS_HOST_PID";

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rudis_core::traits::{
    AudioAppSourceInfo, BoxFuture, DeviceId, FrameSink, JoinParams, MediaDevice, MediaEngine,
    MediaEngineError, MediaEvent, RemoteVideoQuality, ScreenAudioMode, ScreenContentType,
    ScreenFrameRate, ScreenResolution, ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
    TileScreenSubscription, VoiceMode,
};
use rudis_platform::process::ManagedChild;
use rudis_proto::models::{EffectiveNetworkMode, NetworkTransportClass};
use tokio::sync::broadcast;
use uuid::Uuid;

#[cfg(feature = "local-media")]
use crate::audio::MicTestSession;
use crate::audio::{clamp_peer_gain, sanitize_voice_mode, validate_audio_gain};
use crate::ipc::{
    DEFAULT_SHM_SLOT_CAPACITY, DEFAULT_SHM_SLOT_COUNT, MAX_IPC_LINE_BYTES, ShmVideoRing,
    WorkerCommand, WorkerEvent, decode_json_line, encode_json_line,
};
#[cfg(feature = "local-media")]
use crate::video::CameraPreviewSession;
use crate::video::VideoFrameDoubleBuffer;

const EVENT_CHANNEL_CAPACITY: usize = 256;
const WORKER_GRACE_PERIOD: Duration = Duration::from_millis(500);
const WORKER_EXIT_STATUS_TIMEOUT: Duration = Duration::from_millis(250);
const SHM_POLL_INTERVAL_DEFAULT: Duration = Duration::from_millis(8);
const SHM_POLL_INTERVAL_HIGH_FPS: Duration = Duration::from_millis(4);
const HIGH_FPS_THRESHOLD: u32 = 50;

#[derive(Clone, Debug, Default)]
struct ShmPollState {
    local_screen_high_fps: bool,
    remote_screen_high_fps: HashSet<Uuid>,
}

impl ShmPollState {
    fn is_high_fps(&self) -> bool {
        self.local_screen_high_fps || !self.remote_screen_high_fps.is_empty()
    }

    fn poll_interval(&self) -> Duration {
        if self.is_high_fps() {
            SHM_POLL_INTERVAL_HIGH_FPS
        } else {
            SHM_POLL_INTERVAL_DEFAULT
        }
    }

    fn reset(&mut self) {
        self.local_screen_high_fps = false;
        self.remote_screen_high_fps.clear();
    }
}

#[derive(Clone, Debug, Default)]
struct EngineConfig {
    audio_in: Option<DeviceId>,
    audio_out: Option<DeviceId>,
    camera: Option<DeviceId>,
    voice_mode: VoiceMode,
    mic_muted: bool,
    deafened: bool,
    hw_h264_disabled: bool,
    network_mode: EffectiveNetworkMode,
    network_transport: NetworkTransportClass,
    probe_pending: bool,
    peer_volumes: HashMap<Uuid, f32>,
    screen_volumes: HashMap<Uuid, f32>,
    shm_poll: ShmPollState,
    latest_token: Option<String>,
    active_join: Option<JoinParams>,
}

struct WorkerSession {
    child: Arc<Mutex<ManagedChild>>,
    stdin: Option<ChildStdin>,
    stop_flag: Arc<AtomicBool>,
    stdout_thread: Option<JoinHandle<()>>,
    shm_thread: Option<JoinHandle<()>>,
    shm_path: PathBuf,
    shutdown_done: bool,
}

impl WorkerSession {
    fn is_alive(&mut self) -> bool {
        if self.shutdown_done || self.stop_flag.load(Ordering::Acquire) {
            return false;
        }
        self.child
            .lock()
            .ok()
            .is_some_and(|mut child| matches!(child.try_wait(), Ok(None)))
    }

    fn send_command(&mut self, cmd: &WorkerCommand) -> Result<(), MediaEngineError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(MediaEngineError::NotInRoom);
        };
        let line = encode_json_line(cmd)
            .map_err(|err| MediaEngineError::OperationFailed(format!("IPC encode error: {err}")))?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|err| MediaEngineError::OperationFailed(format!("IPC write error: {err}")))
    }

    fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.send_command(&WorkerCommand::Leave);
        // Dropping stdin signals EOF to the worker's command loop.
        let _ = self.stdin.take();
        if let Ok(mut child) = self.child.lock()
            && !matches!(child.wait_timeout(WORKER_GRACE_PERIOD), Ok(Some(_)))
        {
            let _ = child.terminate(WORKER_GRACE_PERIOD);
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.shm_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.shm_path);
    }
}

impl Drop for WorkerSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(any(feature = "local-media", test))]
type MicTestDevicePair = (Option<DeviceId>, Option<DeviceId>);

#[cfg(any(feature = "local-media", test))]
struct ActiveMicTest<S> {
    session: S,
    input_device_id: Option<DeviceId>,
    output_device_id: Option<DeviceId>,
    loopback: bool,
}

#[cfg(any(feature = "local-media", test))]
fn replace_active_mic_test<S, TargetFn, StartFn, StopFn, EmitZeroFn>(
    slot: &mut Option<ActiveMicTest<S>>,
    target_devices: TargetFn,
    mut start: StartFn,
    mut stop_for_replacement: StopFn,
    mut emit_zero: EmitZeroFn,
) -> Result<(), MediaEngineError>
where
    TargetFn: FnOnce(&ActiveMicTest<S>) -> Option<MicTestDevicePair>,
    StartFn: FnMut(Option<DeviceId>, Option<DeviceId>, bool) -> Result<S, MediaEngineError>,
    StopFn: FnMut(&mut S),
    EmitZeroFn: FnMut(),
{
    let Some((next_input, next_output)) = slot.as_ref().and_then(target_devices) else {
        return Ok(());
    };
    let Some(mut prev) = slot.take() else {
        return Ok(());
    };
    let prev_input = prev.input_device_id;
    let prev_output = prev.output_device_id;
    let loopback = prev.loopback;

    stop_for_replacement(&mut prev.session);
    drop(prev.session);

    match start(next_input.clone(), next_output.clone(), loopback) {
        Ok(session) => {
            *slot = Some(ActiveMicTest {
                session,
                input_device_id: next_input,
                output_device_id: next_output,
                loopback,
            });
            Ok(())
        }
        Err(err) => {
            match start(prev_input.clone(), prev_output.clone(), loopback) {
                Ok(restored) => {
                    *slot = Some(ActiveMicTest {
                        session: restored,
                        input_device_id: prev_input,
                        output_device_id: prev_output,
                        loopback,
                    });
                }
                Err(restore_err) => {
                    tracing::warn!(
                        "failed to restore previous mic test after device switch error ({err}): {restore_err}"
                    );
                    emit_zero();
                }
            }
            Err(err)
        }
    }
}

/// Dormant-by-default [`MediaEngine`] implementation backed by an isolated `rudis-media-worker`
/// child process (Fallback O2).
pub struct LiveKitMediaEngine {
    event_tx: broadcast::Sender<MediaEvent>,
    video_buffer: Arc<VideoFrameDoubleBuffer>,
    config: Arc<Mutex<EngineConfig>>,
    shm_high_fps: Arc<AtomicBool>,
    input_gain: Arc<AtomicU32>,
    master_output_volume: Arc<AtomicU32>,
    ai_noise_suppression: Arc<AtomicBool>,
    lifecycle: tokio::sync::Mutex<()>,
    worker: Mutex<Option<WorkerSession>>,
    #[cfg(feature = "local-media")]
    mic_test: Mutex<Option<ActiveMicTest<MicTestSession>>>,
    #[cfg(feature = "local-media")]
    camera_preview: Mutex<Option<CameraPreviewSession>>,
    worker_binary_override: Option<PathBuf>,
    synthetic_media_override: Option<bool>,
}

impl Default for LiveKitMediaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveKitMediaEngine {
    /// Construct a dormant media engine. Does not spawn any child process or WebRTC threads.
    #[must_use]
    pub fn new() -> Self {
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            event_tx,
            video_buffer: Arc::new(VideoFrameDoubleBuffer::new()),
            config: Arc::new(Mutex::new(EngineConfig::default())),
            shm_high_fps: Arc::new(AtomicBool::new(false)),
            input_gain: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            master_output_volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            ai_noise_suppression: Arc::new(AtomicBool::new(true)),
            lifecycle: tokio::sync::Mutex::new(()),
            worker: Mutex::new(None),
            #[cfg(feature = "local-media")]
            mic_test: Mutex::new(None),
            #[cfg(feature = "local-media")]
            camera_preview: Mutex::new(None),
            worker_binary_override: None,
            synthetic_media_override: None,
        }
    }

    /// Construct a dormant media engine with an explicit path to the `rudis-media-worker` binary.
    #[must_use]
    pub fn with_worker_binary(worker_binary: PathBuf) -> Self {
        let mut engine = Self::new();
        engine.worker_binary_override = Some(worker_binary);
        engine
    }

    #[cfg(test)]
    fn with_synthetic_media(enabled: bool) -> Self {
        let mut engine = Self::new();
        engine.synthetic_media_override = Some(enabled);
        engine
    }

    fn is_synthetic_media(&self) -> bool {
        self.synthetic_media_override
            .unwrap_or_else(synthetic_media_enabled)
    }

    /// Return the last clamped per-peer screen-share audio gain for `user_id` (defaults to `1.0`).
    #[must_use]
    pub fn screen_volume(&self, user_id: Uuid) -> f32 {
        self.config
            .lock()
            .ok()
            .and_then(|cfg| cfg.screen_volumes.get(&user_id).copied())
            .unwrap_or(1.0)
    }

    /// Return whether hardware H.264 screen-share encoding is manually disabled for this engine.
    #[must_use]
    pub fn hw_h264_disabled(&self) -> bool {
        self.config
            .lock()
            .ok()
            .is_some_and(|cfg| cfg.hw_h264_disabled)
    }

    /// Enable or disable hardware H.264 screen-share encoding for the active and future worker sessions.
    pub fn set_hw_h264_disabled(&self, disabled: bool) -> Result<(), MediaEngineError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        if let Ok(mut cfg) = self.config.lock() {
            cfg.hw_h264_disabled = disabled;
        }
        forward_to_worker_guard(&mut guard, &WorkerCommand::SetHwH264Disabled { disabled })
            .map(|_| ())
    }

    /// Return the current derived SHM poll interval (`4 ms` when any 60 FPS screen share is active,
    /// otherwise `8 ms`).
    #[must_use]
    pub fn shm_poll_interval(&self) -> Duration {
        self.config
            .lock()
            .map(|cfg| cfg.shm_poll.poll_interval())
            .unwrap_or(SHM_POLL_INTERVAL_DEFAULT)
    }

    /// Returns `true` if the `rudis-media-worker` child process is currently active.
    #[must_use]
    pub fn is_worker_running(&self) -> bool {
        self.worker.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// Access the underlying zero-allocation video double buffer (for tests and integration).
    #[must_use]
    pub fn video_buffer(&self) -> Arc<VideoFrameDoubleBuffer> {
        Arc::clone(&self.video_buffer)
    }

    /// Return the configured microphone input gain multiplier (defaults to `1.0`).
    #[must_use]
    pub fn input_gain(&self) -> f32 {
        f32::from_bits(self.input_gain.load(Ordering::Relaxed))
    }

    /// Return the configured master output volume multiplier (defaults to `1.0`).
    #[must_use]
    pub fn master_output_volume(&self) -> f32 {
        f32::from_bits(self.master_output_volume.load(Ordering::Relaxed))
    }

    /// Return the last clamped per-peer gain configured for `user_id` (defaults to `1.0`).
    #[must_use]
    pub fn peer_volume(&self, user_id: Uuid) -> f32 {
        self.config
            .lock()
            .ok()
            .and_then(|cfg| cfg.peer_volumes.get(&user_id).copied())
            .unwrap_or(1.0)
    }

    /// Return the latest Room JWT known to the engine (set by `join_room`, `refresh_token`, or
    /// `RoomEvent::TokenRefreshed`).
    #[must_use]
    pub fn latest_token(&self) -> Option<String> {
        self.config
            .lock()
            .ok()
            .and_then(|cfg| cfg.latest_token.clone())
    }

    /// Return whether the local microphone is currently muted.
    #[must_use]
    pub fn is_mic_muted(&self) -> bool {
        self.config.lock().map(|cfg| cfg.mic_muted).unwrap_or(false)
    }

    /// Return whether audio output is currently deafened.
    #[must_use]
    pub fn is_deafened(&self) -> bool {
        self.config.lock().map(|cfg| cfg.deafened).unwrap_or(false)
    }

    fn resolve_worker_binary(&self) -> Result<PathBuf, MediaEngineError> {
        if let Some(path) = &self.worker_binary_override {
            if path.is_file() {
                return Ok(path.clone());
            }
            return Err(MediaEngineError::Unavailable(format!(
                "configured rudis-media-worker binary not found: {}",
                path.display()
            )));
        }

        let worker_name = if cfg!(windows) {
            "rudis-media-worker.exe"
        } else {
            "rudis-media-worker"
        };
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join(worker_name);
            if sibling.is_file() {
                return Ok(sibling);
            }
            // Cargo test binaries live under `<target>/debug/deps/`; the worker binary is one
            // directory up in `<target>/debug/`.
            if let Some(parent) = dir.parent() {
                let parent_sibling = parent.join(worker_name);
                if parent_sibling.is_file() {
                    return Ok(parent_sibling);
                }
            }
        }
        Err(MediaEngineError::Unavailable(format!(
            "{worker_name} binary not found next to executable"
        )))
    }

    fn stop_local_previews(&self) {
        #[cfg(feature = "local-media")]
        {
            if let Ok(mut guard) = self.mic_test.lock()
                && let Some(mut active) = guard.take()
            {
                active.session.stop();
            }
            if let Ok(mut guard) = self.camera_preview.lock()
                && let Some(mut session) = guard.take()
            {
                session.stop();
            }
        }
    }

    fn teardown_worker_and_buffers(&self) {
        self.teardown_worker_and_buffers_inner(true, true);
    }

    fn teardown_worker_and_buffers_inner(&self, reset_call_state: bool, clear_active_join: bool) {
        self.stop_local_previews();
        let existing = self.worker.lock().ok().and_then(|mut guard| guard.take());
        if let Some(mut session) = existing {
            session.shutdown();
            if reset_call_state && let Ok(mut cfg) = self.config.lock() {
                cfg.mic_muted = false;
                cfg.deafened = false;
                reset_cached_ptt_if_active(&mut cfg.voice_mode);
            }
        }
        if clear_active_join && let Ok(mut cfg) = self.config.lock() {
            cfg.active_join = None;
            reset_cached_ptt_if_active(&mut cfg.voice_mode);
        }
        if let Ok(mut cfg) = self.config.lock() {
            cfg.shm_poll.reset();
        }
        self.shm_high_fps.store(false, Ordering::Release);
        self.video_buffer.clear();
    }

    fn join_room_locked(
        &self,
        mut params: JoinParams,
        reset_call_state: bool,
    ) -> Result<(), MediaEngineError> {
        self.teardown_worker_and_buffers_inner(reset_call_state, reset_call_state);

        let worker_bin = self.resolve_worker_binary()?;
        let shm_path = next_shm_path();
        let shm_ring = ShmVideoRing::create(
            shm_path.clone(),
            DEFAULT_SHM_SLOT_COUNT,
            DEFAULT_SHM_SLOT_CAPACITY,
        )
        .map_err(|err| {
            MediaEngineError::OperationFailed(format!("failed to create video shm ring: {err}"))
        })?;

        let mut cmd = Command::new(&worker_bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env(RUDIS_HOST_PID_ENV, std::process::id().to_string());
        if let Some(root) = rudis_platform::app_root_override() {
            cmd.env("RUDIS_APP_ROOT", root);
        }

        let mut child = ManagedChild::spawn(&mut cmd).map_err(|err| {
            MediaEngineError::Unavailable(format!(
                "failed to spawn rudis-media-worker ({}): {err}",
                worker_bin.display()
            ))
        })?;

        let stdin = child.take_stdin().ok_or_else(|| {
            MediaEngineError::OperationFailed("worker stdin unavailable".to_string())
        })?;
        let stdout = child.take_stdout().ok_or_else(|| {
            MediaEngineError::OperationFailed("worker stdout unavailable".to_string())
        })?;

        let child = Arc::new(Mutex::new(child));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut session = WorkerSession {
            child: Arc::clone(&child),
            stdin: Some(stdin),
            stop_flag: Arc::clone(&stop_flag),
            stdout_thread: None,
            shm_thread: None,
            shm_path: shm_path.clone(),
            shutdown_done: false,
        };

        session.stdout_thread = Some(spawn_stdout_reader(
            stdout,
            child,
            self.event_tx.clone(),
            Arc::clone(&self.config),
            Arc::clone(&self.shm_high_fps),
            Arc::clone(&stop_flag),
        )?);
        session.shm_thread = Some(spawn_shm_reader(
            shm_ring,
            Arc::clone(&self.video_buffer),
            Arc::clone(&self.shm_high_fps),
            Arc::clone(&stop_flag),
        )?);

        // Hold `self.worker` across the config snapshot, startup replay, and session publication
        // (lock order: `worker` -> `config`) so concurrent setters cannot mutate `self.config`
        // in between and leave the newly published worker with stale state or a resurrected
        // screen share.
        let mut worker_guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;

        let (
            saved_params,
            voice_mode,
            mic_muted,
            deafened,
            hw_h264_disabled,
            peer_volumes,
            screen_volumes,
        ) = {
            let mut cfg = self.config.lock().map_err(|_| {
                MediaEngineError::OperationFailed("config mutex poisoned".to_string())
            })?;
            if !reset_call_state {
                if let Some(active) = cfg.active_join.as_ref() {
                    params.with_video = active.with_video;
                    params.ai_noise_suppression = self.ai_noise_suppression.load(Ordering::Relaxed);
                    params.effective_mode = active.effective_mode;
                    params.probe_pending = active.probe_pending;
                }
                params.audio_in = cfg.audio_in.clone();
                params.audio_out = cfg.audio_out.clone();
                params.camera = cfg.camera.clone();
            } else {
                cfg.audio_in = params.audio_in.clone();
                cfg.audio_out = params.audio_out.clone();
                cfg.camera = params.camera.clone();
                cfg.network_mode = params.effective_mode;
                cfg.probe_pending = params.probe_pending;
            }
            cfg.latest_token = Some(params.token.clone());
            cfg.voice_mode = sanitize_voice_mode(cfg.voice_mode);
            self.ai_noise_suppression
                .store(params.ai_noise_suppression, Ordering::Relaxed);
            (
                params.clone(),
                cfg.voice_mode,
                cfg.mic_muted,
                cfg.deafened,
                cfg.hw_h264_disabled,
                cfg.peer_volumes.clone(),
                cfg.screen_volumes.clone(),
            )
        };

        let mut startup_cmds = Vec::with_capacity(
            1 + usize::from(hw_h264_disabled) + peer_volumes.len() + screen_volumes.len(),
        );
        startup_cmds.push(WorkerCommand::Join {
            url: params.url,
            token: params.token,
            local_user_id: params.local_user_id,
            with_video: params.with_video,
            audio_in: params.audio_in,
            audio_out: params.audio_out,
            camera: params.camera,
            shm_path: shm_path.to_string_lossy().into_owned(),
            voice_mode,
            mic_muted,
            deafened,
            input_gain: self.input_gain(),
            master_output_volume: self.master_output_volume(),
            ai_noise_suppression: params.ai_noise_suppression,
            effective_mode: params.effective_mode,
            probe_pending: params.probe_pending,
        });
        if hw_h264_disabled {
            startup_cmds.push(WorkerCommand::SetHwH264Disabled { disabled: true });
        }
        for (user_id, gain) in peer_volumes {
            startup_cmds.push(WorkerCommand::SetPeerVolume { user_id, gain });
        }
        for (user_id, gain) in screen_volumes {
            startup_cmds.push(WorkerCommand::SetScreenShareVolume { user_id, gain });
        }

        for startup_cmd in &startup_cmds {
            if let Err(err) = session.send_command(startup_cmd) {
                tracing::warn!("failed to send startup/replay command to media worker: {err}");
                drop(worker_guard);
                session.shutdown();
                return Err(err);
            }
        }

        *worker_guard = Some(session);
        if let Ok(mut cfg) = self.config.lock() {
            cfg.active_join = Some(saved_params);
        }
        drop(worker_guard);
        Ok(())
    }

    fn with_worker_forwarded<F>(
        &self,
        cmd: &WorkerCommand,
        on_success: F,
    ) -> Result<(), MediaEngineError>
    where
        F: FnOnce(),
    {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        let _ = forward_to_worker_guard(&mut guard, cmd)?;
        on_success();
        Ok(())
    }

    fn forward_to_worker_if_active(&self, cmd: &WorkerCommand) -> Result<bool, MediaEngineError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        forward_to_worker_guard(&mut guard, cmd)
    }
}

fn forward_to_worker_guard(
    guard: &mut Option<WorkerSession>,
    cmd: &WorkerCommand,
) -> Result<bool, MediaEngineError> {
    if let Some(session) = guard.as_mut() {
        if !session.is_alive() {
            return Err(MediaEngineError::OperationFailed(
                "media worker is not alive".to_string(),
            ));
        }
        session.send_command(cmd)?;
        return Ok(true);
    }
    Ok(false)
}

impl Drop for LiveKitMediaEngine {
    fn drop(&mut self) {
        self.teardown_worker_and_buffers();
    }
}

/// Validate [`JoinParams`] before allocating shared memory or spawning `rudis-media-worker`.
pub fn validate_join_params(params: &JoinParams) -> Result<(), MediaEngineError> {
    let url = params.url.trim();
    if url.is_empty() {
        return Err(MediaEngineError::InvalidArgument(
            "LiveKit URL must not be empty".to_string(),
        ));
    }
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(MediaEngineError::InvalidArgument(
            "LiveKit URL contains invalid whitespace or control characters".to_string(),
        ));
    }
    let rest = if let Some(stripped) = url.strip_prefix("wss://") {
        stripped
    } else if let Some(stripped) = url.strip_prefix("ws://") {
        stripped
    } else {
        return Err(MediaEngineError::InvalidArgument(format!(
            "LiveKit URL must start with ws:// or wss://, got '{url}'"
        )));
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err(MediaEngineError::InvalidArgument(format!(
            "LiveKit URL is missing host: '{url}'"
        )));
    }
    if params.token.trim().is_empty() {
        return Err(MediaEngineError::InvalidArgument(
            "LiveKit token must not be empty".to_string(),
        ));
    }
    Ok(())
}

impl MediaEngine for LiveKitMediaEngine {
    fn list_audio_inputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        audio::list_audio_inputs()
    }

    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        audio::list_audio_outputs()
    }

    fn list_cameras(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        video::list_cameras()
    }

    fn set_audio_input(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let forwarded = self.forward_to_worker_if_active(&WorkerCommand::SetAudioInput {
            device_id: device_id.clone(),
        })?;
        #[cfg(feature = "local-media")]
        if let Ok(mut guard) = self.mic_test.lock() {
            replace_active_mic_test(
                &mut guard,
                |active| Some((device_id.clone(), active.output_device_id.clone())),
                |in_id, out_id, loopback| {
                    MicTestSession::start_with_options(
                        in_id,
                        out_id,
                        loopback,
                        self.event_tx.clone(),
                        Arc::clone(&self.input_gain),
                        Arc::clone(&self.master_output_volume),
                    )
                },
                MicTestSession::stop_without_zero_emit,
                || {
                    let _ = self.event_tx.send(MediaEvent::LocalMicLevel(0.0));
                },
            )?;
        }
        if !forwarded {
            let mut guard = self.worker.lock().map_err(|_| {
                MediaEngineError::OperationFailed("worker mutex poisoned".to_string())
            })?;
            if !forward_to_worker_guard(
                &mut guard,
                &WorkerCommand::SetAudioInput {
                    device_id: device_id.clone(),
                },
            )? {
                if let Ok(mut cfg) = self.config.lock() {
                    cfg.audio_in = device_id.clone();
                    if let Some(active) = cfg.active_join.as_mut() {
                        active.audio_in = device_id.clone();
                    }
                }
                drop(guard);
                let _ = self
                    .event_tx
                    .send(MediaEvent::AudioInputSwitched(device_id));
            }
        }
        Ok(())
    }

    fn set_audio_output(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        let forwarded = self.forward_to_worker_if_active(&WorkerCommand::SetAudioOutput {
            device_id: device_id.clone(),
        })?;
        #[cfg(feature = "local-media")]
        if let Ok(mut guard) = self.mic_test.lock() {
            replace_active_mic_test(
                &mut guard,
                |active| {
                    active
                        .loopback
                        .then(|| (active.input_device_id.clone(), device_id.clone()))
                },
                |in_id, out_id, loopback| {
                    MicTestSession::start_with_options(
                        in_id,
                        out_id,
                        loopback,
                        self.event_tx.clone(),
                        Arc::clone(&self.input_gain),
                        Arc::clone(&self.master_output_volume),
                    )
                },
                MicTestSession::stop_without_zero_emit,
                || {
                    let _ = self.event_tx.send(MediaEvent::LocalMicLevel(0.0));
                },
            )?;
        }
        if !forwarded {
            let mut guard = self.worker.lock().map_err(|_| {
                MediaEngineError::OperationFailed("worker mutex poisoned".to_string())
            })?;
            if !forward_to_worker_guard(
                &mut guard,
                &WorkerCommand::SetAudioOutput {
                    device_id: device_id.clone(),
                },
            )? {
                if let Ok(mut cfg) = self.config.lock() {
                    cfg.audio_out = device_id.clone();
                    if let Some(active) = cfg.active_join.as_mut() {
                        active.audio_out = device_id.clone();
                    }
                }
                drop(guard);
                let _ = self
                    .event_tx
                    .send(MediaEvent::AudioOutputSwitched(device_id));
            }
        }
        Ok(())
    }

    fn start_mic_test(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        #[cfg(feature = "local-media")]
        {
            let mut guard = self.mic_test.lock().map_err(|_| {
                MediaEngineError::OperationFailed("mic test mutex poisoned".to_string())
            })?;
            if let Some(mut existing) = guard.take() {
                existing.session.stop();
            }
            let session = MicTestSession::start(
                device_id.clone(),
                self.event_tx.clone(),
                Arc::clone(&self.input_gain),
                Arc::clone(&self.master_output_volume),
            )?;
            *guard = Some(ActiveMicTest {
                session,
                input_device_id: device_id,
                output_device_id: None,
                loopback: false,
            });
            Ok(())
        }
        #[cfg(not(feature = "local-media"))]
        {
            let _ = device_id;
            Err(MediaEngineError::Unavailable(
                "local-media feature is disabled".to_string(),
            ))
        }
    }

    fn start_mic_test_loopback(
        &self,
        input_device_id: Option<DeviceId>,
        output_device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        #[cfg(feature = "local-media")]
        {
            let mut guard = self.mic_test.lock().map_err(|_| {
                MediaEngineError::OperationFailed("mic test mutex poisoned".to_string())
            })?;
            if let Some(mut existing) = guard.take() {
                existing.session.stop();
            }
            let session = MicTestSession::start_loopback(
                input_device_id.clone(),
                output_device_id.clone(),
                self.event_tx.clone(),
                Arc::clone(&self.input_gain),
                Arc::clone(&self.master_output_volume),
            )?;
            *guard = Some(ActiveMicTest {
                session,
                input_device_id,
                output_device_id,
                loopback: true,
            });
            Ok(())
        }
        #[cfg(not(feature = "local-media"))]
        {
            let _ = (input_device_id, output_device_id);
            Err(MediaEngineError::Unavailable(
                "local-media feature is disabled".to_string(),
            ))
        }
    }

    fn stop_mic_test(&self) -> Result<(), MediaEngineError> {
        #[cfg(feature = "local-media")]
        {
            let mut guard = self.mic_test.lock().map_err(|_| {
                MediaEngineError::OperationFailed("mic test mutex poisoned".to_string())
            })?;
            if let Some(mut existing) = guard.take() {
                existing.session.stop();
            }
        }
        Ok(())
    }

    fn start_camera_preview(&self, device_id: Option<DeviceId>) -> Result<(), MediaEngineError> {
        #[cfg(feature = "local-media")]
        {
            let mut guard = self.camera_preview.lock().map_err(|_| {
                MediaEngineError::OperationFailed("camera preview mutex poisoned".to_string())
            })?;
            if let Some(mut existing) = guard.take() {
                existing.stop();
            }
            let session = CameraPreviewSession::start(device_id, Arc::clone(&self.video_buffer))?;
            *guard = Some(session);
            Ok(())
        }
        #[cfg(not(feature = "local-media"))]
        {
            let _ = device_id;
            Err(MediaEngineError::Unavailable(
                "local-media feature is disabled".to_string(),
            ))
        }
    }

    fn stop_camera_preview(&self) -> Result<(), MediaEngineError> {
        #[cfg(feature = "local-media")]
        {
            let mut guard = self.camera_preview.lock().map_err(|_| {
                MediaEngineError::OperationFailed("camera preview mutex poisoned".to_string())
            })?;
            if let Some(mut existing) = guard.take() {
                existing.stop();
            }
        }
        self.video_buffer.clear();
        Ok(())
    }

    fn join_room(&self, params: JoinParams) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            validate_join_params(&params)?;
            let _lifecycle_guard = self.lifecycle.lock().await;
            self.join_room_locked(params, true)
        })
    }

    fn refresh_token(&self, token: String) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            if token.trim().is_empty() {
                return Err(MediaEngineError::InvalidArgument(
                    "refreshed LiveKit token must not be empty".to_string(),
                ));
            }
            let _lifecycle_guard = self.lifecycle.lock().await;
            let needs_restart = {
                let mut guard = self.worker.lock().map_err(|_| {
                    MediaEngineError::OperationFailed("worker mutex poisoned".to_string())
                })?;
                if let Some(session) = guard.as_mut() {
                    if session.is_alive() {
                        session
                            .send_command(&WorkerCommand::RefreshToken {
                                token: token.clone(),
                            })
                            .is_err()
                    } else {
                        true
                    }
                } else {
                    true
                }
            };

            if !needs_restart {
                if let Ok(mut cfg) = self.config.lock() {
                    cfg.latest_token = Some(token.clone());
                    if let Some(active) = cfg.active_join.as_mut() {
                        active.token = token;
                    }
                }
                return Ok(());
            }

            let restart_params = {
                let cfg = self.config.lock().map_err(|_| {
                    MediaEngineError::OperationFailed("config mutex poisoned".to_string())
                })?;
                let Some(mut params) = cfg.active_join.clone() else {
                    return Err(MediaEngineError::NotInRoom);
                };
                params.token = token;
                params.ai_noise_suppression = self.ai_noise_suppression.load(Ordering::Relaxed);
                params.audio_in = cfg.audio_in.clone();
                params.audio_out = cfg.audio_out.clone();
                params.camera = cfg.camera.clone();
                params
            };

            self.join_room_locked(restart_params, false)
        })
    }

    fn leave_room(&self) -> BoxFuture<'_, Result<(), MediaEngineError>> {
        Box::pin(async move {
            let _lifecycle_guard = self.lifecycle.lock().await;
            self.teardown_worker_and_buffers();
            if let Ok(mut cfg) = self.config.lock() {
                cfg.mic_muted = false;
                cfg.deafened = false;
                cfg.active_join = None;
                reset_cached_ptt_if_active(&mut cfg.voice_mode);
            }
            Ok(())
        })
    }

    fn set_mic_muted(&self, muted: bool) -> Result<(), MediaEngineError> {
        self.with_worker_forwarded(&WorkerCommand::SetMicMuted { muted }, || {
            if let Ok(mut cfg) = self.config.lock() {
                cfg.mic_muted = muted;
            }
        })
    }

    fn set_deafened(&self, deafened: bool) -> Result<(), MediaEngineError> {
        self.with_worker_forwarded(&WorkerCommand::SetDeafened { deafened }, || {
            if let Ok(mut cfg) = self.config.lock() {
                cfg.deafened = deafened;
                if deafened {
                    cfg.mic_muted = true;
                }
            }
        })
    }

    fn set_voice_mode(&self, mode: VoiceMode) -> Result<(), MediaEngineError> {
        let mode = sanitize_voice_mode(mode);
        self.with_worker_forwarded(&WorkerCommand::SetVoiceMode { mode }, || {
            if let Ok(mut cfg) = self.config.lock() {
                cfg.voice_mode = mode;
            }
        })
    }

    fn set_input_gain(&self, gain: f32) -> Result<(), MediaEngineError> {
        let validated = validate_audio_gain(gain, "input gain")?;
        self.with_worker_forwarded(&WorkerCommand::SetInputGain { gain: validated }, || {
            self.input_gain
                .store(validated.to_bits(), Ordering::Relaxed);
        })
    }

    fn set_master_output_volume(&self, gain: f32) -> Result<(), MediaEngineError> {
        let validated = validate_audio_gain(gain, "master output volume")?;
        self.with_worker_forwarded(
            &WorkerCommand::SetMasterOutputVolume { gain: validated },
            || {
                self.master_output_volume
                    .store(validated.to_bits(), Ordering::Relaxed);
            },
        )
    }

    fn set_ai_noise_suppression(&self, enabled: bool) -> Result<(), MediaEngineError> {
        self.with_worker_forwarded(&WorkerCommand::SetAiNoiseSuppression { enabled }, || {
            self.ai_noise_suppression.store(enabled, Ordering::Relaxed);
            if let Ok(mut cfg) = self.config.lock()
                && let Some(active) = cfg.active_join.as_mut()
            {
                active.ai_noise_suppression = enabled;
            }
        })
    }

    fn set_peer_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
        let clamped = clamp_peer_gain(gain);
        self.with_worker_forwarded(
            &WorkerCommand::SetPeerVolume {
                user_id,
                gain: clamped,
            },
            || {
                if let Ok(mut cfg) = self.config.lock() {
                    cfg.peer_volumes.insert(user_id, clamped);
                }
            },
        )
    }

    fn set_camera_enabled(
        &self,
        enabled: bool,
        device_id: Option<DeviceId>,
    ) -> Result<(), MediaEngineError> {
        if enabled {
            self.with_worker_forwarded(
                &WorkerCommand::SetCameraEnabled {
                    enabled: true,
                    device_id: device_id.clone(),
                },
                || {
                    if let Ok(mut cfg) = self.config.lock() {
                        if device_id.is_some() {
                            cfg.camera = device_id.clone();
                        }
                        if let Some(active) = cfg.active_join.as_mut() {
                            active.with_video = true;
                            if device_id.is_some() {
                                active.camera = device_id;
                            }
                        }
                    }
                },
            )
        } else {
            let mut guard = self.worker.lock().map_err(|_| {
                MediaEngineError::OperationFailed("worker mutex poisoned".to_string())
            })?;
            if let Ok(mut cfg) = self.config.lock() {
                if device_id.is_some() {
                    cfg.camera = device_id.clone();
                }
                if let Some(active) = cfg.active_join.as_mut() {
                    active.with_video = false;
                    if device_id.is_some() {
                        active.camera = device_id.clone();
                    }
                }
            }
            forward_to_worker_guard(
                &mut guard,
                &WorkerCommand::SetCameraEnabled {
                    enabled: false,
                    device_id,
                },
            )
            .map(|_| ())
        }
    }

    fn refresh_screen_sources(&self) -> Result<(), MediaEngineError> {
        if self.is_synthetic_media() {
            let _ = self.event_tx.send(MediaEvent::ScreenSourcesUpdated {
                video: vec![ScreenSourceInfo {
                    id: SYNTHETIC_SCREEN_ID.to_string(),
                    kind: ScreenSourceKind::Monitor,
                    title: "Synthetic Screen".to_string(),
                    app_name: None,
                    pid: None,
                    width: 1280,
                    height: 720,
                    is_primary: true,
                }],
                audio: vec![AudioAppSourceInfo {
                    id: SYNTHETIC_SCREEN_AUDIO_ID.to_string(),
                    pid: None,
                    stream_id: Some(SYNTHETIC_SCREEN_AUDIO_ID.to_string()),
                    label: "Synthetic Screen Audio (440 Hz)".to_string(),
                }],
            });
            return Ok(());
        }
        let forwarded = self.forward_to_worker_if_active(&WorkerCommand::ListScreenSources)?;
        if !forwarded {
            let _ = self.event_tx.send(MediaEvent::ScreenSourcesUpdated {
                video: Vec::new(),
                audio: Vec::new(),
            });
        }
        Ok(())
    }

    fn start_screen_share(&self, config: ScreenShareConfig) -> Result<(), MediaEngineError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        let forwarded =
            forward_to_worker_guard(&mut guard, &WorkerCommand::StartScreenShare { config })?;
        if !forwarded {
            return Err(MediaEngineError::NotInRoom);
        }
        Ok(())
    }

    fn update_screen_share(
        &self,
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
        audio_mode: ScreenAudioMode,
    ) -> Result<(), MediaEngineError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        let forwarded = forward_to_worker_guard(
            &mut guard,
            &WorkerCommand::UpdateScreenShare {
                resolution,
                fps,
                content_type,
                audio_mode,
            },
        )?;
        if !forwarded {
            return Err(MediaEngineError::NotInRoom);
        }
        Ok(())
    }

    fn stop_screen_share(&self) -> Result<(), MediaEngineError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        if let Ok(mut cfg) = self.config.lock() {
            cfg.shm_poll.local_screen_high_fps = false;
            self.shm_high_fps
                .store(cfg.shm_poll.is_high_fps(), Ordering::Release);
        }
        forward_to_worker_guard(&mut guard, &WorkerCommand::StopScreenShare).map(|_| ())
    }

    fn set_screen_share_volume(&self, user_id: Uuid, gain: f32) -> Result<(), MediaEngineError> {
        let clamped = clamp_peer_gain(gain);
        self.with_worker_forwarded(
            &WorkerCommand::SetScreenShareVolume {
                user_id,
                gain: clamped,
            },
            || {
                if let Ok(mut cfg) = self.config.lock() {
                    cfg.screen_volumes.insert(user_id, clamped);
                }
            },
        )
    }

    fn force_ptt_release(&self) -> Result<(), MediaEngineError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        if let Ok(mut cfg) = self.config.lock() {
            reset_cached_ptt_if_active(&mut cfg.voice_mode);
        }
        forward_to_worker_guard(&mut guard, &WorkerCommand::ForcePttRelease).map(|_| ())
    }

    fn set_network_profile(
        &self,
        mode: EffectiveNetworkMode,
        transport: NetworkTransportClass,
        probe_pending: bool,
    ) -> Result<(), MediaEngineError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| MediaEngineError::OperationFailed("worker mutex poisoned".to_string()))?;
        if let Ok(mut cfg) = self.config.lock() {
            cfg.network_mode = mode;
            cfg.network_transport = transport;
            cfg.probe_pending = probe_pending;
            if let Some(active) = cfg.active_join.as_mut() {
                active.effective_mode = mode;
                active.probe_pending = probe_pending;
            }
        }
        forward_to_worker_guard(
            &mut guard,
            &WorkerCommand::SetNetworkProfile {
                mode,
                transport,
                probe_pending,
            },
        )
        .map(|_| ())
    }

    fn set_remote_track_subscription(
        &self,
        user_id: Uuid,
        track_sid: &str,
        subscribed: bool,
        quality: Option<RemoteVideoQuality>,
        disable_fec: bool,
    ) -> Result<(), MediaEngineError> {
        let _ = self.forward_to_worker_if_active(&WorkerCommand::SetRemoteTrackSubscription {
            user_id,
            track_sid: track_sid.to_string(),
            subscribed,
            quality,
            disable_fec,
        })?;
        Ok(())
    }

    fn set_tile_screen_subscription(
        &self,
        sub: Option<TileScreenSubscription>,
    ) -> Result<(), MediaEngineError> {
        let _ = self.forward_to_worker_if_active(&WorkerCommand::SetTileScreenSubscription {
            subscription: sub,
        })?;
        Ok(())
    }

    fn send_room_data(
        &self,
        topic: &str,
        payload: Vec<u8>,
        reliable: bool,
        destination_identities: Vec<Uuid>,
    ) -> Result<(), MediaEngineError> {
        let _ = self.forward_to_worker_if_active(&WorkerCommand::SendRoomData {
            topic: topic.to_string(),
            payload,
            reliable,
            destination_identities,
        })?;
        Ok(())
    }

    fn set_hw_h264_disabled(&self, disabled: bool) -> Result<(), MediaEngineError> {
        Self::set_hw_h264_disabled(self, disabled)
    }

    fn subscribe_events(&self) -> broadcast::Receiver<MediaEvent> {
        self.event_tx.subscribe()
    }

    fn poll_video_frames(&self, sink: &mut dyn FrameSink) {
        self.video_buffer.poll(sink);
    }
}

fn next_shm_path() -> PathBuf {
    let dir = rudis_platform::dirs::cache_dir().join("rtc-shm");
    if ensure_private_dir(&dir).is_ok() {
        return dir.join(format!("rudis-rtc-{}.shm", Uuid::new_v4()));
    }
    std::env::temp_dir().join(format!("rudis-rtc-{}.shm", Uuid::new_v4()))
}

fn ensure_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

enum IpcLineRead {
    Eof,
    Line,
    Oversized,
}

fn read_bounded_ipc_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<IpcLineRead> {
    buf.clear();
    let limit = (MAX_IPC_LINE_BYTES + 1) as u64;
    let n = reader.by_ref().take(limit).read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(IpcLineRead::Eof);
    }
    if buf.len() > MAX_IPC_LINE_BYTES {
        if !buf.ends_with(b"\n") {
            loop {
                let chunk = match reader.fill_buf() {
                    Ok(chunk) => chunk,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                };
                if chunk.is_empty() {
                    break;
                }
                if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = chunk.len();
                reader.consume(len);
            }
        }
        return Ok(IpcLineRead::Oversized);
    }
    Ok(IpcLineRead::Line)
}

fn synthetic_media_enabled() -> bool {
    std::env::var("RUDIS_SYNTHETIC_MEDIA")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

fn update_shm_poll_for_event(
    config: &Arc<Mutex<EngineConfig>>,
    shm_high_fps: &Arc<AtomicBool>,
    event: &WorkerEvent,
) {
    let Ok(mut cfg) = config.lock() else {
        return;
    };
    match event {
        WorkerEvent::AudioInputSwitched { device_id } => {
            cfg.audio_in = device_id.clone();
            if let Some(active) = cfg.active_join.as_mut() {
                active.audio_in = device_id.clone();
            }
            return;
        }
        WorkerEvent::AudioOutputSwitched { device_id } => {
            cfg.audio_out = device_id.clone();
            if let Some(active) = cfg.active_join.as_mut() {
                active.audio_out = device_id.clone();
            }
            return;
        }
        WorkerEvent::ScreenShareStarted { fps, .. }
        | WorkerEvent::ScreenShareUpdated { fps, .. } => {
            cfg.shm_poll.local_screen_high_fps = *fps >= HIGH_FPS_THRESHOLD;
        }
        WorkerEvent::ScreenShareStopped { .. } => {
            cfg.shm_poll.local_screen_high_fps = false;
        }
        WorkerEvent::RemoteScreenShareChanged {
            user_id,
            active,
            fps,
            ..
        } => {
            if *active && *fps >= HIGH_FPS_THRESHOLD {
                cfg.shm_poll.remote_screen_high_fps.insert(*user_id);
            } else {
                cfg.shm_poll.remote_screen_high_fps.remove(user_id);
            }
        }
        WorkerEvent::Disconnected { .. } => {
            cfg.shm_poll.reset();
            reset_cached_ptt_if_active(&mut cfg.voice_mode);
        }
        _ => return,
    }
    shm_high_fps.store(cfg.shm_poll.is_high_fps(), Ordering::Release);
}

fn reset_cached_ptt_if_active(voice_mode: &mut VoiceMode) {
    if matches!(*voice_mode, VoiceMode::PushToTalk { active: true }) {
        *voice_mode = VoiceMode::PushToTalk { active: false };
    }
}

fn reset_shm_poll(config: &Arc<Mutex<EngineConfig>>, shm_high_fps: &Arc<AtomicBool>) {
    if let Ok(mut cfg) = config.lock() {
        cfg.shm_poll.reset();
        reset_cached_ptt_if_active(&mut cfg.voice_mode);
    }
    shm_high_fps.store(false, Ordering::Release);
}

#[cfg(unix)]
fn unix_signal_name(sig: i32) -> Option<&'static str> {
    match sig {
        4 => Some("SIGILL"),
        6 => Some("SIGABRT"),
        7 => Some("SIGBUS"),
        8 => Some("SIGFPE"),
        9 => Some("SIGKILL"),
        11 => Some("SIGSEGV"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}

fn format_worker_exit_reason(status: Option<ExitStatus>) -> String {
    let Some(status) = status else {
        return "worker_exited".to_string();
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return match unix_signal_name(sig) {
                Some(name) => format!("worker_exited:signal={sig}({name})"),
                None => format!("worker_exited:signal={sig}"),
            };
        }
    }
    if let Some(code) = status.code() {
        return format!("worker_exited:code={code}");
    }
    "worker_exited".to_string()
}

fn collect_worker_exit_status(child: &Arc<Mutex<ManagedChild>>) -> Option<ExitStatus> {
    let Ok(mut guard) = child.lock() else {
        return None;
    };
    match guard.try_wait() {
        Ok(Some(status)) => Some(status),
        Ok(None) => guard
            .wait_timeout(WORKER_EXIT_STATUS_TIMEOUT)
            .ok()
            .flatten(),
        Err(_) => None,
    }
}

fn spawn_stdout_reader(
    stdout: std::process::ChildStdout,
    child: Arc<Mutex<ManagedChild>>,
    event_tx: broadcast::Sender<MediaEvent>,
    config: Arc<Mutex<EngineConfig>>,
    shm_high_fps: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, MediaEngineError> {
    thread::Builder::new()
        .name("rudis-rtc-ipc-reader".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            while !stop_flag.load(Ordering::Acquire) {
                match read_bounded_ipc_line(&mut reader, &mut buf) {
                    Ok(IpcLineRead::Eof) => {
                        reset_shm_poll(&config, &shm_high_fps);
                        if !stop_flag.swap(true, Ordering::AcqRel) {
                            let reason =
                                format_worker_exit_reason(collect_worker_exit_status(&child));
                            let _ = event_tx.send(MediaEvent::Disconnected { reason });
                        }
                        break;
                    }
                    Ok(IpcLineRead::Oversized) => {
                        tracing::debug!(
                            "ignoring oversized worker IPC line (>{MAX_IPC_LINE_BYTES} bytes)"
                        );
                    }
                    Ok(IpcLineRead::Line) => match std::str::from_utf8(&buf) {
                        Ok(line) => match decode_json_line::<WorkerEvent>(line) {
                            Ok(WorkerEvent::TokenRefreshed { token }) => {
                                if let Ok(mut cfg) = config.lock() {
                                    cfg.latest_token = Some(token);
                                }
                            }
                            Ok(ev) => {
                                update_shm_poll_for_event(&config, &shm_high_fps, &ev);
                                if let Some(media_event) = ev.into_media_event() {
                                    let _ = event_tx.send(media_event);
                                }
                            }
                            Err(err) => {
                                tracing::debug!("ignoring malformed worker IPC line: {err}");
                            }
                        },
                        Err(err) => {
                            tracing::debug!("ignoring non-utf8 worker IPC line: {err}");
                        }
                    },
                    Err(_) => {
                        reset_shm_poll(&config, &shm_high_fps);
                        if !stop_flag.swap(true, Ordering::AcqRel) {
                            let reason =
                                format_worker_exit_reason(collect_worker_exit_status(&child));
                            let _ = event_tx.send(MediaEvent::Disconnected { reason });
                        }
                        break;
                    }
                }
            }
            reset_shm_poll(&config, &shm_high_fps);
        })
        .map_err(|err| {
            MediaEngineError::OperationFailed(format!("failed to spawn IPC reader thread: {err}"))
        })
}

fn spawn_shm_reader(
    mut shm_ring: ShmVideoRing,
    video_buffer: Arc<VideoFrameDoubleBuffer>,
    shm_high_fps: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, MediaEngineError> {
    thread::Builder::new()
        .name("rudis-rtc-shm-reader".to_string())
        .spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                if let Err(err) = shm_ring.read_new_frames(|meta, payload| {
                    let _ =
                        video_buffer.write_premul_rgba(meta.slot, meta.width, meta.height, payload);
                }) {
                    tracing::debug!("shm video ring read warning: {err}");
                }
                let interval = if shm_high_fps.load(Ordering::Acquire) {
                    SHM_POLL_INTERVAL_HIGH_FPS
                } else {
                    SHM_POLL_INTERVAL_DEFAULT
                };
                thread::sleep(interval);
            }
        })
        .map_err(|err| {
            MediaEngineError::OperationFailed(format!("failed to spawn shm reader thread: {err}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_screen_sources_dormant_outside_call_emits_empty_without_spawning_worker() {
        let engine = LiveKitMediaEngine::with_synthetic_media(false);
        let mut rx = engine.subscribe_events();

        engine
            .refresh_screen_sources()
            .expect("refresh_screen_sources outside call must succeed");
        assert!(!engine.is_worker_running());

        let event = rx
            .try_recv()
            .expect("ScreenSourcesUpdated must be emitted immediately");
        assert_eq!(
            event,
            MediaEvent::ScreenSourcesUpdated {
                video: Vec::new(),
                audio: Vec::new(),
            }
        );
    }

    #[test]
    fn refresh_screen_sources_synthetic_mode_emits_synthetic_source_immediately() {
        let engine = LiveKitMediaEngine::with_synthetic_media(true);
        let mut rx = engine.subscribe_events();

        engine
            .refresh_screen_sources()
            .expect("refresh_screen_sources in synthetic mode must succeed");
        assert!(!engine.is_worker_running());

        let event = rx
            .try_recv()
            .expect("synthetic ScreenSourcesUpdated must be emitted immediately");
        match event {
            MediaEvent::ScreenSourcesUpdated { video, audio } => {
                assert_eq!(video.len(), 1);
                assert_eq!(video[0].id, SYNTHETIC_SCREEN_ID);
                assert_eq!(video[0].kind, ScreenSourceKind::Monitor);
                assert_eq!(audio.len(), 1);
                assert_eq!(audio[0].id, SYNTHETIC_SCREEN_AUDIO_ID);
            }
            other => panic!("expected ScreenSourcesUpdated, got {other:?}"),
        }
    }

    const LIB_MOCK_WORKER_SRC: &str = r#"
use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

fn main() {
    let exe = std::env::current_exe().expect("current_exe");
    let cfg_path: PathBuf = exe.with_extension("cfg");
    let cfg_text = std::fs::read_to_string(&cfg_path).expect("read mock worker cfg");
    let mut log_path = String::new();
    for raw in cfg_text.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some((k, v)) = line.split_once('=')
            && k == "log"
        {
            log_path = v.to_string();
        }
    }

    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{{\"event\":\"ready\"}}");
    let _ = stdout.flush();
    drop(stdout);

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if !log_path.is_empty()
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path)
        {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
        if line.contains("\"cmd\":\"set_audio_input\"") {
            let mut stdout = io::stdout().lock();
            if line.contains("\"no-such-device-evo\"") {
                let _ = writeln!(
                    stdout,
                    "{{\"event\":\"error\",\"message\":\"failed to switch audio input: no-such-device-evo\"}}"
                );
            } else if line.contains("\"mic-confirmed\"") {
                let _ = writeln!(
                    stdout,
                    "{{\"event\":\"audio_input_switched\",\"device_id\":\"mic-confirmed\"}}"
                );
            }
            let _ = stdout.flush();
        } else if line.contains("\"cmd\":\"set_audio_output\"") {
            let mut stdout = io::stdout().lock();
            if line.contains("\"no-such-device-evo\"") {
                let _ = writeln!(
                    stdout,
                    "{{\"event\":\"error\",\"message\":\"failed to switch audio output: no-such-device-evo\"}}"
                );
            } else if line.contains("\"spk-confirmed\"") {
                let _ = writeln!(
                    stdout,
                    "{{\"event\":\"audio_output_switched\",\"device_id\":\"spk-confirmed\"}}"
                );
            }
            let _ = stdout.flush();
        }
        if line.contains("\"cmd\":\"leave\"") {
            break;
        }
    }
}
"#;

    fn compile_lib_mock_worker_once() -> &'static std::path::Path {
        static TEMPLATE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        TEMPLATE
            .get_or_init(|| {
                let tag = format!("{}-{}", std::process::id(), Uuid::new_v4());
                let src_path =
                    std::env::temp_dir().join(format!("rudis-mock-worker-tpl-lib-{tag}.rs"));
                let bin_path = std::env::temp_dir().join(format!(
                    "rudis-mock-worker-tpl-lib-{tag}{}",
                    std::env::consts::EXE_SUFFIX
                ));
                std::fs::write(&src_path, LIB_MOCK_WORKER_SRC).expect("write mock worker source");

                let rustc =
                    std::env::var_os("RUSTC").unwrap_or_else(|| std::ffi::OsString::from("rustc"));
                let mut cmd = Command::new(rustc);
                cmd.args(["--edition=2024", "-C", "debuginfo=0"])
                    .arg(&src_path)
                    .arg("-o")
                    .arg(&bin_path);
                let output = rudis_platform::run_command_output(&mut cmd, Duration::from_secs(60))
                    .expect("compile lib mock worker template with rustc");
                let _ = std::fs::remove_file(&src_path);
                assert!(
                    output.status.success(),
                    "rustc failed to compile lib mock worker: stdout={}, stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                bin_path
            })
            .as_path()
    }

    struct LibMockWorker {
        bin_path: PathBuf,
        cfg_path: PathBuf,
        log_path: PathBuf,
    }

    impl Drop for LibMockWorker {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.bin_path);
            let _ = std::fs::remove_file(&self.cfg_path);
            let _ = std::fs::remove_file(&self.log_path);
        }
    }

    fn spawn_lib_mock_worker(name: &str) -> LibMockWorker {
        let template = compile_lib_mock_worker_once();
        let id = Uuid::new_v4();
        let bin_path = std::env::temp_dir().join(format!(
            "rudis-mock-{name}-{id}{}",
            std::env::consts::EXE_SUFFIX
        ));
        let cfg_path = bin_path.with_extension("cfg");
        let log_path = std::env::temp_dir().join(format!("rudis-mock-{name}-{id}.log"));
        std::fs::copy(template, &bin_path).expect("copy lib mock worker binary");
        std::fs::write(&cfg_path, format!("log={}\n", log_path.display()))
            .expect("write lib mock worker cfg");
        LibMockWorker {
            bin_path,
            cfg_path,
            log_path,
        }
    }

    #[tokio::test]
    async fn screen_volumes_clamped_cached_and_replayed_on_join() {
        let peer_ok = Uuid::new_v4();
        let peer_neg = Uuid::new_v4();
        let peer_hi = Uuid::new_v4();
        let peer_nan = Uuid::new_v4();
        let peer_inf = Uuid::new_v4();
        let peer_unknown = Uuid::new_v4();

        let mock = spawn_lib_mock_worker("t6-replay");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());

        engine
            .set_screen_share_volume(peer_ok, 1.5)
            .expect("cache valid screen volume");
        engine
            .set_screen_share_volume(peer_neg, -0.75)
            .expect("cache negative screen volume");
        engine
            .set_screen_share_volume(peer_hi, 4.2)
            .expect("cache oversized screen volume");
        engine
            .set_screen_share_volume(peer_nan, f32::NAN)
            .expect("cache NaN screen volume");
        engine
            .set_screen_share_volume(peer_inf, f32::INFINITY)
            .expect("cache INFINITY screen volume");

        assert_eq!(engine.screen_volume(peer_ok), 1.5);
        assert_eq!(engine.screen_volume(peer_neg), 0.0);
        assert_eq!(engine.screen_volume(peer_hi), 2.0);
        assert_eq!(engine.screen_volume(peer_nan), 1.0);
        assert_eq!(engine.screen_volume(peer_inf), 1.0);
        assert_eq!(engine.screen_volume(peer_unknown), 1.0);

        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "test-token".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("join mock worker");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let replayed = loop {
            let mut map: HashMap<Uuid, f32> = HashMap::new();
            if let Ok(log) = std::fs::read_to_string(&mock.log_path) {
                for line in log.lines() {
                    if let Ok(WorkerCommand::SetScreenShareVolume { user_id, gain }) =
                        decode_json_line::<WorkerCommand>(line)
                    {
                        map.insert(user_id, gain);
                    }
                }
            }
            if map.len() >= 5 {
                break map;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for mock worker to log 5 replayed screen volumes (got {})",
                map.len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        engine.leave_room().await.expect("leave mock worker");

        assert_eq!(replayed.get(&peer_ok), Some(&1.5));
        assert_eq!(replayed.get(&peer_neg), Some(&0.0));
        assert_eq!(replayed.get(&peer_hi), Some(&2.0));
        assert_eq!(replayed.get(&peer_nan), Some(&1.0));
        assert_eq!(replayed.get(&peer_inf), Some(&1.0));
    }

    #[test]
    fn shm_poll_interval_derives_from_multiple_high_fps_shares_and_resets_on_disconnect() {
        let engine = LiveKitMediaEngine::new();
        let peer_a = Uuid::new_v4();
        let peer_b = Uuid::new_v4();

        assert_eq!(engine.shm_poll_interval(), SHM_POLL_INTERVAL_DEFAULT);
        assert!(!engine.shm_high_fps.load(Ordering::Acquire));

        // Two remote 60 FPS screen shares + one local 60 FPS share.
        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_a,
                active: true,
                width: 1920,
                height: 1080,
                fps: 60,
            },
        );
        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_b,
                active: true,
                width: 1920,
                height: 1080,
                fps: 60,
            },
        );
        assert_eq!(engine.shm_poll_interval(), SHM_POLL_INTERVAL_HIGH_FPS);
        assert!(engine.shm_high_fps.load(Ordering::Acquire));

        // Stopping only peer_a must keep 4 ms interval because peer_b is still 60 FPS.
        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_a,
                active: false,
                width: 0,
                height: 0,
                fps: 0,
            },
        );
        assert_eq!(engine.shm_poll_interval(), SHM_POLL_INTERVAL_HIGH_FPS);

        // Local 60 FPS starts, peer_b drops to 30 FPS -> still 4 ms.
        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::ScreenShareStarted {
                width: 1920,
                height: 1080,
                fps: 60,
                audio_active: false,
            },
        );
        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_b,
                active: true,
                width: 1280,
                height: 720,
                fps: 30,
            },
        );
        assert_eq!(engine.shm_poll_interval(), SHM_POLL_INTERVAL_HIGH_FPS);

        // Disconnected must fully reset both local and remote high-FPS tracking to 8 ms.
        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::Disconnected {
                reason: "network".to_string(),
            },
        );
        assert_eq!(engine.shm_poll_interval(), SHM_POLL_INTERVAL_DEFAULT);
        assert!(!engine.shm_high_fps.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn leave_room_resets_cached_ptt_active_to_false() {
        let engine = LiveKitMediaEngine::new();
        engine
            .set_voice_mode(VoiceMode::PushToTalk { active: true })
            .expect("cache active ptt");
        assert_eq!(
            engine.config.lock().unwrap().voice_mode,
            VoiceMode::PushToTalk { active: true }
        );

        engine.leave_room().await.expect("leave room");

        assert_eq!(
            engine.config.lock().unwrap().voice_mode,
            VoiceMode::PushToTalk { active: false }
        );

        // VAD mode must remain untouched across leave_room.
        let vad = VoiceMode::Vad {
            threshold_db: -42.0,
        };
        engine.set_voice_mode(vad).expect("cache vad");
        engine.leave_room().await.expect("leave room in vad");
        assert_eq!(engine.config.lock().unwrap().voice_mode, vad);
    }

    #[test]
    fn disconnected_event_resets_cached_ptt_active_to_false() {
        let engine = LiveKitMediaEngine::new();
        engine
            .set_voice_mode(VoiceMode::PushToTalk { active: true })
            .expect("cache active ptt");

        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::Disconnected {
                reason: "room_closed".to_string(),
            },
        );

        assert_eq!(
            engine.config.lock().unwrap().voice_mode,
            VoiceMode::PushToTalk { active: false }
        );
    }

    #[tokio::test]
    async fn pre_join_ptt_and_mute_state_are_sent_in_join_command() {
        let mock = spawn_lib_mock_worker("fr2-join");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());
        engine
            .set_voice_mode(VoiceMode::PushToTalk { active: false })
            .expect("cache pre-join ptt");
        engine.set_mic_muted(true).expect("cache pre-join mute");

        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "test-token".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("join mock worker");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let log = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && !content.trim().is_empty()
            {
                break content;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for first join command log"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        engine.leave_room().await.expect("leave mock worker");

        let first_line = log.lines().next().expect("join command logged");
        let first_cmd =
            decode_json_line::<WorkerCommand>(first_line).expect("decode first worker command");
        match first_cmd {
            WorkerCommand::Join {
                voice_mode,
                mic_muted,
                deafened,
                ..
            } => {
                assert_eq!(voice_mode, VoiceMode::PushToTalk { active: false });
                assert!(mic_muted);
                assert!(!deafened);
            }
            other => panic!("expected first worker command to be Join, got {other:?}"),
        }

        // Also verify a stale PushToTalk { active: true } before join is reset to active: false.
        let _ = std::fs::write(&mock.log_path, "");
        engine
            .set_voice_mode(VoiceMode::PushToTalk { active: true })
            .expect("cache active ptt before join");
        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "test-token".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("second join mock worker");
        let deadline2 = std::time::Instant::now() + Duration::from_secs(2);
        let log2 = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && !content.trim().is_empty()
            {
                break content;
            }
            assert!(
                std::time::Instant::now() < deadline2,
                "timed out waiting for second join command log"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        engine.leave_room().await.expect("second leave mock worker");

        let second_first_line = log2.lines().next().expect("second join command logged");
        let second_first_cmd = decode_json_line::<WorkerCommand>(second_first_line)
            .expect("decode second join command");
        match second_first_cmd {
            WorkerCommand::Join { voice_mode, .. } => {
                assert_eq!(voice_mode, VoiceMode::PushToTalk { active: false });
            }
            other => panic!("expected Join command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn live_ai_noise_suppression_toggle_survives_refresh_token_worker_restart() {
        let mock = spawn_lib_mock_worker("ai-ns-refresh");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());
        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "initial-token".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("join mock worker");

        engine
            .set_ai_noise_suppression(false)
            .expect("toggle ai_noise_suppression off during active call");
        assert!(!engine.ai_noise_suppression.load(Ordering::Relaxed));
        {
            let cfg = engine.config.lock().expect("config lock");
            assert_eq!(
                cfg.active_join.as_ref().map(|p| p.ai_noise_suppression),
                Some(false)
            );
        }

        // Force `refresh_token` onto the worker-restart path.
        if let Some(mut session) = engine.worker.lock().expect("worker lock").take() {
            session.shutdown();
        }
        let _ = std::fs::write(&mock.log_path, "");

        engine
            .refresh_token("refreshed-token".to_string())
            .await
            .expect("refresh_token restarts worker");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let restarted_join = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && let Some(line) = content.lines().next()
                && let Ok(cmd) = decode_json_line::<WorkerCommand>(line)
            {
                break cmd;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for restarted Join command"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        engine.leave_room().await.expect("leave mock worker");

        match restarted_join {
            WorkerCommand::Join {
                token,
                ai_noise_suppression,
                ..
            } => {
                assert_eq!(token, "refreshed-token");
                assert!(
                    !ai_noise_suppression,
                    "restarted worker must preserve toggled ai_noise_suppression=false"
                );
            }
            other => panic!("expected Join command after restart, got {other:?}"),
        }
        assert!(!engine.ai_noise_suppression.load(Ordering::Relaxed));
    }

    use std::cell::RefCell;

    #[derive(Debug)]
    struct FakeMicSession {
        in_dev: Option<DeviceId>,
        out_dev: Option<DeviceId>,
    }

    #[test]
    fn mic_test_hot_switch_stops_old_before_starting_replacement_without_zero_emit() {
        let log: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let held_in: RefCell<Option<String>> = RefCell::new(Some("mic-a".to_string()));
        let held_out: RefCell<Option<String>> = RefCell::new(Some("spk-a".to_string()));
        let mut zero_emits = 0usize;

        let mut slot = Some(ActiveMicTest {
            session: FakeMicSession {
                in_dev: Some("mic-a".to_string()),
                out_dev: Some("spk-a".to_string()),
            },
            input_device_id: Some("mic-a".to_string()),
            output_device_id: Some("spk-a".to_string()),
            loopback: true,
        });

        // Switch input while loopback output ("spk-a") stays unchanged: old session must stop
        // first so "spk-a" is not opened twice concurrently.
        replace_active_mic_test(
            &mut slot,
            |active| Some((Some("mic-b".to_string()), active.output_device_id.clone())),
            |in_id, out_id, loopback| {
                assert!(loopback);
                assert!(
                    held_in.borrow().is_none() && held_out.borrow().is_none(),
                    "previous session must release devices before replacement starts"
                );
                log.borrow_mut().push(format!("start:{in_id:?}:{out_id:?}"));
                *held_in.borrow_mut() = in_id.clone();
                *held_out.borrow_mut() = out_id.clone();
                Ok(FakeMicSession {
                    in_dev: in_id,
                    out_dev: out_id,
                })
            },
            |session| {
                log.borrow_mut().push(format!(
                    "stop_no_zero:{:?}:{:?}",
                    session.in_dev, session.out_dev
                ));
                *held_in.borrow_mut() = None;
                *held_out.borrow_mut() = None;
            },
            || zero_emits += 1,
        )
        .expect("input switch should succeed");

        let active = slot.as_ref().expect("mic test remains active");
        assert_eq!(active.input_device_id.as_deref(), Some("mic-b"));
        assert_eq!(active.output_device_id.as_deref(), Some("spk-a"));
        assert_eq!(zero_emits, 0);
        assert_eq!(
            *log.borrow(),
            vec![
                "stop_no_zero:Some(\"mic-a\"):Some(\"spk-a\")",
                "start:Some(\"mic-b\"):Some(\"spk-a\")",
            ]
        );

        // Now switch output while input ("mic-b") stays unchanged.
        replace_active_mic_test(
            &mut slot,
            |active| {
                active
                    .loopback
                    .then(|| (active.input_device_id.clone(), Some("spk-b".to_string())))
            },
            |in_id, out_id, loopback| {
                assert!(loopback);
                assert!(held_in.borrow().is_none() && held_out.borrow().is_none());
                log.borrow_mut().push(format!("start:{in_id:?}:{out_id:?}"));
                *held_in.borrow_mut() = in_id.clone();
                *held_out.borrow_mut() = out_id.clone();
                Ok(FakeMicSession {
                    in_dev: in_id,
                    out_dev: out_id,
                })
            },
            |session| {
                log.borrow_mut().push(format!(
                    "stop_no_zero:{:?}:{:?}",
                    session.in_dev, session.out_dev
                ));
                *held_in.borrow_mut() = None;
                *held_out.borrow_mut() = None;
            },
            || zero_emits += 1,
        )
        .expect("output switch should succeed");

        let active = slot.as_ref().expect("mic test remains active");
        assert_eq!(active.input_device_id.as_deref(), Some("mic-b"));
        assert_eq!(active.output_device_id.as_deref(), Some("spk-b"));
        assert_eq!(zero_emits, 0);
    }

    #[test]
    fn mic_test_hot_switch_rolls_back_on_error_and_cleans_up_if_rollback_fails() {
        let mut zero_emits = 0usize;
        let mut stop_calls = 0usize;
        let mut slot = Some(ActiveMicTest {
            session: FakeMicSession {
                in_dev: Some("mic-a".to_string()),
                out_dev: Some("spk-a".to_string()),
            },
            input_device_id: Some("mic-a".to_string()),
            output_device_id: Some("spk-a".to_string()),
            loopback: true,
        });

        // Replacement fails, rollback to ("mic-a", "spk-a") succeeds.
        let err = replace_active_mic_test(
            &mut slot,
            |active| {
                Some((
                    Some("mic-broken".to_string()),
                    active.output_device_id.clone(),
                ))
            },
            |in_id, out_id, _| {
                if in_id.as_deref() == Some("mic-broken") {
                    return Err(MediaEngineError::Unavailable("broken mic".to_string()));
                }
                Ok(FakeMicSession {
                    in_dev: in_id,
                    out_dev: out_id,
                })
            },
            |_| stop_calls += 1,
            || zero_emits += 1,
        )
        .expect_err("broken mic switch must return error");
        assert!(err.to_string().contains("broken mic"));
        assert_eq!(stop_calls, 1);
        assert_eq!(zero_emits, 0);
        let restored = slot.as_ref().expect("previous mic test should be restored");
        assert_eq!(restored.input_device_id.as_deref(), Some("mic-a"));
        assert_eq!(restored.output_device_id.as_deref(), Some("spk-a"));

        // Replacement fails AND rollback fails -> slot cleared, LocalMicLevel(0.0) emitted once.
        let err = replace_active_mic_test(
            &mut slot,
            |active| {
                active.loopback.then(|| {
                    (
                        active.input_device_id.clone(),
                        Some("spk-broken".to_string()),
                    )
                })
            },
            |_, _, _| {
                Err(MediaEngineError::Unavailable(
                    "audio subsystem gone".to_string(),
                ))
            },
            |_| stop_calls += 1,
            || zero_emits += 1,
        )
        .expect_err("failed switch must return error");
        assert!(err.to_string().contains("audio subsystem gone"));
        assert_eq!(stop_calls, 2);
        assert!(
            slot.is_none(),
            "mic test slot must be cleared on rollback failure"
        );
        assert_eq!(zero_emits, 1);
    }

    #[test]
    fn mic_test_output_switch_does_not_restart_meter_only_session() {
        let mut restarts = 0usize;
        let mut slot = Some(ActiveMicTest {
            session: FakeMicSession {
                in_dev: Some("mic-a".to_string()),
                out_dev: None,
            },
            input_device_id: Some("mic-a".to_string()),
            output_device_id: None,
            loopback: false,
        });

        let mut stops = 0usize;
        let mut zeros = 0usize;
        replace_active_mic_test(
            &mut slot,
            |active| {
                active
                    .loopback
                    .then(|| (active.input_device_id.clone(), Some("spk-b".to_string())))
            },
            |_, _, _| {
                restarts += 1;
                Err(MediaEngineError::OperationFailed(
                    "unexpected restart".to_string(),
                ))
            },
            |_| stops += 1,
            || zeros += 1,
        )
        .expect("meter-only output switch should be a no-op");
        assert_eq!(restarts, 0);
        assert_eq!(stops, 0);
        assert_eq!(zeros, 0);
        assert!(slot.is_some());
    }

    #[test]
    fn forward_to_worker_if_active_rejects_dead_session() {
        let engine = LiveKitMediaEngine::new();
        assert!(
            !engine
                .forward_to_worker_if_active(&WorkerCommand::StopScreenShare)
                .expect("idle engine returns Ok(false)")
        );

        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = Command::new(exe);
        cmd.arg("--list")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ManagedChild::spawn(&mut cmd).expect("spawn short-lived child");
        let stdin = child.take_stdin();
        let _ = child.wait_timeout(Duration::from_secs(5));

        let session = WorkerSession {
            child: Arc::new(Mutex::new(child)),
            stdin,
            stop_flag: Arc::new(AtomicBool::new(false)),
            stdout_thread: None,
            shm_thread: None,
            shm_path: std::env::temp_dir().join("rudis-rtc-dead-session-test.shm"),
            shutdown_done: false,
        };
        *engine.worker.lock().expect("worker lock") = Some(session);

        let err = engine
            .forward_to_worker_if_active(&WorkerCommand::StopScreenShare)
            .expect_err("dead worker session must fail forwarding");
        assert!(
            matches!(err, MediaEngineError::OperationFailed(ref msg) if msg.contains("not alive")),
            "expected OperationFailed(not alive), got {err:?}"
        );
    }

    #[test]
    fn dead_worker_setters_preserve_config_and_mic_test_state() {
        let engine = LiveKitMediaEngine::new();
        let mut rx = engine.subscribe_events();
        let peer_id = Uuid::new_v4();

        {
            let mut cfg = engine.config.lock().expect("config lock");
            cfg.audio_in = Some("mic-old".to_string());
            cfg.audio_out = Some("spk-old".to_string());
            cfg.voice_mode = VoiceMode::Vad {
                threshold_db: -42.0,
            };
            cfg.active_join = Some(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "test-token".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: Some("mic-old".to_string()),
                audio_out: Some("spk-old".to_string()),
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            });
        }
        #[cfg(feature = "local-media")]
        {
            *engine.mic_test.lock().expect("mic_test lock") = Some(ActiveMicTest {
                session: MicTestSession::dormant_for_test(),
                input_device_id: Some("mic-old".to_string()),
                output_device_id: Some("spk-old".to_string()),
                loopback: true,
            });
        }

        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = Command::new(exe);
        cmd.arg("--list")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ManagedChild::spawn(&mut cmd).expect("spawn short-lived child");
        let stdin = child.take_stdin();
        let _ = child.wait_timeout(Duration::from_secs(5));

        let session = WorkerSession {
            child: Arc::new(Mutex::new(child)),
            stdin,
            stop_flag: Arc::new(AtomicBool::new(false)),
            stdout_thread: None,
            shm_thread: None,
            shm_path: std::env::temp_dir()
                .join(format!("rudis-rtc-dead-setters-{}.shm", Uuid::new_v4())),
            shutdown_done: false,
        };
        *engine.worker.lock().expect("worker lock") = Some(session);

        let assert_not_alive = |res: Result<(), MediaEngineError>, label: &str| {
            let err = res.expect_err(label);
            assert!(
                matches!(err, MediaEngineError::OperationFailed(ref msg) if msg.contains("not alive")),
                "{label}: expected OperationFailed(not alive), got {err:?}"
            );
        };

        assert_not_alive(
            engine.set_audio_input(Some("mic-new".to_string())),
            "set_audio_input on dead worker",
        );
        assert_not_alive(
            engine.set_audio_output(Some("spk-new".to_string())),
            "set_audio_output on dead worker",
        );
        assert_not_alive(engine.set_mic_muted(true), "set_mic_muted on dead worker");
        assert_not_alive(engine.set_deafened(true), "set_deafened on dead worker");
        assert_not_alive(
            engine.set_voice_mode(VoiceMode::PushToTalk { active: true }),
            "set_voice_mode on dead worker",
        );
        assert_not_alive(engine.set_input_gain(1.5), "set_input_gain on dead worker");
        assert_not_alive(
            engine.set_master_output_volume(0.5),
            "set_master_output_volume on dead worker",
        );
        assert_not_alive(
            engine.set_ai_noise_suppression(false),
            "set_ai_noise_suppression on dead worker",
        );
        assert_not_alive(
            engine.set_peer_volume(peer_id, 0.25),
            "set_peer_volume on dead worker",
        );
        assert_not_alive(
            engine.set_screen_share_volume(peer_id, 0.25),
            "set_screen_share_volume on dead worker",
        );

        {
            let cfg = engine.config.lock().expect("config lock");
            assert_eq!(cfg.audio_in.as_deref(), Some("mic-old"));
            assert_eq!(cfg.audio_out.as_deref(), Some("spk-old"));
            assert_eq!(
                cfg.voice_mode,
                VoiceMode::Vad {
                    threshold_db: -42.0,
                }
            );
            let active = cfg.active_join.as_ref().expect("active_join intact");
            assert_eq!(active.audio_in.as_deref(), Some("mic-old"));
            assert_eq!(active.audio_out.as_deref(), Some("spk-old"));
            assert!(active.ai_noise_suppression);
        }
        assert!(!engine.is_mic_muted());
        assert!(!engine.is_deafened());
        assert_eq!(engine.input_gain(), 1.0);
        assert_eq!(engine.master_output_volume(), 1.0);
        assert!(engine.ai_noise_suppression.load(Ordering::Relaxed));
        assert_eq!(engine.peer_volume(peer_id), 1.0);
        assert_eq!(engine.screen_volume(peer_id), 1.0);
        assert!(
            rx.try_recv().is_err(),
            "dead worker errors must not emit switched or zero-level events"
        );

        #[cfg(feature = "local-media")]
        {
            let guard = engine.mic_test.lock().expect("mic_test lock");
            let active = guard.as_ref().expect("mic_test must remain active");
            assert_eq!(active.input_device_id.as_deref(), Some("mic-old"));
            assert_eq!(active.output_device_id.as_deref(), Some("spk-old"));
            assert!(active.loopback);
            assert!(
                !active.session.is_stopped_for_test(),
                "dead worker error must not stop or restart active mic test"
            );
        }
    }

    #[tokio::test]
    async fn worker_restart_does_not_replay_screen_share() {
        let mock = spawn_lib_mock_worker("screen-share-restart");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());
        let join_params = JoinParams {
            url: "wss://example.invalid".to_string(),
            token: "initial-token".to_string(),
            local_user_id: Uuid::new_v4(),
            with_video: false,
            audio_in: None,
            audio_out: None,
            camera: None,
            ai_noise_suppression: true,
            effective_mode: rudis_core::EffectiveNetworkMode::Normal,
            probe_pending: false,
        };
        engine
            .join_room(join_params)
            .await
            .expect("join mock worker");

        let initial_cfg = ScreenShareConfig {
            source_id: "monitor-1".to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        };
        engine
            .start_screen_share(initial_cfg)
            .expect("start_screen_share");
        engine
            .update_screen_share(
                ScreenResolution::P1080,
                ScreenFrameRate::Fps60,
                ScreenContentType::Clarity,
                ScreenAudioMode::System,
            )
            .expect("update_screen_share");

        // Force `refresh_token` onto the worker-restart path (simulating unexpected worker crash).
        if let Some(mut session) = engine.worker.lock().expect("worker lock").take() {
            session.shutdown();
        }
        let _ = std::fs::write(&mock.log_path, "");

        engine
            .refresh_token("refreshed-token-1".to_string())
            .await
            .expect("refresh_token restarts worker");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && content
                    .lines()
                    .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                    .any(|cmd| matches!(cmd, WorkerCommand::Join { .. }))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for restarted Join command"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        engine.leave_room().await.expect("leave mock worker");

        let restarted_log = std::fs::read_to_string(&mock.log_path).expect("read mock log");
        let restarted_cmds: Vec<WorkerCommand> = restarted_log
            .lines()
            .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
            .collect();

        assert!(
            matches!(
                restarted_cmds.first(),
                Some(WorkerCommand::Join { token, .. }) if token == "refreshed-token-1"
            ),
            "expected Join first after restart, got {restarted_cmds:?}"
        );
        assert!(
            !restarted_cmds
                .iter()
                .any(|cmd| matches!(cmd, WorkerCommand::StartScreenShare { .. })),
            "StartScreenShare must NEVER be silently replayed on worker restart: {restarted_cmds:?}"
        );
    }

    #[test]
    fn screen_share_stopped_event_resets_local_high_fps_flag() {
        let engine = LiveKitMediaEngine::new();
        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::ScreenShareStarted {
                width: 1920,
                height: 1080,
                fps: 60,
                audio_active: false,
            },
        );
        assert!(engine.shm_high_fps.load(Ordering::Acquire));

        update_shm_poll_for_event(
            &engine.config,
            &engine.shm_high_fps,
            &WorkerEvent::ScreenShareStopped {
                reason: Some("window_closed".to_string()),
            },
        );

        assert!(!engine.shm_high_fps.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn set_voice_mode_and_join_sanitize_non_finite_threshold_db() {
        let mock = spawn_lib_mock_worker("voice-mode-sanitize");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());

        engine
            .set_voice_mode(VoiceMode::Vad {
                threshold_db: f32::NAN,
            })
            .expect("cache NaN VAD threshold");
        assert_eq!(
            engine.config.lock().expect("config lock").voice_mode,
            VoiceMode::Vad {
                threshold_db: -42.0,
            }
        );

        engine
            .set_voice_mode(VoiceMode::Vad {
                threshold_db: f32::INFINITY,
            })
            .expect("cache +Inf VAD threshold");
        assert_eq!(
            engine.config.lock().expect("config lock").voice_mode,
            VoiceMode::Vad {
                threshold_db: -42.0,
            }
        );

        engine
            .set_voice_mode(VoiceMode::Vad {
                threshold_db: -200.0,
            })
            .expect("cache clamped low VAD threshold");
        assert_eq!(
            engine.config.lock().expect("config lock").voice_mode,
            VoiceMode::Vad {
                threshold_db: -96.0,
            }
        );

        engine
            .set_voice_mode(VoiceMode::Vad { threshold_db: 50.0 })
            .expect("cache clamped high VAD threshold");
        assert_eq!(
            engine.config.lock().expect("config lock").voice_mode,
            VoiceMode::Vad { threshold_db: 0.0 }
        );

        // Even if a non-finite value is present in config before join, Join IPC must sanitize it.
        engine.config.lock().expect("config lock").voice_mode = VoiceMode::Vad {
            threshold_db: f32::NEG_INFINITY,
        };
        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "test-token".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("join mock worker");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let first_line = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && let Some(line) = content.lines().next()
                && !line.trim().is_empty()
            {
                break line.to_string();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Join command log"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        engine.leave_room().await.expect("leave mock worker");

        assert!(
            !first_line.contains("\"threshold_db\":null"),
            "Join IPC JSON must not serialize threshold_db as null: {first_line}"
        );
        let cmd = decode_json_line::<WorkerCommand>(&first_line).expect("decode Join command");
        match cmd {
            WorkerCommand::Join { voice_mode, .. } => {
                assert_eq!(
                    voice_mode,
                    VoiceMode::Vad {
                        threshold_db: -42.0,
                    }
                );
            }
            other => panic!("expected Join command, got {other:?}"),
        }
    }

    #[test]
    fn format_worker_exit_reason_handles_none_and_exit_codes() {
        assert_eq!(format_worker_exit_reason(None), "worker_exited");

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                format_worker_exit_reason(Some(ExitStatus::from_raw(0))),
                "worker_exited:code=0"
            );
            assert_eq!(
                format_worker_exit_reason(Some(ExitStatus::from_raw(1 << 8))),
                "worker_exited:code=1"
            );
            assert_eq!(
                format_worker_exit_reason(Some(ExitStatus::from_raw(42 << 8))),
                "worker_exited:code=42"
            );
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            assert_eq!(
                format_worker_exit_reason(Some(ExitStatus::from_raw(0))),
                "worker_exited:code=0"
            );
            assert_eq!(
                format_worker_exit_reason(Some(ExitStatus::from_raw(1))),
                "worker_exited:code=1"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn format_worker_exit_reason_handles_unix_signals() {
        use std::os::unix::process::ExitStatusExt;

        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(4))),
            "worker_exited:signal=4(SIGILL)"
        );
        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(6))),
            "worker_exited:signal=6(SIGABRT)"
        );
        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(7))),
            "worker_exited:signal=7(SIGBUS)"
        );
        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(8))),
            "worker_exited:signal=8(SIGFPE)"
        );
        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(9))),
            "worker_exited:signal=9(SIGKILL)"
        );
        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(11))),
            "worker_exited:signal=11(SIGSEGV)"
        );
        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(15))),
            "worker_exited:signal=15(SIGTERM)"
        );
        // Unknown/unmapped signal number falls back to numeric signal without name.
        assert_eq!(
            format_worker_exit_reason(Some(ExitStatus::from_raw(31))),
            "worker_exited:signal=31"
        );
    }

    #[tokio::test]
    async fn restart_replay_race_keeps_worker_and_config_consistent() {
        let mock = spawn_lib_mock_worker("restart-replay-race");
        let engine = Arc::new(LiveKitMediaEngine::with_worker_binary(
            mock.bin_path.clone(),
        ));
        let share_cfg = ScreenShareConfig {
            source_id: SYNTHETIC_SCREEN_ID.to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        };

        for iter in 0..6_u32 {
            engine
                .join_room(JoinParams {
                    url: "wss://example.invalid".to_string(),
                    token: format!("initial-token-{iter}"),
                    local_user_id: Uuid::new_v4(),
                    with_video: false,
                    audio_in: None,
                    audio_out: None,
                    camera: None,
                    ai_noise_suppression: true,
                    effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                    probe_pending: false,
                })
                .await
                .expect("join mock worker");
            engine
                .start_screen_share(share_cfg.clone())
                .expect("start_screen_share");

            // Simulate worker crash before token-refresh restart.
            if let Some(mut session) = engine.worker.lock().expect("worker lock").take() {
                session.shutdown();
            }
            std::fs::write(&mock.log_path, "").expect("truncate mock log");

            let engine_for_setter = Arc::clone(&engine);
            let setter_thread = thread::spawn(move || {
                if iter % 2 == 1 {
                    thread::sleep(Duration::from_millis(1));
                }
                engine_for_setter
                    .set_mic_muted(true)
                    .expect("concurrent set_mic_muted");
                engine_for_setter
                    .stop_screen_share()
                    .expect("concurrent stop_screen_share");
            });

            engine
                .refresh_token(format!("refreshed-race-{iter}"))
                .await
                .expect("refresh_token restarts worker");
            setter_thread.join().expect("setter thread panicked");

            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                    && content
                        .lines()
                        .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                        .any(|cmd| matches!(cmd, WorkerCommand::Join { .. }))
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "iter {iter}: timed out waiting for restarted Join command"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            assert!(engine.is_mic_muted(), "iter {iter}: expected muted config");

            engine.leave_room().await.expect("leave mock worker");

            let log = std::fs::read_to_string(&mock.log_path).expect("read mock log");
            let cmds: Vec<WorkerCommand> = log
                .lines()
                .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                .collect();

            let mut worker_muted = false;
            let mut worker_sharing = false;
            for cmd in &cmds {
                match cmd {
                    WorkerCommand::Join { mic_muted, .. } => {
                        worker_muted = *mic_muted;
                    }
                    WorkerCommand::SetMicMuted { muted } => {
                        worker_muted = *muted;
                    }
                    WorkerCommand::SetDeafened { deafened: true } => {
                        worker_muted = true;
                    }
                    WorkerCommand::StartScreenShare { .. } => {
                        worker_sharing = true;
                    }
                    WorkerCommand::StopScreenShare => {
                        worker_sharing = false;
                    }
                    _ => {}
                }
            }

            assert!(
                worker_muted,
                "iter {iter}: worker missed concurrent mute update: {cmds:?}"
            );
            assert!(
                !worker_sharing,
                "iter {iter}: worker resurrected stopped screen share: {cmds:?}"
            );
            assert!(
                !cmds
                    .iter()
                    .any(|cmd| matches!(cmd, WorkerCommand::StartScreenShare { .. })),
                "iter {iter}: StartScreenShare must never be replayed on restart: {cmds:?}"
            );
        }
    }

    #[tokio::test]
    async fn failed_audio_device_switch_preserves_config_until_worker_confirms() {
        let mock = spawn_lib_mock_worker("audio-switch-confirm");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());
        let mut rx = engine.subscribe_events();

        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "initial-token".to_string(),
                local_user_id: Uuid::new_v4(),
                with_video: false,
                audio_in: Some("mic-initial".to_string()),
                audio_out: Some("spk-initial".to_string()),
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("join mock worker");

        engine
            .set_audio_input(Some("no-such-device-evo".to_string()))
            .expect("forward failing SetAudioInput");
        engine
            .set_audio_output(Some("no-such-device-evo".to_string()))
            .expect("forward failing SetAudioOutput");

        let mut saw_in_err = false;
        let mut saw_out_err = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !(saw_in_err && saw_out_err) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for audio switch error events (in={saw_in_err}, out={saw_out_err})"
            );
            if let Ok(Ok(MediaEvent::Error(msg))) = tokio::time::timeout(remaining, rx.recv()).await
            {
                if msg.contains("failed to switch audio input") {
                    saw_in_err = true;
                } else if msg.contains("failed to switch audio output") {
                    saw_out_err = true;
                }
            }
        }

        {
            let cfg = engine.config.lock().expect("config lock");
            assert_eq!(cfg.audio_in.as_deref(), Some("mic-initial"));
            assert_eq!(cfg.audio_out.as_deref(), Some("spk-initial"));
            let active = cfg.active_join.as_ref().expect("active_join");
            assert_eq!(active.audio_in.as_deref(), Some("mic-initial"));
            assert_eq!(active.audio_out.as_deref(), Some("spk-initial"));
        }

        // Restart via refresh_token must replay the last confirmed working devices, not the
        // failed ones.
        if let Some(mut session) = engine.worker.lock().expect("worker lock").take() {
            session.shutdown();
        }
        std::fs::write(&mock.log_path, "").expect("truncate mock log");

        engine
            .refresh_token("token-after-failed-switch".to_string())
            .await
            .expect("refresh_token restarts worker");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let restarted_join = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && let Some(join_cmd) = content
                    .lines()
                    .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                    .find(|cmd| matches!(cmd, WorkerCommand::Join { .. }))
            {
                break join_cmd;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for restarted Join command"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        match restarted_join {
            WorkerCommand::Join {
                audio_in,
                audio_out,
                ..
            } => {
                assert_eq!(audio_in.as_deref(), Some("mic-initial"));
                assert_eq!(audio_out.as_deref(), Some("spk-initial"));
            }
            other => panic!("expected Join command, got {other:?}"),
        }

        // Once the worker confirms a switch, cached config and active_join update to match.
        engine
            .set_audio_input(Some("mic-confirmed".to_string()))
            .expect("forward confirmed SetAudioInput");
        engine
            .set_audio_output(Some("spk-confirmed".to_string()))
            .expect("forward confirmed SetAudioOutput");

        let mut saw_in_ok = false;
        let mut saw_out_ok = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !(saw_in_ok && saw_out_ok) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for confirmed audio switch events (in={saw_in_ok}, out={saw_out_ok})"
            );
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(MediaEvent::AudioInputSwitched(id)))
                    if id.as_deref() == Some("mic-confirmed") =>
                {
                    saw_in_ok = true;
                }
                Ok(Ok(MediaEvent::AudioOutputSwitched(id)))
                    if id.as_deref() == Some("spk-confirmed") =>
                {
                    saw_out_ok = true;
                }
                _ => {}
            }
        }

        {
            let cfg = engine.config.lock().expect("config lock");
            assert_eq!(cfg.audio_in.as_deref(), Some("mic-confirmed"));
            assert_eq!(cfg.audio_out.as_deref(), Some("spk-confirmed"));
            let active = cfg.active_join.as_ref().expect("active_join");
            assert_eq!(active.audio_in.as_deref(), Some("mic-confirmed"));
            assert_eq!(active.audio_out.as_deref(), Some("spk-confirmed"));
        }

        engine.leave_room().await.expect("leave mock worker");
    }

    #[tokio::test]
    async fn restart_preserves_none_system_default_audio_devices() {
        let mock = spawn_lib_mock_worker("audio-default-restart");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());
        let user_id = Uuid::new_v4();

        // First call with concrete devices, then leave.
        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "first-call-token".to_string(),
                local_user_id: user_id,
                with_video: false,
                audio_in: Some("usb-mic".to_string()),
                audio_out: Some("usb-spk".to_string()),
                camera: Some("usb-cam".to_string()),
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("first join mock worker");
        engine.leave_room().await.expect("leave first call");

        // Second call joins with system default (`None`) devices without manually clearing `cfg`.
        // `join_room` must clear the stale concrete devices from `cfg` so a subsequent restart
        // does not resurrect them.
        engine
            .join_room(JoinParams {
                url: "wss://example.invalid".to_string(),
                token: "second-call-token".to_string(),
                local_user_id: user_id,
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                probe_pending: false,
            })
            .await
            .expect("second join with system default devices");

        if let Some(mut session) = engine.worker.lock().expect("worker lock").take() {
            session.shutdown();
        }
        std::fs::write(&mock.log_path, "").expect("truncate mock log");

        engine
            .refresh_token("token-system-default".to_string())
            .await
            .expect("refresh_token restarts worker");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let restarted_join = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && let Some(join_cmd) = content
                    .lines()
                    .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                    .find(|cmd| matches!(cmd, WorkerCommand::Join { .. }))
            {
                break join_cmd;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for restarted Join command"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        match restarted_join {
            WorkerCommand::Join {
                audio_in,
                audio_out,
                camera,
                ..
            } => {
                assert_eq!(audio_in, None);
                assert_eq!(audio_out, None);
                assert_eq!(camera, None);
            }
            other => panic!("expected Join command, got {other:?}"),
        }

        // Also exercise `join_room_locked(..., false)` directly with stale `Some(...)` params
        // to ensure `!reset_call_state` never overwrites `cfg.{audio_in,audio_out,camera} = None`.
        std::fs::write(&mock.log_path, "").expect("truncate mock log");
        engine
            .join_room_locked(
                JoinParams {
                    url: "wss://example.invalid".to_string(),
                    token: "token-direct-restart".to_string(),
                    local_user_id: user_id,
                    with_video: false,
                    audio_in: Some("mic-stale".to_string()),
                    audio_out: Some("spk-stale".to_string()),
                    camera: Some("cam-stale".to_string()),
                    ai_noise_suppression: true,
                    effective_mode: rudis_core::EffectiveNetworkMode::Normal,
                    probe_pending: false,
                },
                false,
            )
            .expect("direct restart join_room_locked");

        let deadline2 = std::time::Instant::now() + Duration::from_secs(3);
        let direct_join = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path)
                && let Some(join_cmd) = content
                    .lines()
                    .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                    .find(|cmd| matches!(cmd, WorkerCommand::Join { .. }))
            {
                break join_cmd;
            }
            assert!(
                std::time::Instant::now() < deadline2,
                "timed out waiting for direct restarted Join command"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        match direct_join {
            WorkerCommand::Join {
                audio_in,
                audio_out,
                camera,
                ..
            } => {
                assert_eq!(audio_in, None);
                assert_eq!(audio_out, None);
                assert_eq!(camera, None);
            }
            other => panic!("expected Join command, got {other:?}"),
        }

        {
            let cfg = engine.config.lock().expect("config lock");
            assert_eq!(cfg.audio_in, None);
            assert_eq!(cfg.audio_out, None);
            assert_eq!(cfg.camera, None);
            let active = cfg.active_join.as_ref().expect("active_join");
            assert_eq!(active.audio_in, None);
            assert_eq!(active.audio_out, None);
            assert_eq!(active.camera, None);
        }

        engine.leave_room().await.expect("leave mock worker");
    }

    #[tokio::test]
    async fn refresh_token_worker_restart_preserves_network_profile_and_replays_hw_h264_disabled() {
        let mock = spawn_lib_mock_worker("lowbw-restart");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());
        let local_user_id = Uuid::new_v4();

        engine
            .set_hw_h264_disabled(true)
            .expect("set hw_h264_disabled before join");
        engine
            .join_room(JoinParams {
                url: "wss://livekit.example.invalid".to_string(),
                token: "initial-token".to_string(),
                local_user_id,
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: EffectiveNetworkMode::Normal,
                probe_pending: true,
            })
            .await
            .expect("join with mock worker");

        engine
            .set_network_profile(
                EffectiveNetworkMode::Survival,
                NetworkTransportClass::Cellular,
                false,
            )
            .expect("set_network_profile");

        // Kill the worker to force restart path inside refresh_token.
        {
            let mut guard = engine.worker.lock().expect("worker lock");
            if let Some(session) = guard.as_mut() {
                session.shutdown();
            }
        }
        let _ = std::fs::write(&mock.log_path, "");

        engine
            .refresh_token("refreshed-survival-token".to_string())
            .await
            .expect("refresh_token restarts dead worker");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let cmds = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path) {
                let parsed: Vec<WorkerCommand> = content
                    .lines()
                    .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                    .collect();
                if parsed.len() >= 2 {
                    break parsed;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for restarted startup_cmds"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert!(
            matches!(
                &cmds[0],
                WorkerCommand::Join {
                    token,
                    effective_mode: EffectiveNetworkMode::Survival,
                    probe_pending: false,
                    ..
                } if token == "refreshed-survival-token"
            ),
            "expected restarted Join to preserve Survival profile, got {:?}",
            cmds[0]
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, WorkerCommand::SetHwH264Disabled { disabled: true })),
            "expected SetHwH264Disabled(true) replay in startup_cmds, got {cmds:?}"
        );

        engine.leave_room().await.expect("leave mock worker");
    }

    #[tokio::test]
    async fn set_network_profile_updates_active_join_even_when_worker_is_dead() {
        let mock = spawn_lib_mock_worker("lowbw-dead-worker-profile");
        let engine = LiveKitMediaEngine::with_worker_binary(mock.bin_path.clone());
        let local_user_id = Uuid::new_v4();

        engine
            .join_room(JoinParams {
                url: "wss://livekit.example.invalid".to_string(),
                token: "initial-token".to_string(),
                local_user_id,
                with_video: false,
                audio_in: None,
                audio_out: None,
                camera: None,
                ai_noise_suppression: true,
                effective_mode: EffectiveNetworkMode::Normal,
                probe_pending: true,
            })
            .await
            .expect("join with mock worker");

        // Kill the worker BEFORE calling set_network_profile / set_hw_h264_disabled.
        {
            let mut guard = engine.worker.lock().expect("worker lock");
            if let Some(session) = guard.as_mut() {
                session.shutdown();
            }
        }
        let _ = std::fs::write(&mock.log_path, "");

        assert!(
            engine
                .set_network_profile(
                    EffectiveNetworkMode::Survival,
                    NetworkTransportClass::Cellular,
                    false,
                )
                .is_err(),
            "forwarding to dead worker returns Err"
        );
        assert!(
            engine.set_hw_h264_disabled(true).is_err(),
            "forwarding hw_h264_disabled to dead worker returns Err"
        );

        engine
            .refresh_token("refreshed-after-dead-profile".to_string())
            .await
            .expect("refresh_token restarts dead worker");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let cmds = loop {
            if let Ok(content) = std::fs::read_to_string(&mock.log_path) {
                let parsed: Vec<WorkerCommand> = content
                    .lines()
                    .filter_map(|line| decode_json_line::<WorkerCommand>(line).ok())
                    .collect();
                if parsed.len() >= 2 {
                    break parsed;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for restarted startup_cmds"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert!(
            matches!(
                &cmds[0],
                WorkerCommand::Join {
                    token,
                    effective_mode: EffectiveNetworkMode::Survival,
                    probe_pending: false,
                    ..
                } if token == "refreshed-after-dead-profile"
            ),
            "restarted Join must preserve Survival profile updated while worker was dead, got {:?}",
            cmds[0]
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, WorkerCommand::SetHwH264Disabled { disabled: true })),
            "restarted worker must replay SetHwH264Disabled(true) updated while worker was dead, got {cmds:?}"
        );

        engine.leave_room().await.expect("leave mock worker");
    }
}
