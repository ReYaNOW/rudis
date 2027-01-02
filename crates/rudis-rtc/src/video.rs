//! Camera enumeration/capture via `nokhwa`, I420 ↔ premultiplied RGBA8 conversion,
//! drop-oldest 2-frame queue, and zero-allocation double buffer for UI frame polling.

use std::collections::VecDeque;
#[cfg(feature = "local-media")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(feature = "local-media")]
use std::thread::{self, JoinHandle};
#[cfg(feature = "local-media")]
use std::time::Duration;

#[cfg(feature = "local-media")]
use nokhwa::Camera;
#[cfg(feature = "local-media")]
use nokhwa::pixel_format::RgbFormat;
#[cfg(feature = "local-media")]
use nokhwa::utils::{
    ApiBackend, CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType,
    Resolution,
};
#[cfg(feature = "local-media")]
use rudis_core::traits::DeviceId;
use rudis_core::traits::{FrameSink, MediaDevice, MediaEngineError, UiVideoFrame, VideoSlot};

/// Default camera capture width (720p).
pub const DEFAULT_CAPTURE_WIDTH: u32 = 1280;
/// Default camera capture height (720p).
pub const DEFAULT_CAPTURE_HEIGHT: u32 = 720;
/// Default camera capture framerate.
pub const DEFAULT_CAPTURE_FPS: u32 = 30;
/// Maximum accepted video frame width (4K UHD).
pub const MAX_VIDEO_WIDTH: u32 = 3840;
/// Maximum accepted video frame height (4K UHD).
pub const MAX_VIDEO_HEIGHT: u32 = 2160;
/// Bounded drop-oldest queue capacity for incoming video frames.
pub const MAX_FRAME_QUEUE_DEPTH: usize = 2;

/// Enumerate available cameras via `nokhwa` without initializing WebRTC or spawning a worker.
pub fn list_cameras() -> Result<Vec<MediaDevice>, MediaEngineError> {
    #[cfg(feature = "local-media")]
    {
        let Ok(cameras) = nokhwa::query(ApiBackend::Auto) else {
            return Ok(Vec::new());
        };
        let mut devices = Vec::with_capacity(cameras.len());
        for (idx, info) in cameras.into_iter().enumerate() {
            let id = match info.index() {
                CameraIndex::Index(n) => n.to_string(),
                CameraIndex::String(s) => s.clone(),
            };
            devices.push(MediaDevice {
                id,
                name: info.human_name(),
                is_default: idx == 0,
            });
        }
        Ok(devices)
    }
    #[cfg(not(feature = "local-media"))]
    {
        Ok(Vec::new())
    }
}

/// Parse an optional `DeviceId` into a `nokhwa::utils::CameraIndex`.
#[cfg(feature = "local-media")]
#[must_use]
pub fn parse_camera_index(device_id: Option<&str>) -> CameraIndex {
    match device_id {
        Some(id) => match id.parse::<u32>() {
            Ok(num) => CameraIndex::Index(num),
            Err(_) => CameraIndex::String(id.to_string()),
        },
        None => CameraIndex::Index(0),
    }
}

/// Open a `nokhwa::Camera` preferring 1280x720@30, falling back to closest/highest format.
#[cfg(feature = "local-media")]
pub fn open_camera_720p(device_id: Option<&str>) -> Result<Camera, MediaEngineError> {
    let index = parse_camera_index(device_id);
    let target = CameraFormat::new(
        Resolution::new(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT),
        FrameFormat::MJPEG,
        DEFAULT_CAPTURE_FPS,
    );
    let requested = RequestedFormat::new::<RgbFormat>(RequestedFormatType::Closest(target));
    match Camera::new(index.clone(), requested) {
        Ok(cam) => Ok(cam),
        Err(_) => {
            let fallback =
                RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate);
            Camera::new(index, fallback).map_err(|err| {
                MediaEngineError::Unavailable(format!("failed to open camera: {err}"))
            })
        }
    }
}

/// Validate video frame dimensions and return `width * height * 4` RGBA byte length.
#[must_use]
pub fn checked_rgba_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_VIDEO_WIDTH || height > MAX_VIDEO_HEIGHT {
        return None;
    }
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    pixels.checked_mul(4)
}

/// Generate a synthetic RGB24 test frame with 4 vertical color bars (red, green, blue, yellow)
/// and a moving 24px-wide white marker across the bottom 16 rows.
pub fn generate_synthetic_rgb24_frame(width: u32, height: u32, frame_idx: u64, out: &mut Vec<u8>) {
    let Some(rgba_len) = checked_rgba_len(width, height) else {
        out.clear();
        return;
    };
    let w = width as usize;
    let h = height as usize;
    out.resize((rgba_len / 4).saturating_mul(3), 0);

    let strip_start = h.saturating_sub(16);
    let marker_w = 24_usize.min(w);
    let marker_x = ((frame_idx.saturating_mul(8)) as usize) % w;

    for row in 0..h {
        let in_strip = row >= strip_start;
        let row_offset = row * w;
        for col in 0..w {
            let in_marker = in_strip
                && if marker_x + marker_w <= w {
                    col >= marker_x && col < marker_x + marker_w
                } else {
                    col >= marker_x || col < (marker_x + marker_w) - w
                };
            let (r, g, b) = if in_marker {
                (240_u8, 240_u8, 240_u8)
            } else {
                match (col.saturating_mul(4)) / w {
                    0 => (220, 30, 30),
                    1 => (30, 220, 30),
                    2 => (30, 30, 220),
                    _ => (220, 220, 30),
                }
            };
            let p = (row_offset + col) * 3;
            out[p] = r;
            out[p + 1] = g;
            out[p + 2] = b;
        }
    }
}

