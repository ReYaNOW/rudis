//! Control IPC (JSON-lines over stdio) and shared-memory video ring buffer (`memmap2`)
//! between `LiveKitMediaEngine` and `rudis-media-worker`.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use memmap2::{MmapMut, MmapOptions};
use rudis_core::traits::{
    AudioAppSourceInfo, CallPipelineTelemetry, DeviceId, MediaEvent, RemoteTrackKind,
    RemoteVideoQuality, ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution,
    ScreenShareConfig, ScreenSourceInfo, TileScreenSubscription, VideoSlot, VoiceMode,
};
use rudis_proto::models::{EffectiveNetworkMode, NetworkTransportClass};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::video::{MAX_VIDEO_HEIGHT, MAX_VIDEO_WIDTH, checked_rgba_len};

/// Maximum length of a single control IPC JSON line (64 KiB).
pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;
/// Synthetic audio input device ID for deterministic headless/E2E testing.
pub const SYNTHETIC_AUDIO_INPUT_ID: &str = "rudis:synthetic:audio_in";
/// Synthetic null audio output device ID for deterministic headless/E2E testing.
pub const SYNTHETIC_AUDIO_OUTPUT_ID: &str = "rudis:synthetic:audio_out";
/// Synthetic camera device ID for deterministic headless/E2E testing.
pub const SYNTHETIC_CAMERA_ID: &str = "rudis:synthetic:camera";
/// Synthetic screen-share video source ID for deterministic headless/E2E testing.
pub const SYNTHETIC_SCREEN_ID: &str = "rudis:synthetic:screen";
/// Synthetic screen-share audio source ID for deterministic headless/E2E testing.
pub const SYNTHETIC_SCREEN_AUDIO_ID: &str = "rudis:synthetic:screen_audio";
/// Magic header for Rudis shared-memory video ring files.
pub const SHM_MAGIC: [u8; 4] = *b"RDSV";
/// Shared-memory ring layout format version.
pub const SHM_VERSION: u32 = 1;
/// Global header size in bytes.
pub const SHM_HEADER_SIZE: usize = 64;
/// Per-slot metadata header size in bytes.
pub const SHM_SLOT_HEADER_SIZE: usize = 48;
/// Default number of slots in the shared-memory video ring.
pub const DEFAULT_SHM_SLOT_COUNT: u32 = 12;
/// Default per-slot payload capacity (1920x1080x4 premultiplied RGBA8).
pub const DEFAULT_SHM_SLOT_CAPACITY: usize = 1920 * 1080 * 4;
/// Maximum allowed slot count in an shm header.
pub const MAX_SHM_SLOT_COUNT: u32 = 16;
/// Maximum allowed per-slot payload capacity (4K UHD RGBA8).
pub const MAX_SHM_SLOT_CAPACITY: usize =
    (MAX_VIDEO_WIDTH as usize) * (MAX_VIDEO_HEIGHT as usize) * 4;

pub const SLOT_KIND_LOCAL: u32 = 0;
pub const SLOT_KIND_REMOTE: u32 = 1;
pub const SLOT_KIND_LOCAL_SCREEN: u32 = 2;
pub const SLOT_KIND_REMOTE_SCREEN: u32 = 3;

/// Errors returned by control IPC or shared-memory ring buffer operations.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IPC line exceeds maximum size ({0} bytes)")]
    LineTooLarge(usize),
    #[error("corrupt shm header: {0}")]
    CorruptHeader(String),
    #[error("corrupt shm video frame: {0}")]
    CorruptFrame(String),
    #[error("shm frame payload ({actual} bytes) exceeds slot capacity ({capacity} bytes)")]
    FrameTooLarge { actual: usize, capacity: usize },
}

fn default_unit_gain() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

/// Control commands sent from `LiveKitMediaEngine` to `rudis-media-worker` (JSON-lines on stdin).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum WorkerCommand {
    Join {
        url: String,
        token: String,
        local_user_id: Uuid,
        with_video: bool,
        audio_in: Option<DeviceId>,
        audio_out: Option<DeviceId>,
        camera: Option<DeviceId>,
        shm_path: String,
        voice_mode: VoiceMode,
        mic_muted: bool,
        deafened: bool,
        #[serde(default = "default_unit_gain")]
        input_gain: f32,
        #[serde(default = "default_unit_gain")]
        master_output_volume: f32,
        #[serde(default = "default_true")]
        ai_noise_suppression: bool,
        #[serde(default)]
        effective_mode: EffectiveNetworkMode,
        #[serde(default)]
        probe_pending: bool,
    },
    RefreshToken {
        token: String,
    },
    Leave,
    SetAudioInput {
        device_id: Option<DeviceId>,
    },
    SetAudioOutput {
        device_id: Option<DeviceId>,
    },
    SetMicMuted {
        muted: bool,
    },
    SetDeafened {
        deafened: bool,
    },
    SetVoiceMode {
        mode: VoiceMode,
    },
    SetInputGain {
        gain: f32,
    },
    SetMasterOutputVolume {
        gain: f32,
    },
    SetAiNoiseSuppression {
        enabled: bool,
    },
    SetPeerVolume {
        user_id: Uuid,
        gain: f32,
    },
    SetCameraEnabled {
        enabled: bool,
        device_id: Option<DeviceId>,
    },
    ListScreenSources,
    StartScreenShare {
        config: ScreenShareConfig,
    },
    UpdateScreenShare {
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
        audio_mode: ScreenAudioMode,
    },
    StopScreenShare,
    SetScreenShareVolume {
        user_id: Uuid,
        gain: f32,
    },
    SetHwH264Disabled {
        disabled: bool,
    },
    ForcePttRelease,
    SetNetworkProfile {
        mode: EffectiveNetworkMode,
        transport: NetworkTransportClass,
        probe_pending: bool,
    },
    SetRemoteTrackSubscription {
        user_id: Uuid,
        track_sid: String,
        subscribed: bool,
        quality: Option<RemoteVideoQuality>,
        disable_fec: bool,
    },
    SetTileScreenSubscription {
        subscription: Option<TileScreenSubscription>,
    },
    SendRoomData {
        topic: String,
        payload: Vec<u8>,
        reliable: bool,
        destination_identities: Vec<Uuid>,
    },
}

/// Events emitted by `rudis-media-worker` back to `LiveKitMediaEngine` (JSON-lines on stdout).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WorkerEvent {
    Ready,
    Connected,
    Reconnecting,
    Disconnected {
        reason: String,
    },
    TokenRefreshed {
        token: String,
    },
    SpeakingChanged {
        user_id: Uuid,
        speaking: bool,
    },
    LocalMicLevel {
        level: f32,
    },
    RemoteAudioLevel {
        user_id: Uuid,
        level: f32,
    },
    ConnectionQualityChanged {
        rtt_ms: u32,
        #[serde(default)]
        jitter_ms: u32,
        loss_pct: f32,
        transport: String,
        #[serde(default)]
        screen_codec: Option<String>,
        #[serde(default)]
        screen_hw_encoder: Option<bool>,
        #[serde(default)]
        screen_bitrate_kbps: Option<u32>,
        #[serde(default)]
        available_incoming_bitrate_kbps: Option<u32>,
    },
    PipelineTelemetry {
        telemetry: CallPipelineTelemetry,
    },
    AudioInputSwitched {
        device_id: Option<DeviceId>,
    },
    AudioOutputSwitched {
        device_id: Option<DeviceId>,
    },
    ScreenSourcesUpdated {
        video: Vec<ScreenSourceInfo>,
        audio: Vec<AudioAppSourceInfo>,
    },
    ScreenShareStarted {
        width: u32,
        height: u32,
        fps: u32,
        audio_active: bool,
    },
    ScreenShareUpdated {
        width: u32,
        height: u32,
        fps: u32,
        audio_active: bool,
    },
    ScreenShareStopped {
        #[serde(default)]
        reason: Option<String>,
    },
    ScreenAudioUnavailable {
        reason: String,
    },
    RemoteScreenShareChanged {
        user_id: Uuid,
        active: bool,
        width: u32,
        height: u32,
        fps: u32,
    },
    RemoteScreenAudioChanged {
        user_id: Uuid,
        active: bool,
    },
    RemoteTrackPublished {
        user_id: Uuid,
        source: RemoteTrackKind,
        track_sid: String,
        width: u32,
        height: u32,
        fps: u32,
    },
    RemoteTrackUnpublished {
        user_id: Uuid,
        source: RemoteTrackKind,
        track_sid: String,
    },
    ParticipantDisconnected {
        user_id: Uuid,
    },
    RoomDataReceived {
        sender_id: Uuid,
        topic: String,
        payload: Vec<u8>,
    },
    Error {
        message: String,
    },
}

