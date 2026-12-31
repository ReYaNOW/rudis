//! Control IPC (JSON-lines over stdio) and shared-memory video ring buffer (`memmap2`)
//! between `LiveKitMediaEngine` and `rudis-media-worker`.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use memmap2::{MmapMut, MmapOptions};
use rudis_core::traits::{CallPipelineTelemetry, DeviceId, MediaEvent, VideoSlot, VoiceMode};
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
/// Magic header for Rudis shared-memory video ring files.
pub const SHM_MAGIC: [u8; 4] = *b"RDSV";
/// Shared-memory ring layout format version.
pub const SHM_VERSION: u32 = 1;
/// Global header size in bytes.
pub const SHM_HEADER_SIZE: usize = 64;
/// Per-slot metadata header size in bytes.
pub const SHM_SLOT_HEADER_SIZE: usize = 48;
/// Default number of slots in the shared-memory video ring.
pub const DEFAULT_SHM_SLOT_COUNT: u32 = 4;
/// Default per-slot payload capacity (1280x720x4 premultiplied RGBA8).
pub const DEFAULT_SHM_SLOT_CAPACITY: usize = 1280 * 720 * 4;
/// Maximum allowed slot count in an shm header.
pub const MAX_SHM_SLOT_COUNT: u32 = 16;
/// Maximum allowed per-slot payload capacity (4K UHD RGBA8).
pub const MAX_SHM_SLOT_CAPACITY: usize =
    (MAX_VIDEO_WIDTH as usize) * (MAX_VIDEO_HEIGHT as usize) * 4;

const SLOT_KIND_LOCAL: u32 = 0;
const SLOT_KIND_REMOTE: u32 = 1;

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
    SetPeerVolume {
        user_id: Uuid,
        gain: f32,
    },
    SetCameraEnabled {
        enabled: bool,
        device_id: Option<DeviceId>,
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
            } => Some(MediaEvent::ConnectionQualityChanged {
                rtt_ms,
                jitter_ms,
                loss_pct,
                transport,
            }),
            Self::PipelineTelemetry { telemetry } => Some(MediaEvent::PipelineTelemetry(telemetry)),
            Self::AudioInputSwitched { device_id } => {
                Some(MediaEvent::AudioInputSwitched(device_id))
            }
            Self::AudioOutputSwitched { device_id } => {
                Some(MediaEvent::AudioOutputSwitched(device_id))
            }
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
    mmap: MmapMut,
    slot_count: u32,
    slot_capacity: usize,
    slot_stride: usize,
    next_seq: u64,
    last_read_seq: Vec<u64>,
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
            mmap,
            slot_count,
            slot_capacity,
            slot_stride,
            next_seq: 0,
            last_read_seq: vec![0; slot_count as usize],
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
            mmap,
            slot_count,
            slot_capacity,
            slot_stride,
            next_seq: 0,
            last_read_seq: vec![0; slot_count as usize],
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
        let base_ptr = self.mmap.as_mut_ptr();
        let (kind, uuid_bytes) = match slot {
            VideoSlot::LocalPreview => (SLOT_KIND_LOCAL, [0_u8; 16]),
            VideoSlot::Remote(id) => (SLOT_KIND_REMOTE, *id.as_bytes()),
        };
        let payload_start = base + SHM_SLOT_HEADER_SIZE;

        // SAFETY: `base` is 8-byte aligned (`SHM_HEADER_SIZE + slot_idx * slot_stride`),
        // `expected_len <= self.slot_capacity` is a multiple of 4, and the entire slot lies within
        // `self.mmap` (verified in `create`/`open`).
        unsafe {
            atomic_u64_store(base_ptr, base, seq_before, Ordering::Release);
            fence(Ordering::Release);

            atomic_u32_store(base_ptr, base + 8, kind, Ordering::Relaxed);
            atomic_u32_store(base_ptr, base + 12, width, Ordering::Relaxed);
            atomic_u32_store(base_ptr, base + 16, height, Ordering::Relaxed);
            atomic_u32_store(base_ptr, base + 20, expected_len as u32, Ordering::Relaxed);
            atomic_write_bytes_u32(base_ptr, base + 24, &uuid_bytes);
            atomic_write_bytes_u32(base_ptr, payload_start, &premul_rgba[..expected_len]);

            fence(Ordering::Release);
            atomic_u64_store(base_ptr, base + 40, seq_after, Ordering::Release);
            atomic_u64_store(base_ptr, 16, self.next_seq, Ordering::Release);
        }

        Ok(self.next_seq)
    }

    /// Read all unseen committed frames from the ring, validating header and dimensions.
    ///
    /// Invokes `on_frame(meta, payload)` for each valid unseen frame. Returns the number of
    /// frames delivered, or an [`IpcError`] if a slot contains a corrupt header/dimensions.
    pub fn read_new_frames<F>(&mut self, mut on_frame: F) -> Result<usize, IpcError>
    where
        F: FnMut(ShmFrameMeta, &[u8]),
    {
        let base_ptr = self.mmap.as_ptr();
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

        let mut delivered = 0usize;
        for slot_idx in 0..(self.slot_count as usize) {
            let base = self.slot_offset(slot_idx);
            // SAFETY: `base + 40` is 8-byte aligned and in-bounds for `slot_idx < slot_count`.
            let seq_after = unsafe { atomic_u64_load(base_ptr, base + 40, Ordering::Acquire) };
            if seq_after == 0 || seq_after <= self.last_read_seq[slot_idx] {
                continue;
            }
            if !seq_after.is_multiple_of(2) {
                return Err(IpcError::CorruptFrame(format!(
                    "slot {slot_idx} has odd seq_after {seq_after}"
                )));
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
                other => {
                    if seq_changed(base, seq_before, seq_after) {
                        continue;
                    }
                    return Err(IpcError::CorruptFrame(format!(
                        "unknown video slot kind {other}"
                    )));
                }
            };

            let Some(expected_len) = checked_rgba_len(width, height) else {
                if seq_changed(base, seq_before, seq_after) {
                    continue;
                }
                return Err(IpcError::CorruptFrame(format!(
                    "invalid frame dimensions {width}x{height}"
                )));
            };
            if payload_len != expected_len {
                if seq_changed(base, seq_before, seq_after) {
                    continue;
                }
                return Err(IpcError::CorruptFrame(format!(
                    "payload_len {payload_len} mismatches {width}x{height}x4 ({expected_len})"
                )));
            }
            if payload_len > self.slot_capacity {
                if seq_changed(base, seq_before, seq_after) {
                    continue;
                }
                return Err(IpcError::FrameTooLarge {
                    actual: payload_len,
                    capacity: self.slot_capacity,
                });
            }

            if self.scratch.len() < payload_len {
                self.scratch.resize(payload_len, 0);
            }
            let payload_start = base + SHM_SLOT_HEADER_SIZE;
            // SAFETY: `payload_start` is 8-byte (hence 4-byte) aligned, `payload_len == expected_len`
            // is a multiple of 4, and `payload_len <= self.slot_capacity` keeps the read in-bounds.
            unsafe {
                atomic_read_bytes_u32(base_ptr, payload_start, &mut self.scratch[..payload_len]);
            }

            // Verify writer did not overwrite this slot while we copied header and payload.
            if seq_changed(base, seq_before, seq_after) {
                continue;
            }

            let meta = ShmFrameMeta {
                seq: seq_after / 2,
                slot,
                width,
                height,
                payload_len,
            };
            on_frame(meta, &self.scratch[..payload_len]);
            self.last_read_seq[slot_idx] = seq_after;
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