/// Check whether a premultiplied RGBA8 frame matches the 4-bar synthetic color pattern
/// (sampled at `height / 3` with lossy I420/VP8/H264 tolerance).
#[must_use]
pub fn is_synthetic_color_bars_premul_rgba(width: u32, height: u32, premul_rgba: &[u8]) -> bool {
    let Some(expected) = checked_rgba_len(width, height) else {
        return false;
    };
    if width < 4 || premul_rgba.len() < expected {
        return false;
    }
    let w = width as usize;
    let y = (height as usize) / 3;

    for bar in 0..4_usize {
        let x = ((bar * 2 + 1) * w) / 8;
        let off = (y * w + x) * 4;
        let Some(px) = premul_rgba.get(off..off + 4) else {
            return false;
        };
        let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
        if a <= 200 {
            return false;
        }
        let ok = match bar {
            0 => r > 140 && g < 110 && b < 110,
            1 => g > 140 && r < 110 && b < 110,
            2 => b > 140 && r < 110 && g < 110,
            _ => r > 140 && g > 140 && b < 110,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Convert packed RGB24 (`width * height * 3`) to planar I420 (BT.601 full-range approximation).
///
/// Reuses `y_out`, `u_out`, `v_out` buffers. Returns `false` if input length or dimensions are invalid.
pub fn rgb24_to_i420(
    rgb: &[u8],
    width: u32,
    height: u32,
    y_out: &mut Vec<u8>,
    u_out: &mut Vec<u8>,
    v_out: &mut Vec<u8>,
) -> bool {
    let Some(rgba_len) = checked_rgba_len(width, height) else {
        return false;
    };
    let w = width as usize;
    let h = height as usize;
    let expected_rgb = (rgba_len / 4).saturating_mul(3);
    if rgb.len() < expected_rgb {
        return false;
    }
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);

    y_out.resize(w * h, 0);
    u_out.resize(cw * ch, 128);
    v_out.resize(cw * ch, 128);

    for row in 0..h {
        let row_offset = row * w;
        for col in 0..w {
            let p = (row_offset + col) * 3;
            let r = i32::from(rgb[p]);
            let g = i32::from(rgb[p + 1]);
            let b = i32::from(rgb[p + 2]);
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_out[row_offset + col] = y.clamp(0, 255) as u8;
        }
    }

    for crow in 0..ch {
        let r0 = crow * 2;
        let r1 = (r0 + 1).min(h - 1);
        for ccol in 0..cw {
            let c0 = ccol * 2;
            let c1 = (c0 + 1).min(w - 1);
            let coords = [(r0, c0), (r0, c1), (r1, c0), (r1, c1)];
            let (mut r_sum, mut g_sum, mut b_sum) = (0_i32, 0_i32, 0_i32);
            for (r, c) in coords {
                let p = (r * w + c) * 3;
                r_sum += i32::from(rgb[p]);
                g_sum += i32::from(rgb[p + 1]);
                b_sum += i32::from(rgb[p + 2]);
            }
            let r = r_sum / 4;
            let g = g_sum / 4;
            let b = b_sum / 4;
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            let cidx = crow * cw + ccol;
            u_out[cidx] = u.clamp(0, 255) as u8;
            v_out[cidx] = v.clamp(0, 255) as u8;
        }
    }
    true
}

/// Convert packed RGB24 into opaque premultiplied RGBA8 (`alpha = 255`).
pub fn rgb24_to_premul_rgba(rgb: &[u8], width: u32, height: u32, rgba_out: &mut [u8]) -> bool {
    let Some(expected_rgba) = checked_rgba_len(width, height) else {
        return false;
    };
    let pixel_count = expected_rgba / 4;
    if rgb.len() < pixel_count * 3 || rgba_out.len() < expected_rgba {
        return false;
    }
    for i in 0..pixel_count {
        let s = i * 3;
        let d = i * 4;
        rgba_out[d] = rgb[s];
        rgba_out[d + 1] = rgb[s + 1];
        rgba_out[d + 2] = rgb[s + 2];
        rgba_out[d + 3] = 255;
    }
    true
}

/// Borrowed planar I420 frame view for zero-copy conversion into RGBA8.
#[derive(Clone, Copy, Debug)]
pub struct I420Planes<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub stride_y: usize,
    pub u: &'a [u8],
    pub stride_u: usize,
    pub v: &'a [u8],
    pub stride_v: usize,
}

/// Convert an [`I420Planes`] view into opaque premultiplied RGBA8 (`alpha = 255`).
pub fn i420_to_premul_rgba(planes: &I420Planes<'_>, rgba_out: &mut [u8]) -> bool {
    let Some(expected_rgba) = checked_rgba_len(planes.width, planes.height) else {
        return false;
    };
    let w = planes.width as usize;
    let h = planes.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);

    if planes.stride_y < w
        || planes.stride_u < cw
        || planes.stride_v < cw
        || rgba_out.len() < expected_rgba
    {
        return false;
    }
    let min_y = (h - 1).saturating_mul(planes.stride_y).saturating_add(w);
    let min_u = (ch - 1).saturating_mul(planes.stride_u).saturating_add(cw);
    let min_v = (ch - 1).saturating_mul(planes.stride_v).saturating_add(cw);
    if planes.y.len() < min_y || planes.u.len() < min_u || planes.v.len() < min_v {
        return false;
    }

    for row in 0..h {
        let y_row = row * planes.stride_y;
        let c_row = row / 2;
        let u_row = c_row * planes.stride_u;
        let v_row = c_row * planes.stride_v;
        let dst_row = row * w * 4;

        for col in 0..w {
            let c_col = col / 2;
            let c_val = i32::from(planes.y[y_row + col]) - 16;
            let d_val = i32::from(planes.u[u_row + c_col]) - 128;
            let e_val = i32::from(planes.v[v_row + c_col]) - 128;

            let r = ((298 * c_val + 409 * e_val + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c_val - 100 * d_val - 208 * e_val + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c_val + 516 * d_val + 128) >> 8).clamp(0, 255) as u8;

            let dst = dst_row + col * 4;
            rgba_out[dst] = r;
            rgba_out[dst + 1] = g;
            rgba_out[dst + 2] = b;
            rgba_out[dst + 3] = 255;
        }
    }
    true
}