impl WorkerEvent {
    /// Convert a worker event into a public [`MediaEvent`], if applicable.
    #[must_use]
    pub fn into_media_event(self) -> Option<MediaEvent> {
        match self {
            Self::Ready | Self::TokenRefreshed { .. } => None,
            Self::Connected => Some(MediaEvent::Connected),
            Self::Reconnecting => Some(MediaEvent::Reconnecting),
            Self::Disconnected { reason } => Some(MediaEvent::Disconnected { reason }),
            Self::SpeakingChanged { user_id, speaking } => {
                Some(MediaEvent::SpeakingChanged { user_id, speaking })
            }
            Self::LocalMicLevel { level } => Some(MediaEvent::LocalMicLevel(level)),
            Self::RemoteAudioLevel { user_id, level } => {
                Some(MediaEvent::RemoteAudioLevel { user_id, level })
            }
            Self::ConnectionQualityChanged {
                rtt_ms,
                jitter_ms,
                loss_pct,
                transport,
                screen_codec,
                screen_hw_encoder,
                screen_bitrate_kbps,
                available_incoming_bitrate_kbps,
            } => Some(MediaEvent::ConnectionQualityChanged {
                rtt_ms,
                jitter_ms,
                loss_pct,
                transport,
                screen_codec,
                screen_hw_encoder,
                screen_bitrate_kbps,
                available_incoming_bitrate_kbps,
            }),
            Self::PipelineTelemetry { telemetry } => Some(MediaEvent::PipelineTelemetry(telemetry)),
            Self::AudioInputSwitched { device_id } => {
                Some(MediaEvent::AudioInputSwitched(device_id))
            }
            Self::AudioOutputSwitched { device_id } => {
                Some(MediaEvent::AudioOutputSwitched(device_id))
            }
            Self::ScreenSourcesUpdated { video, audio } => {
                Some(MediaEvent::ScreenSourcesUpdated { video, audio })
            }
            Self::ScreenShareStarted {
                width,
                height,
                fps,
                audio_active,
            } => Some(MediaEvent::ScreenShareStarted {
                width,
                height,
                fps,
                audio_active,
            }),
            Self::ScreenShareUpdated {
                width,
                height,
                fps,
                audio_active,
            } => Some(MediaEvent::ScreenShareUpdated {
                width,
                height,
                fps,
                audio_active,
            }),
            Self::ScreenShareStopped { reason } => Some(MediaEvent::ScreenShareStopped { reason }),
            Self::ScreenAudioUnavailable { reason } => {
                Some(MediaEvent::ScreenAudioUnavailable { reason })
            }
            Self::RemoteScreenShareChanged {
                user_id,
                active,
                width,
                height,
                fps,
            } => Some(MediaEvent::RemoteScreenShareChanged {
                user_id,
                active,
                width,
                height,
                fps,
            }),
            Self::RemoteScreenAudioChanged { user_id, active } => {
                Some(MediaEvent::RemoteScreenAudioChanged { user_id, active })
            }
            Self::RemoteTrackPublished {
                user_id,
                source,
                track_sid,
                width,
                height,
                fps,
            } => Some(MediaEvent::RemoteTrackPublished {
                user_id,
                source,
                track_sid,
                width,
                height,
                fps,
            }),
            Self::RemoteTrackUnpublished {
                user_id,
                source,
                track_sid,
            } => Some(MediaEvent::RemoteTrackUnpublished {
                user_id,
                source,
                track_sid,
            }),
            Self::ParticipantDisconnected { user_id } => {
                Some(MediaEvent::ParticipantDisconnected { user_id })
            }
            Self::RoomDataReceived {
                sender_id,
                topic,
                payload,
            } => Some(MediaEvent::RoomDataReceived {
                sender_id,
                topic,
                payload,
            }),
            Self::Error { message } => Some(MediaEvent::Error(message)),
        }
    }
}

/// Encode a serializable IPC message as a newline-terminated JSON string.
pub fn encode_json_line<T: Serialize>(value: &T) -> Result<String, IpcError> {
    let mut line = serde_json::to_string(value)?;
    if line.len() >= MAX_IPC_LINE_BYTES {
        return Err(IpcError::LineTooLarge(line.len()));
    }
    line.push('\n');
    Ok(line)
}

/// Decode a single IPC JSON line with size validation.
pub fn decode_json_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, IpcError> {
    if line.len() > MAX_IPC_LINE_BYTES {
        return Err(IpcError::LineTooLarge(line.len()));
    }
    Ok(serde_json::from_str(line.trim())?)
}

/// Metadata for a validated frame read from the shared-memory ring buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShmFrameMeta {
    pub seq: u64,
    pub slot: VideoSlot,
    pub width: u32,
    pub height: u32,
    pub payload_len: usize,
}

/// Shared-memory video ring buffer backed by `memmap2::MmapMut`.
///
/// Uses a per-slot seqlock (`seq_before` odd while writing, `seq_after = seq_before + 1` once
/// committed) so the reader never observes a torn frame and rejects any corrupt dimensions or
/// out-of-bounds payload lengths.
pub struct ShmVideoRing {
    path: PathBuf,
    remove_on_drop: bool,
    mmap: Option<MmapMut>,
    slot_count: u32,
    slot_capacity: usize,
    slot_stride: usize,
    next_seq: u64,
    last_read_seq: Vec<u64>,
    last_delivered_seq: HashMap<VideoSlot, u64>,
    scratch: Vec<u8>,
}

impl ShmVideoRing {
    /// Create and initialize a new shared-memory ring file (owned by caller; removed on drop).
    pub fn create(path: PathBuf, slot_count: u32, slot_capacity: usize) -> Result<Self, IpcError> {
        if slot_count == 0 || slot_count > MAX_SHM_SLOT_COUNT {
            return Err(IpcError::CorruptHeader(format!(
                "invalid slot_count {slot_count}"
            )));
        }
        if slot_capacity == 0 || slot_capacity > MAX_SHM_SLOT_CAPACITY {
            return Err(IpcError::CorruptHeader(format!(
                "invalid slot_capacity {slot_capacity}"
            )));
        }
        let slot_stride = aligned_slot_stride(slot_capacity)?;
        let total_size = checked_ring_size(slot_count, slot_stride)?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;

            opts.mode(0o600);
        }
        let file = opts.open(&path)?;
        file.set_len(total_size as u64)?;

