//! Control IPC (JSON-lines over stdio) and shared-memory video ring buffer (`memmap2`)
//! between `LiveKitMediaEngine` and `rudis-media-worker`.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, fence};

use memmap2::{MmapMut, MmapOptions};
use rudis_core::traits::{DeviceId, MediaEvent, VideoSlot, VoiceMode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::video::{MAX_VIDEO_HEIGHT, MAX_VIDEO_WIDTH, checked_rgba_len};

/// Maximum length of a single control IPC JSON line (64 KiB).
pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;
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
    ConnectionQualityChanged {
        rtt_ms: u32,
        loss_pct: f32,
        transport: String,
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
            Self::ConnectionQualityChanged {
                rtt_ms,
                loss_pct,
                transport,
            } => Some(MediaEvent::ConnectionQualityChanged {
                rtt_ms,
                loss_pct,
                transport,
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
    mmap: MmapMut,
    slot_count: u32,
    slot_capacity: usize,
    next_seq: u64,
    last_read_seq: Vec<u64>,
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
        let total_size = checked_ring_size(slot_count, slot_capacity)?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.set_len(total_size as u64)?;

        let mut mmap = map_file_mut(&file)?;
        mmap[0..4].copy_from_slice(&SHM_MAGIC);
        write_u32(&mut mmap, 4, SHM_VERSION);
        write_u32(&mut mmap, 8, slot_count);
        write_u32(&mut mmap, 12, slot_capacity as u32);
        write_u64(&mut mmap, 16, 0);
        fence(Ordering::Release);

        Ok(Self {
            path,
            remove_on_drop: true,
            mmap,
            slot_count,
            slot_capacity,
            next_seq: 0,
            last_read_seq: vec![0; slot_count as usize],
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
        fence(Ordering::Acquire);
        if mmap[0..4] != SHM_MAGIC {
            return Err(IpcError::CorruptHeader("invalid magic bytes".to_string()));
        }
        let version = read_u32(&mmap, 4);
        if version != SHM_VERSION {
            return Err(IpcError::CorruptHeader(format!(
                "unsupported shm version {version}"
            )));
        }
        let slot_count = read_u32(&mmap, 8);
        let slot_capacity = read_u32(&mmap, 12) as usize;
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
        let expected_size = checked_ring_size(slot_count, slot_capacity)?;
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
            next_seq: 0,
            last_read_seq: vec![0; slot_count as usize],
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
        write_u64(&mut self.mmap, base, seq_before);
        fence(Ordering::Release);

        let (kind, uuid_bytes) = match slot {
            VideoSlot::LocalPreview => (SLOT_KIND_LOCAL, [0_u8; 16]),
            VideoSlot::Remote(id) => (SLOT_KIND_REMOTE, *id.as_bytes()),
        };
        write_u32(&mut self.mmap, base + 8, kind);
        write_u32(&mut self.mmap, base + 12, width);
        write_u32(&mut self.mmap, base + 16, height);
        write_u32(&mut self.mmap, base + 20, expected_len as u32);
        self.mmap[base + 24..base + 40].copy_from_slice(&uuid_bytes);

        let payload_start = base + SHM_SLOT_HEADER_SIZE;
        self.mmap[payload_start..payload_start + expected_len]
            .copy_from_slice(&premul_rgba[..expected_len]);

        fence(Ordering::Release);
        write_u64(&mut self.mmap, base + 40, seq_after);
        write_u64(&mut self.mmap, 16, self.next_seq);
        fence(Ordering::Release);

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
        fence(Ordering::Acquire);
        if self.mmap[0..4] != SHM_MAGIC || read_u32(&self.mmap, 4) != SHM_VERSION {
            return Err(IpcError::CorruptHeader(
                "shm header corrupted during read".to_string(),
            ));
        }

        let mut delivered = 0usize;
        for slot_idx in 0..(self.slot_count as usize) {
            let base = self.slot_offset(slot_idx);
            let seq_after = read_u64(&self.mmap, base + 40);
            if seq_after == 0 || seq_after <= self.last_read_seq[slot_idx] {
                continue;
            }
            if !seq_after.is_multiple_of(2) {
                return Err(IpcError::CorruptFrame(format!(
                    "slot {slot_idx} has odd seq_after {seq_after}"
                )));
            }
            fence(Ordering::Acquire);

            let seq_before = read_u64(&self.mmap, base);
            if seq_before.saturating_add(1) != seq_after {
                // Writer is currently updating this slot; skip torn frame and retry next poll.
                continue;
            }

            let kind = read_u32(&self.mmap, base + 8);
            let width = read_u32(&self.mmap, base + 12);
            let height = read_u32(&self.mmap, base + 16);
            let payload_len = read_u32(&self.mmap, base + 20) as usize;

            let slot = match kind {
                SLOT_KIND_LOCAL => VideoSlot::LocalPreview,
                SLOT_KIND_REMOTE => {
                    let mut bytes = [0_u8; 16];
                    bytes.copy_from_slice(&self.mmap[base + 24..base + 40]);
                    VideoSlot::Remote(Uuid::from_bytes(bytes))
                }
                other => {
                    return Err(IpcError::CorruptFrame(format!(
                        "unknown video slot kind {other}"
                    )));
                }
            };

            let Some(expected_len) = checked_rgba_len(width, height) else {
                return Err(IpcError::CorruptFrame(format!(
                    "invalid frame dimensions {width}x{height}"
                )));
            };
            if payload_len != expected_len {
                return Err(IpcError::CorruptFrame(format!(
                    "payload_len {payload_len} mismatches {width}x{height}x4 ({expected_len})"
                )));
            }
            if payload_len > self.slot_capacity {
                return Err(IpcError::FrameTooLarge {
                    actual: payload_len,
                    capacity: self.slot_capacity,
                });
            }

            let payload_start = base + SHM_SLOT_HEADER_SIZE;
            let payload = &self.mmap[payload_start..payload_start + payload_len];

            // Verify writer did not start overwriting this slot while we read metadata/payload.
            fence(Ordering::Acquire);
            let seq_before_verify = read_u64(&self.mmap, base);
            let seq_after_verify = read_u64(&self.mmap, base + 40);
            if seq_before_verify != seq_before || seq_after_verify != seq_after {
                continue;
            }

            let meta = ShmFrameMeta {
                seq: seq_after / 2,
                slot,
                width,
                height,
                payload_len,
            };
            on_frame(meta, payload);
            self.last_read_seq[slot_idx] = seq_after;
            delivered += 1;
        }
        Ok(delivered)
    }

    fn slot_offset(&self, slot_idx: usize) -> usize {
        SHM_HEADER_SIZE + slot_idx * (SHM_SLOT_HEADER_SIZE + self.slot_capacity)
    }
}

impl Drop for ShmVideoRing {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn checked_ring_size(slot_count: u32, slot_capacity: usize) -> Result<usize, IpcError> {
    let slot_stride = SHM_SLOT_HEADER_SIZE
        .checked_add(slot_capacity)
        .ok_or_else(|| IpcError::CorruptHeader("slot stride overflow".to_string()))?;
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

#[inline]
fn read_u32(buf: &[u8], offset: usize) -> u32 {
    let mut bytes = [0_u8; 4];
    bytes.copy_from_slice(&buf[offset..offset + 4]);
    u32::from_le_bytes(bytes)
}

#[inline]
fn write_u32(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

#[inline]
fn read_u64(buf: &[u8], offset: usize) -> u64 {
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&buf[offset..offset + 8]);
    u64::from_le_bytes(bytes)
}

#[inline]
fn write_u64(buf: &mut [u8], offset: usize, val: u64) {
    buf[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}