/// Bounded drop-oldest queue (default capacity 2) for decoded video frames.
#[derive(Debug)]
pub struct DropOldestFrameQueue<T> {
    capacity: usize,
    items: VecDeque<T>,
    dropped_count: u64,
}

impl<T> DropOldestFrameQueue<T> {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            items: VecDeque::with_capacity(cap),
            dropped_count: 0,
        }
    }

    /// Push a frame, dropping the oldest frame if the queue is already full.
    /// Returns `true` if an old frame was evicted.
    pub fn push(&mut self, item: T) -> bool {
        let mut dropped = false;
        while self.items.len() >= self.capacity {
            let _ = self.items.pop_front();
            self.dropped_count = self.dropped_count.saturating_add(1);
            dropped = true;
        }
        self.items.push_back(item);
        dropped
    }

    pub fn pop(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.dropped_count
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

struct SlotEntry {
    slot: VideoSlot,
    version: u64,
    dirty: bool,
    ready: Option<UiVideoFrame>,
    back: Option<UiVideoFrame>,
}

struct UiFrontEntry {
    slot: VideoSlot,
    frame: UiVideoFrame,
    updated: bool,
}

struct UiFrontState {
    entries: Vec<UiFrontEntry>,
    generation: u64,
}

/// Per-slot double-buffered premultiplied RGBA8 video store.
///
/// - Producers write into `back` (reusing `Arc<[u8]>` in-place via `Arc::get_mut` whenever the UI
///   is not holding an extra clone) and swap `back` ↔ `ready` under a brief lock.
/// - The UI thread calls [`Self::poll`] which swaps `ready` ↔ `ui_front` under brief locks,
///   releases all locks, and invokes [`FrameSink::on_frame`] with zero heap allocations in steady state.
pub struct VideoFrameDoubleBuffer {
    slots: Mutex<Vec<SlotEntry>>,
    ui_front: Mutex<UiFrontState>,
}

impl Default for VideoFrameDoubleBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoFrameDoubleBuffer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(Vec::with_capacity(8)),
            ui_front: Mutex::new(UiFrontState {
                entries: Vec::with_capacity(8),
                generation: 0,
            }),
        }
    }

    /// Write a new premultiplied RGBA8 frame for `slot` by invoking `writer` on the back buffer.
    ///
    /// Reuses the existing `Arc<[u8]>` allocation if the resolution matches and no external clone
    /// is alive. Returns the new monotonic frame `version` on success.
    pub fn write_frame<F>(&self, slot: VideoSlot, width: u32, height: u32, writer: F) -> Option<u64>
    where
        F: FnOnce(&mut [u8]) -> bool,
    {
        let byte_len = checked_rgba_len(width, height)?;

        // Take the reusable back buffer out of the mutex before running pixel conversion/copy.
        let mut candidate = {
            let mut guard = self.slots.lock().ok()?;
            if let Some(entry) = guard.iter_mut().find(|e| e.slot == slot) {
                entry.back.take()
            } else {
                None
            }
        };

        let mut frame = match candidate.take() {
            Some(mut existing)
                if existing.premul_rgba.len() == byte_len
                    && Arc::strong_count(&existing.premul_rgba) == 1
                    && Arc::weak_count(&existing.premul_rgba) == 0 =>
            {
                existing.width = width;
                existing.height = height;
                existing
            }
            _ => UiVideoFrame {
                slot,
                version: 0,
                width,
                height,
                premul_rgba: Arc::from(vec![0_u8; byte_len]),
                yuv_i420: None,
                rotation_deg: 0,
                mirror: false,
            },
        };

        let buf = Arc::get_mut(&mut frame.premul_rgba)?;
        if !writer(buf) {
            return None;
        }

        let mut guard = self.slots.lock().ok()?;
        let entry = match guard.iter_mut().find(|e| e.slot == slot) {
            Some(existing) => existing,
            None => {
                guard.push(SlotEntry {
                    slot,
                    version: 0,
                    dirty: false,
                    ready: None,
                    back: None,
                });
                guard.last_mut()?
            }
        };
        entry.version = entry.version.saturating_add(1);
        frame.version = entry.version;
        let previous_ready = entry.ready.replace(frame);
        if let Some(prev) = previous_ready {
            entry.back = Some(prev);
        }
        entry.dirty = true;
        Some(entry.version)
    }

    /// Write an I420 frame directly into `slot`, converting to premultiplied RGBA8 in the back buffer.
    pub fn write_i420(&self, slot: VideoSlot, planes: &I420Planes<'_>) -> Option<u64> {
        self.write_frame(slot, planes.width, planes.height, |dst| {
            i420_to_premul_rgba(planes, dst)
        })
    }

    /// Write already-premultiplied RGBA8 bytes into `slot`.
    pub fn write_premul_rgba(
        &self,
        slot: VideoSlot,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Option<u64> {
        let byte_len = checked_rgba_len(width, height)?;
        if rgba.len() < byte_len {
            return None;
        }
        self.write_frame(slot, width, height, |dst| {
            dst.copy_from_slice(&rgba[..byte_len]);
            true
        })
    }

    /// Poll updated frames onto `sink` on the UI thread without holding `slots` or `ui_front`
    /// during callback and without heap allocations once buffers are primed.
    pub fn poll(&self, sink: &mut dyn FrameSink) {
        let (mut front_entries, poll_gen) = {
            let Ok(mut front_guard) = self.ui_front.lock() else {
                return;
            };
            (
                std::mem::take(&mut front_guard.entries),
                front_guard.generation,
            )
        };

        for entry in &mut front_entries {
            entry.updated = false;
        }

        if let Ok(mut slots_guard) = self.slots.lock() {
            for slot_entry in slots_guard.iter_mut() {
                if !slot_entry.dirty {
                    continue;
                }
                let Some(mut incoming) = slot_entry.ready.take() else {
                    slot_entry.dirty = false;
                    continue;
                };
                slot_entry.dirty = false;

                if let Some(front_entry) =
                    front_entries.iter_mut().find(|f| f.slot == slot_entry.slot)
                {
                    std::mem::swap(&mut front_entry.frame, &mut incoming);
                    front_entry.updated = true;
                    // Return the old front buffer to `slot_entry.back` for zero-alloc reuse.
                    slot_entry.back = Some(incoming);
                } else {
                    front_entries.push(UiFrontEntry {
                        slot: slot_entry.slot,
                        frame: incoming,
                        updated: true,
                    });
                }
            }
        }

        for entry in &front_entries {
            if entry.updated {
                sink.on_frame(&entry.frame);
            }
        }

        if let Ok(mut front_guard) = self.ui_front.lock()
            && front_guard.generation == poll_gen
        {
            if front_guard.entries.is_empty() {
                front_guard.entries = front_entries;
            } else {
                for entry in front_entries {
                    if !front_guard.entries.iter().any(|e| e.slot == entry.slot) {
                        front_guard.entries.push(UiFrontEntry {
                            slot: entry.slot,
                            frame: entry.frame,
                            updated: false,
                        });
                    }
                }
            }
        }
    }

    /// Clear all buffered frames and release pixel memory.
    pub fn clear(&self) {
        if let Ok(mut slots_guard) = self.slots.lock() {
            slots_guard.clear();
        }
        if let Ok(mut front_guard) = self.ui_front.lock() {
            front_guard.entries.clear();
            front_guard.generation = front_guard.generation.wrapping_add(1);
        }
    }

    /// Number of active video slots currently stored.
    #[must_use]
    pub fn slot_count(&self) -> usize {
        self.slots.lock().map(|g| g.len()).unwrap_or(0)
    }
}