        let mut mmap = map_file_mut(&file)?;
        if !(mmap.as_ptr() as usize).is_multiple_of(std::mem::align_of::<AtomicU64>()) {
            return Err(IpcError::CorruptHeader(
                "shm mapping is not 8-byte aligned".to_string(),
            ));
        }
        let base_ptr = mmap.as_mut_ptr();
        // SAFETY: `mmap` has length `total_size >= SHM_HEADER_SIZE` (64) and is 8-byte aligned.
        unsafe {
            atomic_write_bytes_u32(base_ptr, 0, &SHM_MAGIC);
            atomic_u32_store(base_ptr, 4, SHM_VERSION, Ordering::Relaxed);
            atomic_u32_store(base_ptr, 8, slot_count, Ordering::Relaxed);
            atomic_u32_store(base_ptr, 12, slot_capacity as u32, Ordering::Relaxed);
            atomic_u64_store(base_ptr, 16, 0, Ordering::Release);
        }
        fence(Ordering::Release);

        Ok(Self {
            path,
            remove_on_drop: true,
            mmap: Some(mmap),
            slot_count,
            slot_capacity,
            slot_stride,
            next_seq: 0,
            last_read_seq: vec![0; slot_count as usize],
            last_delivered_seq: HashMap::new(),
            scratch: Vec::new(),
        })
    }

    /// Open and validate an existing shared-memory ring file (does not remove file on drop).
    pub fn open(path: &Path) -> Result<Self, IpcError> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let file_len = usize::try_from(file.metadata()?.len())
            .map_err(|_| IpcError::CorruptHeader("file size overflows usize".to_string()))?;
        if file_len < SHM_HEADER_SIZE {
            return Err(IpcError::CorruptHeader(
                "file shorter than header".to_string(),
            ));
        }

        let mmap = map_file_mut(&file)?;
        if !(mmap.as_ptr() as usize).is_multiple_of(std::mem::align_of::<AtomicU64>()) {
            return Err(IpcError::CorruptHeader(
                "shm mapping is not 8-byte aligned".to_string(),
            ));
        }
        fence(Ordering::Acquire);
        let base_ptr = mmap.as_ptr();
        let mut magic = [0_u8; 4];
        // SAFETY: `file_len >= SHM_HEADER_SIZE` (64) and `base_ptr` is 8-byte aligned.
        let (version, slot_count, slot_capacity) = unsafe {
            atomic_read_bytes_u32(base_ptr, 0, &mut magic);
            (
                atomic_u32_load(base_ptr, 4, Ordering::Relaxed),
                atomic_u32_load(base_ptr, 8, Ordering::Relaxed),
                atomic_u32_load(base_ptr, 12, Ordering::Relaxed) as usize,
            )
        };
        if magic != SHM_MAGIC {
            return Err(IpcError::CorruptHeader("invalid magic bytes".to_string()));
        }
        if version != SHM_VERSION {
            return Err(IpcError::CorruptHeader(format!(
                "unsupported shm version {version}"
            )));
        }
        if slot_count == 0 || slot_count > MAX_SHM_SLOT_COUNT {
            return Err(IpcError::CorruptHeader(format!(
                "invalid slot_count {slot_count}"
            )));
        }
        if slot_capacity == 0 || slot_capacity > MAX_SHM_SLOT_CAPACITY {
            return Err(IpcError::CorruptHeader(format!(
                "invalid slot_capacity {slot_capacity}"
            )));
        }
        let slot_stride = aligned_slot_stride(slot_capacity)?;
        let expected_size = checked_ring_size(slot_count, slot_stride)?;
        if file_len < expected_size {
            return Err(IpcError::CorruptHeader(format!(
                "file size {file_len} smaller than expected {expected_size}"
            )));
        }

        Ok(Self {
            path: path.to_path_buf(),
            remove_on_drop: false,
            mmap: Some(mmap),
            slot_count,
            slot_capacity,
            slot_stride,
            next_seq: 0,
            last_read_seq: vec![0; slot_count as usize],
            last_delivered_seq: HashMap::new(),
            scratch: Vec::new(),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn slot_count(&self) -> u32 {
        self.slot_count
    }

    #[must_use]
    pub fn slot_capacity(&self) -> usize {
        self.slot_capacity
    }

    /// Write a premultiplied RGBA8 frame into the next ring slot.
    pub fn write_frame(
        &mut self,
        slot: VideoSlot,
        width: u32,
        height: u32,
        premul_rgba: &[u8],
    ) -> Result<u64, IpcError> {
        let Some(expected_len) = checked_rgba_len(width, height) else {
            return Err(IpcError::CorruptFrame(format!(
                "invalid frame dimensions {width}x{height}"
            )));
        };
        if premul_rgba.len() < expected_len {
            return Err(IpcError::CorruptFrame(format!(
                "payload length {} shorter than {width}x{height}x4 ({expected_len})",
                premul_rgba.len()
            )));
        }
        if expected_len > self.slot_capacity {
            return Err(IpcError::FrameTooLarge {
                actual: expected_len,
                capacity: self.slot_capacity,
            });
        }

        let slot_idx = (self.next_seq % u64::from(self.slot_count)) as usize;
        self.next_seq = self.next_seq.saturating_add(1);
        let seq_before = self.next_seq.saturating_mul(2).saturating_sub(1);
        let seq_after = seq_before.saturating_add(1);

        let base = self.slot_offset(slot_idx);
        let Some(mmap) = self.mmap.as_mut() else {
            return Err(IpcError::CorruptHeader(
                "shm mapping unavailable".to_string(),
            ));
        };
        let base_ptr = mmap.as_mut_ptr();
        let (kind, uuid_bytes) = match slot {
            VideoSlot::LocalPreview => (SLOT_KIND_LOCAL, [0_u8; 16]),
            VideoSlot::Remote(id) => (SLOT_KIND_REMOTE, *id.as_bytes()),
            VideoSlot::LocalScreen => (SLOT_KIND_LOCAL_SCREEN, [0_u8; 16]),
            VideoSlot::RemoteScreen(id) => (SLOT_KIND_REMOTE_SCREEN, *id.as_bytes()),
        };
        let payload_start = base + SHM_SLOT_HEADER_SIZE;

        // SAFETY: `base` and `payload_start` are 8-byte aligned (`SHM_HEADER_SIZE` = 64,
        // `SHM_SLOT_HEADER_SIZE` = 48, `slot_stride` is rounded up to 8-byte alignment),
        // `expected_len <= self.slot_capacity` so the 8-byte padded payload fits within
        // `self.slot_stride - SHM_SLOT_HEADER_SIZE`, and the entire slot lies within `self.mmap`.
        unsafe {
            atomic_u64_store(base_ptr, base, seq_before, Ordering::Release);
            fence(Ordering::Release);

            atomic_u32_store(base_ptr, base + 8, kind, Ordering::Relaxed);
            atomic_u32_store(base_ptr, base + 12, width, Ordering::Relaxed);
            atomic_u32_store(base_ptr, base + 16, height, Ordering::Relaxed);
            atomic_u32_store(base_ptr, base + 20, expected_len as u32, Ordering::Relaxed);
            atomic_write_bytes_u32(base_ptr, base + 24, &uuid_bytes);
            atomic_write_bytes_u64(base_ptr, payload_start, &premul_rgba[..expected_len]);

            fence(Ordering::Release);
            atomic_u64_store(base_ptr, base + 40, seq_after, Ordering::Release);
            atomic_u64_store(base_ptr, 16, self.next_seq, Ordering::Release);
        }

        Ok(self.next_seq)
    }

    /// Read the newest unseen committed frame per [`VideoSlot`] in ascending `seq` order.
    ///
    /// Uses a 2-pass algorithm:
    /// - Pass 1 inspects slot headers only, discards torn/in-progress slots, and selects the
    ///   strictly highest `seq` per unique [`VideoSlot`], advancing `last_read_seq` only for
    ///   valid superseded (stale) slots.
    /// - Pass 2 copies payloads exclusively for the winning slots (in ascending `seq` order) via
    ///   `AtomicU64` loads, advancing each winner's `last_read_seq` only after the final seqlock
    ///   verification succeeds.
    pub fn read_new_frames<F>(&mut self, mut on_frame: F) -> Result<usize, IpcError>
    where
        F: FnMut(ShmFrameMeta, &[u8]),
    {
        struct SlotCandidate {
            slot_idx: usize,
            base: usize,
            seq_before: u64,
            seq_after: u64,
            slot: VideoSlot,
            width: u32,
            height: u32,
            payload_len: usize,
        }

        let Some(mmap) = self.mmap.as_ref() else {
            return Err(IpcError::CorruptHeader(
                "shm mapping unavailable".to_string(),
            ));
        };
        let base_ptr = mmap.as_ptr();
        fence(Ordering::Acquire);
        let mut magic = [0_u8; 4];
        // SAFETY: `self.mmap` is at least `SHM_HEADER_SIZE` bytes and 8-byte aligned.
        let version = unsafe {
            atomic_read_bytes_u32(base_ptr, 0, &mut magic);
            atomic_u32_load(base_ptr, 4, Ordering::Relaxed)
        };
        if magic != SHM_MAGIC || version != SHM_VERSION {
            return Err(IpcError::CorruptHeader(
                "shm header corrupted during read".to_string(),
            ));
        }

        let seq_changed = |base: usize, seq_before: u64, seq_after: u64| -> bool {
            fence(Ordering::Acquire);
            // SAFETY: `base` and `base + 40` are 8-byte aligned and in-bounds for `slot_idx < slot_count`.
            let (before_now, after_now) = unsafe {
                (
                    atomic_u64_load(base_ptr, base, Ordering::Relaxed),
                    atomic_u64_load(base_ptr, base + 40, Ordering::Relaxed),
                )
            };
            before_now != seq_before || after_now != seq_after
        };

        // Pass 1: inspect headers only and select the strictly newest slot per VideoSlot.
        let mut winners: Vec<SlotCandidate> = Vec::new();
        for slot_idx in 0..(self.slot_count as usize) {
            let base = self.slot_offset(slot_idx);
            // SAFETY: `base + 40` is 8-byte aligned and in-bounds for `slot_idx < slot_count`.
            let seq_after = unsafe { atomic_u64_load(base_ptr, base + 40, Ordering::Acquire) };
            if seq_after == 0 || seq_after <= self.last_read_seq[slot_idx] {
                continue;
            }
            if !seq_after.is_multiple_of(2) {
                tracing::warn!(
                    slot_idx,
                    seq_after,
                    "skipping corrupt SHM video slot with odd seq_after"
                );
                self.last_read_seq[slot_idx] = seq_after;
                continue;
            }

            // SAFETY: `base` is 8-byte aligned and in-bounds for `slot_idx < slot_count`.
            let seq_before = unsafe { atomic_u64_load(base_ptr, base, Ordering::Acquire) };
            if seq_before.saturating_add(1) != seq_after {
                // Writer is currently updating this slot; skip torn frame and retry next poll.
                continue;
            }

            let mut uuid_bytes = [0_u8; 16];
            // SAFETY: `base + 8..base + 40` is 4-byte aligned and in-bounds.
            let (kind, width, height, payload_len) = unsafe {
                let kind = atomic_u32_load(base_ptr, base + 8, Ordering::Relaxed);
                let width = atomic_u32_load(base_ptr, base + 12, Ordering::Relaxed);
                let height = atomic_u32_load(base_ptr, base + 16, Ordering::Relaxed);
                let payload_len = atomic_u32_load(base_ptr, base + 20, Ordering::Relaxed) as usize;
                atomic_read_bytes_u32(base_ptr, base + 24, &mut uuid_bytes);
                (kind, width, height, payload_len)
            };

            let slot = match kind {
                SLOT_KIND_LOCAL => VideoSlot::LocalPreview,
                SLOT_KIND_REMOTE => VideoSlot::Remote(Uuid::from_bytes(uuid_bytes)),
                SLOT_KIND_LOCAL_SCREEN => VideoSlot::LocalScreen,
                SLOT_KIND_REMOTE_SCREEN => VideoSlot::RemoteScreen(Uuid::from_bytes(uuid_bytes)),
                other => {
                    if seq_changed(base, seq_before, seq_after) {
                        continue;
                    }
                    tracing::warn!(
                        slot_idx,
                        kind = other,
                        seq_after,
                        "skipping corrupt SHM video slot with unknown kind"
                    );
                    self.last_read_seq[slot_idx] = seq_after;
                    continue;
                }
            };

            let Some(expected_len) = checked_rgba_len(width, height) else {
                if seq_changed(base, seq_before, seq_after) {
                    continue;
                }
                tracing::warn!(
                    slot_idx,
                    width,
                    height,
                    seq_after,
                    "skipping corrupt SHM video slot with invalid dimensions"
                );
                self.last_read_seq[slot_idx] = seq_after;
                continue;
            };
            if payload_len != expected_len {
                if seq_changed(base, seq_before, seq_after) {
                    continue;
                }
                tracing::warn!(
                    slot_idx,
                    payload_len,
                    expected_len,
                    width,
                    height,
                    seq_after,
                    "skipping corrupt SHM video slot with mismatched payload_len"
                );
                self.last_read_seq[slot_idx] = seq_after;
                continue;
            }
            if payload_len > self.slot_capacity {
                if seq_changed(base, seq_before, seq_after) {
                    continue;
                }
                tracing::warn!(
                    slot_idx,
                    payload_len,
                    capacity = self.slot_capacity,
                    seq_after,
                    "skipping corrupt SHM video slot exceeding slot capacity"
                );
                self.last_read_seq[slot_idx] = seq_after;
                continue;
            }

            // Confirm the header itself was not torn before recording this candidate.
            if seq_changed(base, seq_before, seq_after) {
                continue;
            }

            // Never deliver a frame older than or equal to the latest seq already delivered
            // for this VideoSlot (guards against ring wraparound / torn-slot races).
            let frame_seq = seq_after / 2;
            if self
                .last_delivered_seq
                .get(&slot)
                .is_some_and(|&last_seq| frame_seq <= last_seq)
            {
                self.last_read_seq[slot_idx] = seq_after;
                continue;
            }

            let candidate = SlotCandidate {
                slot_idx,
                base,
                seq_before,
                seq_after,
                slot,
                width,
                height,
                payload_len,
            };

            if let Some(existing) = winners.iter_mut().find(|w| w.slot == slot) {
                if candidate.seq_after > existing.seq_after {
                    self.last_read_seq[existing.slot_idx] = existing.seq_after;
                    *existing = candidate;
                } else {
                    self.last_read_seq[candidate.slot_idx] = candidate.seq_after;
                }
            } else {
                if winners.is_empty() {
                    winners.reserve(self.slot_count as usize);
                }
                winners.push(candidate);
            }
        }

        // Pass 2: deliver winners in ascending sequence order, copying payloads via AtomicU64.
        winners.sort_by_key(|c| c.seq_after);

        let mut delivered = 0usize;
        for cand in winners {
            if self.scratch.len() < cand.payload_len {
                self.scratch.resize(cand.payload_len, 0);
            }
            let payload_start = cand.base + SHM_SLOT_HEADER_SIZE;
            // SAFETY: `payload_start` is 8-byte aligned, `cand.payload_len <= self.slot_capacity`,
            // and `self.slot_stride` rounds `SHM_SLOT_HEADER_SIZE + self.slot_capacity` up to
            // 8 bytes, keeping the padded `AtomicU64` read strictly in-bounds.
            unsafe {
                atomic_read_bytes_u64(
                    base_ptr,
                    payload_start,
                    &mut self.scratch[..cand.payload_len],
                );
            }

            // Verify writer did not overwrite this slot while we copied the payload.
            if seq_changed(cand.base, cand.seq_before, cand.seq_after) {
                continue;
            }

            let frame_seq = cand.seq_after / 2;
            let meta = ShmFrameMeta {
                seq: frame_seq,
                slot: cand.slot,
                width: cand.width,
                height: cand.height,
                payload_len: cand.payload_len,
            };
            on_frame(meta, &self.scratch[..cand.payload_len]);
            self.last_read_seq[cand.slot_idx] = cand.seq_after;
            self.last_delivered_seq.insert(cand.slot, frame_seq);
            delivered += 1;
        }
        Ok(delivered)
    }

    fn slot_offset(&self, slot_idx: usize) -> usize {
        SHM_HEADER_SIZE + slot_idx * self.slot_stride
    }
}

impl Drop for ShmVideoRing {
    fn drop(&mut self) {
        // Unmap before removing the backing file so Windows does not fail with
        // ERROR_USER_MAPPED_FILE.
        drop(self.mmap.take());
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn aligned_slot_stride(slot_capacity: usize) -> Result<usize, IpcError> {
    let align = std::mem::align_of::<AtomicU64>();
    let raw = SHM_SLOT_HEADER_SIZE
        .checked_add(slot_capacity)
        .ok_or_else(|| IpcError::CorruptHeader("slot stride overflow".to_string()))?;
    let rem = raw % align;
    if rem == 0 {
        Ok(raw)
    } else {
        raw.checked_add(align - rem)
            .ok_or_else(|| IpcError::CorruptHeader("slot stride alignment overflow".to_string()))
    }
}

fn checked_ring_size(slot_count: u32, slot_stride: usize) -> Result<usize, IpcError> {
    let all_slots = slot_stride
        .checked_mul(slot_count as usize)
        .ok_or_else(|| IpcError::CorruptHeader("total slot bytes overflow".to_string()))?;
    SHM_HEADER_SIZE
        .checked_add(all_slots)
        .ok_or_else(|| IpcError::CorruptHeader("total ring size overflow".to_string()))
}

fn map_file_mut(file: &File) -> Result<MmapMut, IpcError> {
    // SAFETY: The backing file is freshly sized and exclusively coordinated by our seqlock
    // protocol between `LiveKitMediaEngine` and `rudis-media-worker`.
    unsafe { MmapOptions::new().map_mut(file) }.map_err(IpcError::Io)
}

/// # Safety
/// `base.add(offset)` must be 8-byte aligned and valid for 8-byte reads within the mmap.
#[inline]
unsafe fn atomic_u64_load(base: *const u8, offset: usize, ordering: Ordering) -> u64 {
    // SAFETY: Caller guarantees `base.add(offset)` is in-bounds and aligned to `AtomicU64`.
    let ptr = unsafe { base.add(offset).cast::<AtomicU64>() };
    // SAFETY: `AtomicU64` permits concurrent atomic loads without aliasing UB.
    u64::from_le(unsafe { (*ptr).load(ordering) })
}

/// # Safety
/// `base.add(offset)` must be 8-byte aligned and valid for 8-byte writes within the mmap.
#[inline]
unsafe fn atomic_u64_store(base: *mut u8, offset: usize, val: u64, ordering: Ordering) {
    // SAFETY: Caller guarantees `base.add(offset)` is in-bounds and aligned to `AtomicU64`.
    let ptr = unsafe { base.add(offset).cast::<AtomicU64>() };
    // SAFETY: `AtomicU64` permits concurrent atomic stores without aliasing UB.
    unsafe { (*ptr).store(val.to_le(), ordering) };
}

/// # Safety
/// `base.add(offset)` must be 4-byte aligned and valid for 4-byte reads within the mmap.
#[inline]
unsafe fn atomic_u32_load(base: *const u8, offset: usize, ordering: Ordering) -> u32 {
    // SAFETY: Caller guarantees `base.add(offset)` is in-bounds and aligned to `AtomicU32`.
    let ptr = unsafe { base.add(offset).cast::<AtomicU32>() };
    // SAFETY: `AtomicU32` permits concurrent atomic loads without aliasing UB.
    u32::from_le(unsafe { (*ptr).load(ordering) })
}

/// # Safety
/// `base.add(offset)` must be 4-byte aligned and valid for 4-byte writes within the mmap.
#[inline]
unsafe fn atomic_u32_store(base: *mut u8, offset: usize, val: u32, ordering: Ordering) {
    // SAFETY: Caller guarantees `base.add(offset)` is in-bounds and aligned to `AtomicU32`.
    let ptr = unsafe { base.add(offset).cast::<AtomicU32>() };
    // SAFETY: `AtomicU32` permits concurrent atomic stores without aliasing UB.
    unsafe { (*ptr).store(val.to_le(), ordering) };
}

/// Copy `src` into `base.add(offset)` exclusively via relaxed `AtomicU64` stores.
///
/// When `src.len()` is not a multiple of 8, the trailing word is zero-padded so the writer never
/// mixes `AtomicU64` and `AtomicU32` accesses on the same address.
///
/// # Safety
/// `base.add(offset)` must be 8-byte aligned and valid for `src.len()` rounded up to a multiple
/// of 8 bytes of writes.
#[inline]
unsafe fn atomic_write_bytes_u64(base: *mut u8, offset: usize, src: &[u8]) {
    debug_assert!(offset.is_multiple_of(std::mem::align_of::<AtomicU64>()));
    let (chunks, rem) = src.as_chunks::<8>();
    for (i, chunk) in chunks.iter().enumerate() {
        let word = u64::from_ne_bytes(*chunk);
        // SAFETY: Caller guarantees `base.add(offset + i * 8)` is in-bounds and 8-byte aligned.
        let ptr = unsafe { base.add(offset + i * 8).cast::<AtomicU64>() };
        // SAFETY: `AtomicU64` permits concurrent atomic stores without data-race UB.
        unsafe { (*ptr).store(word, Ordering::Relaxed) };
    }
    if !rem.is_empty() {
        let mut tail = [0_u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        let word = u64::from_ne_bytes(tail);
        // SAFETY: Caller guarantees the padded final 8-byte word is in-bounds and 8-byte aligned.
        let ptr = unsafe { base.add(offset + chunks.len() * 8).cast::<AtomicU64>() };
        // SAFETY: `AtomicU64` permits concurrent atomic stores without data-race UB.
        unsafe { (*ptr).store(word, Ordering::Relaxed) };
    }
}

/// Copy `dst.len()` bytes from `base.add(offset)` into `dst` exclusively via relaxed `AtomicU64`
/// loads, truncating any trailing zero-padded bytes when `dst.len()` is not a multiple of 8.
///
/// # Safety
/// `base.add(offset)` must be 8-byte aligned and valid for `dst.len()` rounded up to a multiple
/// of 8 bytes of reads.
#[inline]
unsafe fn atomic_read_bytes_u64(base: *const u8, offset: usize, dst: &mut [u8]) {
    debug_assert!(offset.is_multiple_of(std::mem::align_of::<AtomicU64>()));
    let (chunks, rem) = dst.as_chunks_mut::<8>();
    for (i, chunk) in chunks.iter_mut().enumerate() {
        // SAFETY: Caller guarantees `base.add(offset + i * 8)` is in-bounds and 8-byte aligned.
        let ptr = unsafe { base.add(offset + i * 8).cast::<AtomicU64>() };
        // SAFETY: `AtomicU64` permits concurrent atomic loads without data-race UB.
        let word = unsafe { (*ptr).load(Ordering::Relaxed) };
        chunk.copy_from_slice(&word.to_ne_bytes());
    }
    if !rem.is_empty() {
        // SAFETY: Caller guarantees the padded final 8-byte word is in-bounds and 8-byte aligned.
        let ptr = unsafe { base.add(offset + chunks.len() * 8).cast::<AtomicU64>() };
        // SAFETY: `AtomicU64` permits concurrent atomic loads without data-race UB.
        let word = unsafe { (*ptr).load(Ordering::Relaxed) };
        let bytes = word.to_ne_bytes();
        rem.copy_from_slice(&bytes[..rem.len()]);
    }
}

/// Copy `src` (length must be a multiple of 4) into `base.add(offset)` via relaxed `AtomicU32` stores.
///
/// # Safety
/// `base.add(offset)` must be 4-byte aligned and valid for `src.len()` bytes of writes.
#[inline]
unsafe fn atomic_write_bytes_u32(base: *mut u8, offset: usize, src: &[u8]) {
    debug_assert!(src.len().is_multiple_of(4));
    for (i, chunk) in src.as_chunks::<4>().0.iter().enumerate() {
        let word = u32::from_ne_bytes(*chunk);
        // SAFETY: Caller guarantees `base.add(offset + i * 4)` is in-bounds and 4-byte aligned.
        let ptr = unsafe { base.add(offset + i * 4).cast::<AtomicU32>() };
        // SAFETY: `AtomicU32` permits concurrent atomic stores without data-race UB.
        unsafe { (*ptr).store(word, Ordering::Relaxed) };
    }
}

/// Copy `dst.len()` bytes (length must be a multiple of 4) from `base.add(offset)` into `dst`
/// via relaxed `AtomicU32` loads.
///
/// # Safety
/// `base.add(offset)` must be 4-byte aligned and valid for `dst.len()` bytes of reads.
#[inline]
unsafe fn atomic_read_bytes_u32(base: *const u8, offset: usize, dst: &mut [u8]) {
    debug_assert!(dst.len().is_multiple_of(4));
    for (i, chunk) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        // SAFETY: Caller guarantees `base.add(offset + i * 4)` is in-bounds and 4-byte aligned.
        let ptr = unsafe { base.add(offset + i * 4).cast::<AtomicU32>() };
        // SAFETY: `AtomicU32` permits concurrent atomic loads without data-race UB.
        let word = unsafe { (*ptr).load(Ordering::Relaxed) };
        chunk.copy_from_slice(&word.to_ne_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_core::traits::ScreenSourceKind;

    fn temp_shm_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rudis-t6-{tag}-{}.shm", Uuid::new_v4()))
    }

    #[test]
    fn shm_ring_12_slots_1080p_four_slot_kinds() {
        assert_eq!(DEFAULT_SHM_SLOT_COUNT, 12);
        assert_eq!(DEFAULT_SHM_SLOT_CAPACITY, 1920 * 1080 * 4);
        assert_eq!(SLOT_KIND_LOCAL_SCREEN, 2);
        assert_eq!(SLOT_KIND_REMOTE_SCREEN, 3);

        let path = temp_shm_path("12x1080p");
        let mut reader = ShmVideoRing::create(
            path.clone(),
            DEFAULT_SHM_SLOT_COUNT,
            DEFAULT_SHM_SLOT_CAPACITY,
        )
        .expect("create 12x1080p shm ring");
        let mut writer = ShmVideoRing::open(&path).expect("open 12x1080p shm ring");

        let peer_cam = Uuid::new_v4();
        let peer_screen = Uuid::new_v4();
        let full_1080p = vec![0xA5_u8; 1920 * 1080 * 4];
        let small = vec![0x3C_u8; 4 * 4 * 4];

        writer
            .write_frame(VideoSlot::LocalPreview, 4, 4, &small)
            .expect("write LocalPreview");
        writer
            .write_frame(VideoSlot::Remote(peer_cam), 4, 4, &small)
            .expect("write Remote");
        writer
            .write_frame(VideoSlot::LocalScreen, 4, 4, &small)
            .expect("write LocalScreen");
        writer
            .write_frame(
                VideoSlot::RemoteScreen(peer_screen),
                1920,
                1080,
                &full_1080p,
            )
            .expect("write 1080p RemoteScreen");

        let mut received = Vec::new();
        let count = reader
            .read_new_frames(|meta, payload| {
                received.push((meta.slot, meta.seq, meta.width, meta.height, payload.len()));
            })
            .expect("read all four slot kinds");
        assert_eq!(count, 4);
        assert_eq!(
            received,
            vec![
                (VideoSlot::LocalPreview, 1, 4, 4, 64),
                (VideoSlot::Remote(peer_cam), 2, 4, 4, 64),
                (VideoSlot::LocalScreen, 3, 4, 4, 64),
                (
                    VideoSlot::RemoteScreen(peer_screen),
                    4,
                    1920,
                    1080,
                    1920 * 1080 * 4
                ),
            ]
        );

        // Negative: payload exceeding slot capacity is rejected.
        let oversized = vec![0_u8; 1922 * 1080 * 4];
        let err = writer
            .write_frame(VideoSlot::LocalScreen, 1922, 1080, &oversized)
            .expect_err("oversized frame must fail");
        assert!(matches!(
            err,
            IpcError::FrameTooLarge {
                actual,
                capacity
            } if actual == 1922 * 1080 * 4 && capacity == DEFAULT_SHM_SLOT_CAPACITY
        ));

        // Negative: invalid slot_kind in SHM header is isolated and skipped without failing read.
        let bad_slot_base = writer.slot_offset(4);
        unsafe {
            let ptr = writer.mmap.as_mut().expect("writer mmap").as_mut_ptr();
            atomic_u64_store(ptr, bad_slot_base, 99, Ordering::Release);
            atomic_u32_store(ptr, bad_slot_base + 8, 99, Ordering::Relaxed);
            atomic_u32_store(ptr, bad_slot_base + 12, 2, Ordering::Relaxed);
            atomic_u32_store(ptr, bad_slot_base + 16, 2, Ordering::Relaxed);
            atomic_u32_store(ptr, bad_slot_base + 20, 16, Ordering::Relaxed);
            atomic_u64_store(ptr, bad_slot_base + 40, 100, Ordering::Release);
        }
        let skipped_count = reader
            .read_new_frames(|_, _| {})
            .expect("unknown slot_kind must be isolated");
        assert_eq!(skipped_count, 0);
    }

    #[test]
    fn shm_ring_isolates_corrupt_slot_and_delivers_later_slots() {
        let path = temp_shm_path("corrupt-slot-isolation");
        let mut reader = ShmVideoRing::create(path.clone(), 4, 64).expect("create ring");
        let mut writer = ShmVideoRing::open(&path).expect("open ring");
        let make_frame = |fill: u8| vec![fill; 2 * 2 * 4];

        // Case 1: odd seq_after in slot 0 must not block valid slot 1.
        writer
            .write_frame(VideoSlot::LocalPreview, 2, 2, &make_frame(0x11))
            .expect("write slot 0");
        writer
            .write_frame(VideoSlot::LocalScreen, 2, 2, &make_frame(0x22))
            .expect("write slot 1");
        let slot0_base = writer.slot_offset(0);
        // SAFETY: `slot0_base + 40` is 8-byte aligned and in-bounds for slot 0.
        unsafe {
            let ptr = writer.mmap.as_mut().expect("writer mmap").as_mut_ptr();
            atomic_u64_store(ptr, slot0_base + 40, 3, Ordering::Release);
        }

        let mut delivered = Vec::new();
        let n = reader
            .read_new_frames(|meta, payload| {
                delivered.push((meta.slot, meta.seq, payload[0]));
            })
            .expect("odd seq_after must not fail read_new_frames");
        assert_eq!(n, 1);
        assert_eq!(delivered, vec![(VideoSlot::LocalScreen, 2, 0x22)]);

        // Case 2: unknown kind in slot 2 and mismatched payload_len in slot 3 are skipped,
        // while a subsequent valid write in slot 0 is delivered.
        writer
            .write_frame(VideoSlot::LocalPreview, 2, 2, &make_frame(0x33))
            .expect("write slot 2");
        writer
            .write_frame(VideoSlot::LocalPreview, 2, 2, &make_frame(0x44))
            .expect("write slot 3");
        writer
            .write_frame(VideoSlot::LocalScreen, 2, 2, &make_frame(0x55))
            .expect("write slot 0 wrap");
        let slot2_base = writer.slot_offset(2);
        let slot3_base = writer.slot_offset(3);
        // SAFETY: slot header offsets are 4-byte aligned and in-bounds for slots 2 and 3.
        unsafe {
            let ptr = writer.mmap.as_mut().expect("writer mmap").as_mut_ptr();
            atomic_u32_store(ptr, slot2_base + 8, 999, Ordering::Relaxed);
            atomic_u32_store(ptr, slot3_base + 20, 4, Ordering::Relaxed);
        }

        delivered.clear();
        let n2 = reader
            .read_new_frames(|meta, payload| {
                delivered.push((meta.slot, meta.seq, payload[0]));
            })
            .expect("corrupt kind and payload_len must not fail read_new_frames");
        assert_eq!(n2, 1);
        assert_eq!(delivered, vec![(VideoSlot::LocalScreen, 5, 0x55)]);
    }

    #[test]
    fn shm_ring_two_pass_prevents_seq_inversion_and_skips_stale() {
        let path = temp_shm_path("two-pass");
        let mut reader = ShmVideoRing::create(path.clone(), 4, 64).expect("create ring");
        let mut writer = ShmVideoRing::open(&path).expect("open ring");

        let peer = Uuid::new_v4();
        let make_frame = |fill: u8| vec![fill; 2 * 2 * 4];

        // Fill slots 0..4 and wrap slot 0 with a newer LocalPreview frame:
        // slot 0: LocalPreview seq 1 -> overwritten by LocalPreview seq 5 (fill 0x55)
        // slot 1: Remote(peer) seq 2 (fill 0x22)
        // slot 2: LocalScreen  seq 3 (fill 0x33)
        // slot 3: LocalPreview seq 4 (fill 0x44, stale compared to slot 0 seq 5)
        writer
            .write_frame(VideoSlot::LocalPreview, 2, 2, &make_frame(0x11))
            .expect("seq 1");
        writer
            .write_frame(VideoSlot::Remote(peer), 2, 2, &make_frame(0x22))
            .expect("seq 2");
        writer
            .write_frame(VideoSlot::LocalScreen, 2, 2, &make_frame(0x33))
            .expect("seq 3");
        writer
            .write_frame(VideoSlot::LocalPreview, 2, 2, &make_frame(0x44))
            .expect("seq 4");
        writer
            .write_frame(VideoSlot::LocalPreview, 2, 2, &make_frame(0x55))
            .expect("seq 5");

        let mut delivered = Vec::new();
        let n = reader
            .read_new_frames(|meta, payload| {
                delivered.push((meta.slot, meta.seq, payload[0]));
            })
            .expect("read_new_frames");

        // Stale LocalPreview seq 4 is skipped; winners are delivered in ascending seq order
        // (2, 3, 5) even though seq 5 sits in slot index 0 before slots 1 and 2.
        assert_eq!(n, 3);
        assert_eq!(
            delivered,
            vec![
                (VideoSlot::Remote(peer), 2, 0x22),
                (VideoSlot::LocalScreen, 3, 0x33),
                (VideoSlot::LocalPreview, 5, 0x55),
            ]
        );

        // Second read must see 0 new frames because stale slot 3 was marked seen in Pass 1.
        let n2 = reader.read_new_frames(|_, _| {}).expect("second read");
        assert_eq!(n2, 0);
    }

    #[test]
    fn shm_ring_never_delivers_older_seq_for_video_slot_after_wraparound() {
        let path = temp_shm_path("wraparound-seq-monotonic");
        let mut reader = ShmVideoRing::create(path.clone(), 12, 64).expect("create ring");
        let mut writer = ShmVideoRing::open(&path).expect("open ring");
        let make_frame = |fill: u8| vec![fill; 2 * 2 * 4];

        // Advance through a full 12-slot cycle (seq 1..=12) and drain.
        for i in 1_u8..=12 {
            writer
                .write_frame(VideoSlot::LocalPreview, 2, 2, &make_frame(i))
                .expect("fill cycle");
        }
        let _ = reader.read_new_frames(|_, _| {}).expect("drain cycle");

        // After wraparound, seq=13 lands in slot 0 and seq=14 (same VideoSlot) in slot 1.
        let seq13 = writer
            .write_frame(VideoSlot::LocalScreen, 2, 2, &make_frame(0x13))
            .expect("seq 13");
        let seq14 = writer
            .write_frame(VideoSlot::LocalScreen, 2, 2, &make_frame(0x14))
            .expect("seq 14");
        assert_eq!((seq13, seq14), (13, 14));

        // Simulate a concurrent-write race where slot 0 (seq=13) appears torn during the
        // first read pass so only slot 1 (seq=14) is delivered while slot 0's last_read_seq
        // remains behind.
        let slot0_base = reader.slot_offset(0);
        // SAFETY: `slot0_base` is 8-byte aligned and in-bounds for slot 0.
        unsafe {
            atomic_u64_store(
                reader.mmap.as_mut().expect("reader mmap").as_mut_ptr(),
                slot0_base + 40,
                24,
                Ordering::Release,
            );
        }

        let mut delivered = Vec::new();
        let n1 = reader
            .read_new_frames(|meta, payload| {
                delivered.push((meta.slot, meta.seq, payload[0]));
            })
            .expect("first read");
        assert_eq!(n1, 1);
        assert_eq!(delivered, vec![(VideoSlot::LocalScreen, 14, 0x14)]);

        // Now slot 0 finishes committing seq=13 (seq_after=26). On the next read it must
        // be discarded because seq 13 <= last_delivered_seq[LocalScreen] (14).
        // SAFETY: `slot0_base` is 8-byte aligned and in-bounds for slot 0.
        unsafe {
            atomic_u64_store(
                reader.mmap.as_mut().expect("reader mmap").as_mut_ptr(),
                slot0_base + 40,
                26,
                Ordering::Release,
            );
        }

        let mut stale_delivered = Vec::new();
        let n2 = reader
            .read_new_frames(|meta, payload| {
                stale_delivered.push((meta.slot, meta.seq, payload[0]));
            })
            .expect("second read");
        assert_eq!(n2, 0);
        assert!(stale_delivered.is_empty());

        // Subsequent newer frame (seq=15) for the same VideoSlot is still delivered normally.
        writer
            .write_frame(VideoSlot::LocalScreen, 2, 2, &make_frame(0x15))
            .expect("seq 15");
        let mut next_delivered = Vec::new();
        let n3 = reader
            .read_new_frames(|meta, payload| {
                next_delivered.push((meta.slot, meta.seq, payload[0]));
            })
            .expect("third read");
        assert_eq!(n3, 1);
        assert_eq!(next_delivered, vec![(VideoSlot::LocalScreen, 15, 0x15)]);
    }

    #[test]
    fn shm_ring_atomic_u64_handles_non_multiple_of_8_payload() {
        let path = temp_shm_path("u64-unaligned");
        // Capacity 20 is not a multiple of 8; slot_stride must align up to 8 bytes.
        let mut reader = ShmVideoRing::create(path.clone(), 4, 20).expect("create ring");
        let mut writer = ShmVideoRing::open(&path).expect("open ring");

        // 1x1 (4 bytes), 3x1 (12 bytes), 5x1 (20 bytes) — all non-multiples of 8.
        let p4 = vec![1_u8, 2, 3, 4];
        let p12 = (10_u8..22).collect::<Vec<_>>();
        let p20 = (30_u8..50).collect::<Vec<_>>();
        let peer1 = Uuid::new_v4();
        let peer2 = Uuid::new_v4();

        writer
            .write_frame(VideoSlot::LocalPreview, 1, 1, &p4)
            .expect("write 4B");
        writer
            .write_frame(VideoSlot::Remote(peer1), 3, 1, &p12)
            .expect("write 12B");
        writer
            .write_frame(VideoSlot::RemoteScreen(peer2), 5, 1, &p20)
            .expect("write 20B");

        let mut got = Vec::new();
        let n = reader
            .read_new_frames(|meta, payload| {
                got.push((meta.slot, meta.payload_len, payload.to_vec()));
            })
            .expect("read unaligned payloads");
        assert_eq!(n, 3);
        assert_eq!(got[0], (VideoSlot::LocalPreview, 4, p4));
        assert_eq!(got[1], (VideoSlot::Remote(peer1), 12, p12));
        assert_eq!(got[2], (VideoSlot::RemoteScreen(peer2), 20, p20));

        // Verify trailing 4 padding bytes of slot 0 (4-byte payload) were zero-padded.
        let tail_word = unsafe {
            atomic_u64_load(
                reader.mmap.as_ref().expect("reader mmap").as_ptr(),
                reader.slot_offset(0) + SHM_SLOT_HEADER_SIZE,
                Ordering::Acquire,
            )
        };
        assert_eq!(&tail_word.to_ne_bytes()[4..8], &[0, 0, 0, 0]);
    }

    #[test]
    fn ipc_screen_commands_and_events_serde_roundtrip() {
        let peer_id = Uuid::new_v4();
        let commands = vec![
            WorkerCommand::ListScreenSources,
            WorkerCommand::StartScreenShare {
                config: ScreenShareConfig {
                    source_id: SYNTHETIC_SCREEN_ID.to_string(),
                    source_kind: ScreenSourceKind::Monitor,
                    resolution: ScreenResolution::P1080,
                    fps: ScreenFrameRate::Fps60,
                    content_type: ScreenContentType::Smoothness,
                    audio_mode: ScreenAudioMode::Application {
                        pid: Some(4242),
                        stream_id: Some("sink-1".to_string()),
                        label: Some("Game".to_string()),
                    },
                },
            },
            WorkerCommand::UpdateScreenShare {
                resolution: ScreenResolution::P720,
                fps: ScreenFrameRate::Fps30,
                content_type: ScreenContentType::Clarity,
                audio_mode: ScreenAudioMode::System,
            },
            WorkerCommand::StopScreenShare,
            WorkerCommand::SetScreenShareVolume {
                user_id: peer_id,
                gain: 1.5,
            },
            WorkerCommand::SetAiNoiseSuppression { enabled: false },
            WorkerCommand::SetAiNoiseSuppression { enabled: true },
            WorkerCommand::SetHwH264Disabled { disabled: true },
            WorkerCommand::SetHwH264Disabled { disabled: false },
            WorkerCommand::ForcePttRelease,
        ];
        for cmd in &commands {
            let encoded = encode_json_line(cmd).expect("encode command");
            let decoded: WorkerCommand = decode_json_line(&encoded).expect("decode command");
            assert_eq!(&decoded, cmd);
        }

        let events = vec![
            WorkerEvent::ScreenSourcesUpdated {
                video: vec![ScreenSourceInfo {
                    id: SYNTHETIC_SCREEN_ID.to_string(),
                    kind: ScreenSourceKind::Monitor,
                    title: "Primary".to_string(),
                    app_name: None,
                    pid: None,
                    width: 1920,
                    height: 1080,
                    is_primary: true,
                }],
                audio: vec![AudioAppSourceInfo {
                    id: SYNTHETIC_SCREEN_AUDIO_ID.to_string(),
                    pid: Some(4242),
                    stream_id: Some("stream-1".to_string()),
                    label: "Game".to_string(),
                }],
            },
            WorkerEvent::ScreenShareStarted {
                width: 1920,
                height: 1080,
                fps: 60,
                audio_active: true,
            },
            WorkerEvent::ScreenShareUpdated {
                width: 1280,
                height: 720,
                fps: 30,
                audio_active: false,
            },
            WorkerEvent::ScreenShareStopped {
                reason: Some("window closed".to_string()),
            },
            WorkerEvent::ScreenAudioUnavailable {
                reason: "isolation failed".to_string(),
            },
            WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_id,
                active: true,
                width: 1920,
                height: 1080,
                fps: 60,
            },
            WorkerEvent::RemoteScreenAudioChanged {
                user_id: peer_id,
                active: true,
            },
            WorkerEvent::ConnectionQualityChanged {
                rtt_ms: 25,
                jitter_ms: 3,
                loss_pct: 0.2,
                transport: "Good".to_string(),
                screen_codec: Some("H264".to_string()),
                screen_hw_encoder: Some(true),
                screen_bitrate_kbps: Some(4500),
                available_incoming_bitrate_kbps: Some(120),
            },
        ];

        for ev in &events {
            let encoded = encode_json_line(ev).expect("encode event");
            let decoded: WorkerEvent = decode_json_line(&encoded).expect("decode event");
            assert_eq!(&decoded, ev);
            assert!(
                decoded.into_media_event().is_some(),
                "expected MediaEvent mapping for {ev:?}"
            );
        }

        // Legacy ConnectionQualityChanged without screen_* fields still deserializes cleanly.
        let legacy_json = r#"{"event":"connection_quality_changed","rtt_ms":12,"loss_pct":0.0,"transport":"Good"}"#;
        let legacy: WorkerEvent = decode_json_line(legacy_json).expect("decode legacy quality");
        assert_eq!(
            legacy.into_media_event(),
            Some(MediaEvent::ConnectionQualityChanged {
                rtt_ms: 12,
                jitter_ms: 0,
                loss_pct: 0.0,
                transport: "Good".to_string(),
                screen_codec: None,
                screen_hw_encoder: None,
                screen_bitrate_kbps: None,
                available_incoming_bitrate_kbps: None,
            })
        );

        // Negative: malformed / unknown JSON lines are rejected.
        assert!(matches!(
            decode_json_line::<WorkerCommand>("{not valid json"),
            Err(IpcError::Json(_))
        ));
        assert!(matches!(
            decode_json_line::<WorkerCommand>(r#"{"cmd":"nonexistent_command"}"#),
            Err(IpcError::Json(_))
        ));
        assert!(matches!(
            decode_json_line::<WorkerEvent>(r#"{"event":"nonexistent_event"}"#),
            Err(IpcError::Json(_))
        ));
    }

    #[test]
    fn shm_ring_drop_unmaps_and_removes_file() {
        let path = temp_shm_path("drop-unmaps-removes");
        let owner = ShmVideoRing::create(path.clone(), 4, 64).expect("create ring");
        assert!(path.exists(), "shm file must exist after create");

        let reader = ShmVideoRing::open(&path).expect("open ring");
        drop(reader);
        assert!(
            path.exists(),
            "dropping non-owning reader must keep shm file"
        );

        drop(owner);
        assert!(
            !path.exists(),
            "dropping owning ring must unmap and remove shm file"
        );
    }

    #[test]
    fn ipc_set_hw_h264_disabled_roundtrip() {
        for disabled in [true, false] {
            let cmd = WorkerCommand::SetHwH264Disabled { disabled };
            let encoded = encode_json_line(&cmd).expect("encode SetHwH264Disabled");
            assert!(
                encoded.contains(r#""cmd":"set_hw_h264_disabled""#),
                "unexpected json tag: {encoded}"
            );
            let decoded: WorkerCommand =
                decode_json_line(&encoded).expect("decode SetHwH264Disabled");
            assert_eq!(decoded, cmd);
        }
    }
}