/// Local camera preview session capturing via `nokhwa` into `VideoSlot::LocalPreview`.
#[cfg(feature = "local-media")]
pub struct CameraPreviewSession {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

#[cfg(feature = "local-media")]
impl CameraPreviewSession {
    pub fn start(
        device_id: Option<DeviceId>,
        buffer: Arc<VideoFrameDoubleBuffer>,
    ) -> Result<Self, MediaEngineError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop_flag);
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), MediaEngineError>>(1);

        let handle = thread::Builder::new()
            .name("rudis-camera-preview".to_string())
            .spawn(move || {
                let mut camera = match open_camera_720p(device_id.as_deref()) {
                    Ok(cam) => cam,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                if let Err(err) = camera.open_stream() {
                    let _ = init_tx.send(Err(MediaEngineError::OperationFailed(format!(
                        "failed to start camera stream: {err}"
                    ))));
                    return;
                }
                let _ = init_tx.send(Ok(()));

                while !stop_for_thread.load(Ordering::Acquire) {
                    match camera.frame() {
                        Ok(frame) => {
                            let res = frame.resolution();
                            if let Ok(decoded) = frame.decode_image::<RgbFormat>() {
                                let raw = decoded.as_raw();
                                let _ = buffer.write_frame(
                                    VideoSlot::LocalPreview,
                                    res.width(),
                                    res.height(),
                                    |dst| rgb24_to_premul_rgba(raw, res.width(), res.height(), dst),
                                );
                            }
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
                let _ = camera.stop_stream();
            })
            .map_err(|err| {
                MediaEngineError::OperationFailed(format!(
                    "failed to spawn camera preview thread: {err}"
                ))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                join_handle: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(MediaEngineError::OperationFailed(
                    "camera preview thread exited during initialization".to_string(),
                ))
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(feature = "local-media")]
impl Drop for CameraPreviewSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[derive(Default)]
    struct CountingSink {
        versions: Vec<u64>,
        ptrs: Vec<usize>,
    }

    impl FrameSink for CountingSink {
        fn on_frame(&mut self, frame: &UiVideoFrame) {
            self.versions.push(frame.version);
            self.ptrs.push(frame.premul_rgba.as_ptr() as usize);
        }
    }

    struct ReentrantClearSink {
        db: Arc<VideoFrameDoubleBuffer>,
        seen_versions: Vec<u64>,
        nested_poll_frames: usize,
    }

    impl FrameSink for ReentrantClearSink {
        fn on_frame(&mut self, frame: &UiVideoFrame) {
            self.seen_versions.push(frame.version);
            self.db.clear();
            let mut nested = CountingSink::default();
            self.db.poll(&mut nested);
            self.nested_poll_frames += nested.versions.len();
        }
    }

    struct ReentrantPollSink {
        db: Arc<VideoFrameDoubleBuffer>,
        slot: VideoSlot,
        outer_versions: Vec<u64>,
        inner_versions: Vec<u64>,
    }

    impl FrameSink for ReentrantPollSink {
        fn on_frame(&mut self, frame: &UiVideoFrame) {
            self.outer_versions.push(frame.version);
            let next_rgba = [0_u8, 255, 0, 255].repeat(4);
            let _ = self.db.write_premul_rgba(self.slot, 2, 2, &next_rgba);
            let mut inner = CountingSink::default();
            self.db.poll(&mut inner);
            self.inner_versions.extend(inner.versions);
        }
    }

    #[test]
    fn poll_reentrant_clear_does_not_deadlock_or_resurrect_frame() {
        let db = Arc::new(VideoFrameDoubleBuffer::new());
        let rgba = [255_u8, 0, 0, 255].repeat(4);
        let ver = db
            .write_premul_rgba(VideoSlot::LocalPreview, 2, 2, &rgba)
            .expect("write initial frame");
        assert_eq!(ver, 1);

        let (tx, rx) = mpsc::channel();
        let db_thread = Arc::clone(&db);
        let handle = thread::spawn(move || {
            let mut sink = ReentrantClearSink {
                db: Arc::clone(&db_thread),
                seen_versions: Vec::new(),
                nested_poll_frames: 0,
            };
            db_thread.poll(&mut sink);
            let _ = tx.send((sink.seen_versions, sink.nested_poll_frames));
        });

        let (seen_versions, nested_poll_frames) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("poll with reentrant clear must not deadlock");
        handle.join().expect("worker thread join");

        assert_eq!(seen_versions, vec![1]);
        assert_eq!(nested_poll_frames, 0);
        assert_eq!(db.slot_count(), 0);
        assert!(
            db.ui_front
                .lock()
                .expect("lock ui_front")
                .entries
                .is_empty(),
            "clear() during on_frame must not resurrect the cleared frame"
        );

        let mut after_clear = CountingSink::default();
        db.poll(&mut after_clear);
        assert!(after_clear.versions.is_empty());

        let ver_after = db
            .write_premul_rgba(VideoSlot::LocalPreview, 2, 2, &rgba)
            .expect("write after clear");
        assert_eq!(ver_after, 1);
        db.poll(&mut after_clear);
        assert_eq!(after_clear.versions, vec![1]);
    }

    #[test]
    fn poll_reentrant_poll_does_not_deadlock_and_keeps_latest_front() {
        let db = Arc::new(VideoFrameDoubleBuffer::new());
        let slot = VideoSlot::LocalPreview;
        let rgba = [255_u8, 0, 0, 255].repeat(4);
        assert_eq!(db.write_premul_rgba(slot, 2, 2, &rgba), Some(1));

        let (tx, rx) = mpsc::channel();
        let db_thread = Arc::clone(&db);
        let handle = thread::spawn(move || {
            let mut sink = ReentrantPollSink {
                db: Arc::clone(&db_thread),
                slot,
                outer_versions: Vec::new(),
                inner_versions: Vec::new(),
            };
            db_thread.poll(&mut sink);
            let _ = tx.send((sink.outer_versions, sink.inner_versions));
        });

        let (outer_versions, inner_versions) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reentrant poll must not deadlock");
        handle.join().expect("worker thread join");

        assert_eq!(outer_versions, vec![1]);
        assert_eq!(inner_versions, vec![2]);

        let front_guard = db.ui_front.lock().expect("lock ui_front");
        assert_eq!(front_guard.entries.len(), 1);
        assert_eq!(front_guard.entries[0].frame.version, 2);
        drop(front_guard);

        let mut idle = CountingSink::default();
        db.poll(&mut idle);
        assert!(idle.versions.is_empty());
    }

    #[test]
    fn poll_preserves_zero_alloc_buffer_reuse() {
        let db = VideoFrameDoubleBuffer::new();
        let slot = VideoSlot::LocalScreen;
        let frame_a = [10_u8, 20, 30, 255].repeat(16);
        let frame_b = [40_u8, 50, 60, 255].repeat(16);

        let mut sink = CountingSink::default();
        assert_eq!(db.write_premul_rgba(slot, 4, 4, &frame_a), Some(1));
        db.poll(&mut sink);
        assert_eq!(db.write_premul_rgba(slot, 4, 4, &frame_b), Some(2));
        db.poll(&mut sink);
        assert_eq!(db.write_premul_rgba(slot, 4, 4, &frame_a), Some(3));
        db.poll(&mut sink);

        assert_eq!(sink.versions, vec![1, 2, 3]);
        assert_ne!(sink.ptrs[0], sink.ptrs[1]);
        assert_eq!(
            sink.ptrs[2], sink.ptrs[0],
            "steady-state poll must return front buffer to back for zero-alloc reuse"
        );
    }

    #[test]
    fn converters_odd_dimensions_table() {
        let dims = [(1_u32, 1_u32), (3, 3), (5, 7), (101, 51)];
        let mut y = Vec::new();
        let mut u = Vec::new();
        let mut v = Vec::new();
        let mut synth_rgb = Vec::new();

        for (w, h) in dims {
            let rgba_len = checked_rgba_len(w, h).expect("valid odd dimensions");
            assert_eq!(rgba_len, (w as usize) * (h as usize) * 4);

            let pixel_count = (w as usize) * (h as usize);
            let mut rgb = Vec::with_capacity(pixel_count * 3);
            for _ in 0..pixel_count {
                rgb.extend_from_slice(&[255_u8, 0, 0]);
            }

            let mut direct_rgba = vec![0_u8; rgba_len];
            assert!(rgb24_to_premul_rgba(&rgb, w, h, &mut direct_rgba));
            for &px in direct_rgba.as_chunks::<4>().0 {
                assert_eq!(px, [255, 0, 0, 255], "rgb24_to_premul_rgba at {w}x{h}");
            }

            assert!(rgb24_to_i420(&rgb, w, h, &mut y, &mut u, &mut v));
            let cw = (w as usize).div_ceil(2);
            let ch = (h as usize).div_ceil(2);
            assert_eq!(y.len(), pixel_count);
            assert_eq!(u.len(), cw * ch);
            assert_eq!(v.len(), cw * ch);

            let planes = I420Planes {
                width: w,
                height: h,
                y: &y,
                stride_y: w as usize,
                u: &u,
                stride_u: cw,
                v: &v,
                stride_v: cw,
            };
            let mut roundtrip_rgba = vec![0_u8; rgba_len];
            assert!(i420_to_premul_rgba(&planes, &mut roundtrip_rgba));
            for &px in roundtrip_rgba.as_chunks::<4>().0 {
                assert!(px[0].abs_diff(255) <= 2, "R mismatch at {w}x{h}: {px:?}");
                assert!(px[1].abs_diff(0) <= 2, "G mismatch at {w}x{h}: {px:?}");
                assert!(px[2].abs_diff(0) <= 2, "B mismatch at {w}x{h}: {px:?}");
                assert_eq!(px[3], 255, "A must be opaque at {w}x{h}");
            }

            generate_synthetic_rgb24_frame(w, h, 0, &mut synth_rgb);
            assert_eq!(synth_rgb.len(), pixel_count * 3);
            let mut synth_rgba = vec![0_u8; rgba_len];
            assert!(rgb24_to_premul_rgba(&synth_rgb, w, h, &mut synth_rgba));
            assert_eq!(
                is_synthetic_color_bars_premul_rgba(w, h, &synth_rgba),
                w >= 4 && h > 24,
                "synthetic bar detection at {w}x{h}"
            );
        }
    }

    #[test]
    fn i420_to_premul_rgba_non_standard_strides_ignore_padding() {
        let cases = [
            (4_u32, 4_u32, 4_usize, 2_usize, 2_usize),
            (5, 7, 11, 5, 7),
            (1, 1, 16, 8, 8),
            (101, 51, 27, 13, 19),
        ];

        for (w, h, pad_y, pad_u, pad_v) in cases {
            let wu = w as usize;
            let hu = h as usize;
            let cw = wu.div_ceil(2);
            let ch = hu.div_ceil(2);

            let stride_y = wu + pad_y;
            let stride_u = cw + pad_u;
            let stride_v = cw + pad_v;

            // Exact minimum required buffer length: no padding bytes after the final row.
            let y_len = (hu - 1) * stride_y + wu;
            let u_len = (ch - 1) * stride_u + cw;
            let v_len = (ch - 1) * stride_v + cw;

            let mut y = vec![0x00_u8; y_len];
            let mut u = vec![0xFF_u8; u_len];
            let mut v = vec![0x00_u8; v_len];

            for row in 0..hu {
                let start = row * stride_y;
                y[start..start + wu].fill(235);
            }
            for row in 0..ch {
                let u_start = row * stride_u;
                let v_start = row * stride_v;
                u[u_start..u_start + cw].fill(128);
                v[v_start..v_start + cw].fill(128);
            }

            let planes = I420Planes {
                width: w,
                height: h,
                y: &y,
                stride_y,
                u: &u,
                stride_u,
                v: &v,
                stride_v,
            };
            let mut rgba = vec![0_u8; wu * hu * 4];
            assert!(
                i420_to_premul_rgba(&planes, &mut rgba),
                "strided conversion must succeed for {w}x{h}"
            );
            for &px in rgba.as_chunks::<4>().0 {
                assert_eq!(
                    px,
                    [255, 255, 255, 255],
                    "padding bytes leaked into pixel at {w}x{h}"
                );
            }
        }
    }

    #[test]
    fn converters_zero_and_oversized_dimensions_rejected() {
        let invalid_dims = [
            (0_u32, 0_u32),
            (0, 10),
            (10, 0),
            (MAX_VIDEO_WIDTH + 1, 1),
            (1, MAX_VIDEO_HEIGHT + 1),
        ];

        let mut y = Vec::new();
        let mut u = Vec::new();
        let mut v = Vec::new();
        let mut rgba = vec![0_u8; 64];
        let dummy = [0_u8; 64];

        for (w, h) in invalid_dims {
            assert_eq!(checked_rgba_len(w, h), None, "checked_rgba_len({w}, {h})");
            assert!(!rgb24_to_i420(&dummy, w, h, &mut y, &mut u, &mut v));
            assert!(!rgb24_to_premul_rgba(&dummy, w, h, &mut rgba));
            assert!(!is_synthetic_color_bars_premul_rgba(w, h, &rgba));

            let planes = I420Planes {
                width: w,
                height: h,
                y: &dummy,
                stride_y: 16,
                u: &dummy,
                stride_u: 16,
                v: &dummy,
                stride_v: 16,
            };
            assert!(!i420_to_premul_rgba(&planes, &mut rgba));

            let mut synth = vec![1_u8, 2, 3];
            generate_synthetic_rgb24_frame(w, h, 0, &mut synth);
            assert!(synth.is_empty(), "invalid dims must clear output buffer");
        }
    }

    #[test]
    fn converters_truncated_and_invalid_stride_buffers_rejected() {
        let cases = [(4_u32, 4_u32), (5, 7)];
        let mut y_out = Vec::new();
        let mut u_out = Vec::new();
        let mut v_out = Vec::new();

        for (w, h) in cases {
            let wu = w as usize;
            let hu = h as usize;
            let cw = wu.div_ceil(2);
            let ch = hu.div_ceil(2);
            let rgb_len = wu * hu * 3;
            let rgba_len = wu * hu * 4;

            let short_rgb = vec![128_u8; rgb_len - 1];
            let valid_rgb = vec![128_u8; rgb_len];
            let mut valid_rgba = vec![0_u8; rgba_len];
            let mut short_rgba = vec![0_u8; rgba_len - 1];

            assert!(!rgb24_to_i420(
                &short_rgb, w, h, &mut y_out, &mut u_out, &mut v_out
            ));
            assert!(!rgb24_to_premul_rgba(&short_rgb, w, h, &mut valid_rgba));
            assert!(!rgb24_to_premul_rgba(&valid_rgb, w, h, &mut short_rgba));

            let valid_y = vec![128_u8; wu * hu];
            let valid_u = vec![128_u8; cw * ch];
            let valid_v = vec![128_u8; cw * ch];

            // Stride smaller than plane width.
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &valid_y,
                    stride_y: wu - 1,
                    u: &valid_u,
                    stride_u: cw,
                    v: &valid_v,
                    stride_v: cw,
                },
                &mut valid_rgba,
            ));
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &valid_y,
                    stride_y: wu,
                    u: &valid_u,
                    stride_u: cw - 1,
                    v: &valid_v,
                    stride_v: cw,
                },
                &mut valid_rgba,
            ));
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &valid_y,
                    stride_y: wu,
                    u: &valid_u,
                    stride_u: cw,
                    v: &valid_v,
                    stride_v: cw - 1,
                },
                &mut valid_rgba,
            ));

            // Truncated plane slices and truncated destination buffer.
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &valid_y[..valid_y.len() - 1],
                    stride_y: wu,
                    u: &valid_u,
                    stride_u: cw,
                    v: &valid_v,
                    stride_v: cw,
                },
                &mut valid_rgba,
            ));
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &valid_y,
                    stride_y: wu,
                    u: &valid_u[..valid_u.len() - 1],
                    stride_u: cw,
                    v: &valid_v,
                    stride_v: cw,
                },
                &mut valid_rgba,
            ));
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &valid_y,
                    stride_y: wu,
                    u: &valid_u,
                    stride_u: cw,
                    v: &valid_v[..valid_v.len() - 1],
                    stride_v: cw,
                },
                &mut valid_rgba,
            ));
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &valid_y,
                    stride_y: wu,
                    u: &valid_u,
                    stride_u: cw,
                    v: &valid_v,
                    stride_v: cw,
                },
                &mut short_rgba,
            ));
            assert!(!i420_to_premul_rgba(
                &I420Planes {
                    width: w,
                    height: h,
                    y: &[],
                    stride_y: wu,
                    u: &[],
                    stride_u: cw,
                    v: &[],
                    stride_v: cw,
                },
                &mut valid_rgba,
            ));

            let db = VideoFrameDoubleBuffer::new();
            assert_eq!(
                db.write_premul_rgba(VideoSlot::LocalPreview, w, h, &short_rgba),
                None
            );
            assert_eq!(
                db.write_premul_rgba(VideoSlot::LocalPreview, 0, h, &valid_rgba),
                None
            );
        }
    }

    #[test]
    fn converters_color_correctness_table() {
        // (name, input RGB, expected BT.601 YUV, max per-channel round-trip tolerance)
        let palette = [
            ("black", [0_u8, 0, 0], [16_u8, 128, 128], 0_u8),
            ("white", [255, 255, 255], [235, 128, 128], 0),
            ("red", [255, 0, 0], [82, 90, 240], 2),
            ("green", [0, 255, 0], [144, 54, 34], 2),
            ("blue", [0, 0, 255], [41, 240, 110], 0),
        ];

        let (w, h) = (4_u32, 4_u32);
        let mut y = Vec::new();
        let mut u = Vec::new();
        let mut v = Vec::new();
        let mut rgba = vec![0_u8; (w * h * 4) as usize];

        for (name, rgb_px, expected_yuv, tol) in palette {
            let rgb = rgb_px.repeat((w * h) as usize);
            assert!(
                rgb24_to_premul_rgba(&rgb, w, h, &mut rgba),
                "rgb24_to_premul_rgba({name})"
            );
            for &px in rgba.as_chunks::<4>().0 {
                assert_eq!(
                    px,
                    [rgb_px[0], rgb_px[1], rgb_px[2], 255],
                    "direct RGBA mismatch for {name}"
                );
            }

            assert!(
                rgb24_to_i420(&rgb, w, h, &mut y, &mut u, &mut v),
                "rgb24_to_i420({name})"
            );
            assert!(
                y.iter().all(|&b| b == expected_yuv[0]),
                "Y mismatch for {name}"
            );
            assert!(
                u.iter().all(|&b| b == expected_yuv[1]),
                "U mismatch for {name}"
            );
            assert!(
                v.iter().all(|&b| b == expected_yuv[2]),
                "V mismatch for {name}"
            );

            let planes = I420Planes {
                width: w,
                height: h,
                y: &y,
                stride_y: w as usize,
                u: &u,
                stride_u: (w / 2) as usize,
                v: &v,
                stride_v: (w / 2) as usize,
            };
            rgba.fill(0);
            assert!(
                i420_to_premul_rgba(&planes, &mut rgba),
                "i420_to_premul_rgba({name})"
            );
            for &px in rgba.as_chunks::<4>().0 {
                assert!(
                    px[0].abs_diff(rgb_px[0]) <= tol
                        && px[1].abs_diff(rgb_px[1]) <= tol
                        && px[2].abs_diff(rgb_px[2]) <= tol
                        && px[3] == 255,
                    "round-trip RGBA mismatch for {name}: got {px:?}, expected {rgb_px:?} (±{tol})"
                );
            }
        }
    }
}
