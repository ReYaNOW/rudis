//! `TileDecoder`: maintains an opaque `RGBA8` (`alpha = 0xFF`) reference canvas,
//! decodes `ZstdRgb` and stripped-header `Vp8Tile` payloads, applies bilinear 2x
//! upscaling for `scale = 2` supertiles with `is_full_res` tracking, clips edge
//! tiles cleanly (e.g. the 16 px bottom row of 1280x720), and generates batched
//! `TileAck` + 3s keepalive packets.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::time::{Duration, Instant};

use image_webp::vp8::Vp8Decoder;

use super::TILE_SIZE;
use super::protocol::{
    MAX_ACK_ENTRIES_PER_PACKET, TILE_RGB_BYTES, TileAck, TileAckEntry, TileBatch, TileCodecError,
    TileCodecKind, decompress_zstd_tile, seq_gt,
};

const ACK_BATCH_INTERVAL: Duration = Duration::from_millis(200);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3);

/// Borrowed view over the decoded opaque `RGBA8` canvas.
#[derive(Debug, Clone, Copy)]
pub struct DecodedCanvasView<'a> {
    pub rgba: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stream_epoch: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct DecodedTileState {
    has_decoded: bool,
    decoded_ver: u16,
    is_full_res: bool,
}

/// Low-bandwidth screen-share tile decoder.
pub struct TileDecoder {
    current_epoch: u32,
    frame_w: u32,
    frame_h: u32,
    cols: u32,
    rows: u32,
    canvas_rgba: Vec<u8>,
    tile_states: Vec<DecodedTileState>,
    pending_acks: BTreeMap<u16, (u16, u8)>,
    last_ack_sent_at: Option<Instant>,
}

impl Default for TileDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl TileDecoder {
    /// Creates an empty decoder with no allocated canvas.
    #[must_use]
    pub fn new() -> Self {
        Self {
            current_epoch: 0,
            frame_w: 0,
            frame_h: 0,
            cols: 0,
            rows: 0,
            canvas_rgba: Vec::new(),
            tile_states: Vec::new(),
            pending_acks: BTreeMap::new(),
            last_ack_sent_at: None,
        }
    }

    /// Resets the decoder canvas, epoch, and pending acknowledgements.
    pub fn reset(&mut self) {
        self.current_epoch = 0;
        self.frame_w = 0;
        self.frame_h = 0;
        self.cols = 0;
        self.rows = 0;
        self.canvas_rgba.clear();
        self.tile_states.clear();
        self.pending_acks.clear();
        self.last_ack_sent_at = None;
    }

    /// Returns the decoded opaque `RGBA8` frame if at least one epoch has been initialized.
    #[must_use]
    pub fn rgba_frame(&self) -> Option<(&[u8], u32, u32)> {
        if self.current_epoch == 0 || self.frame_w == 0 || self.frame_h == 0 {
            return None;
        }
        Some((&self.canvas_rgba, self.frame_w, self.frame_h))
    }

    /// Returns a [`DecodedCanvasView`] including the active `stream_epoch`.
    #[must_use]
    pub fn canvas_view(&self) -> Option<DecodedCanvasView<'_>> {
        if self.current_epoch == 0 || self.frame_w == 0 || self.frame_h == 0 {
            return None;
        }
        Some(DecodedCanvasView {
            rgba: &self.canvas_rgba,
            width: self.frame_w,
            height: self.frame_h,
            stream_epoch: self.current_epoch,
        })
    }

    /// Processes an incoming `TileBatch` packet (`rudis.screen_tile.v1`).
    ///
    /// Returns `Ok(true)` if at least one tile updated the canvas, `Ok(false)` if all
    /// tiles were duplicates or stale out-of-order versions, or `Err` on invalid/malicious
    /// packets (zip-bomb, bad geometry, OOB coordinates, stale `stream_epoch`).
    pub fn on_packet(&mut self, bytes: &[u8], _now: Instant) -> Result<bool, TileCodecError> {
        let batch = TileBatch::decode(bytes)?;

        if batch.stream_epoch < self.current_epoch {
            return Err(TileCodecError::StaleEpoch);
        }

        let new_w = u32::from(batch.frame_w);
        let new_h = u32::from(batch.frame_h);

        // Pre-decode all tile payloads before mutating state so a corrupt or zip-bomb
        // entry never leaves the decoder in a half-updated epoch.
        let mut decoded_tiles: Vec<Vec<u8>> = Vec::with_capacity(batch.entries.len());
        for entry in &batch.entries {
            let rgb = match entry.codec {
                TileCodecKind::ZstdRgb => {
                    let raw = decompress_zstd_tile(&entry.payload)?;
                    if raw.len() != TILE_RGB_BYTES {
                        return Err(TileCodecError::InvalidPayload);
                    }
                    raw
                }
                TileCodecKind::Vp8Tile => decode_vp8_tile_raw(&entry.payload)?,
            };
            decoded_tiles.push(rgb);
        }

        if batch.stream_epoch > self.current_epoch {
            self.init_epoch(batch.stream_epoch, new_w, new_h);
        } else if new_w != self.frame_w || new_h != self.frame_h {
            return Err(TileCodecError::InvalidGeometry);
        }

        let mut canvas_updated = false;
        for (entry, tile_rgb) in batch.entries.iter().zip(decoded_tiles.iter()) {
            let tx = u32::from(entry.tile_idx) % self.cols;
            let ty = u32::from(entry.tile_idx) / self.cols;

            if entry.scale == 1 {
                let idx = usize::from(entry.tile_idx);
                let Some(st) = self.tile_states.get_mut(idx) else {
                    continue;
                };
                let is_newer = !st.has_decoded || seq_gt(entry.tile_ver, st.decoded_ver);
                let is_refinement =
                    st.has_decoded && entry.tile_ver == st.decoded_ver && !st.is_full_res;
                let is_duplicate =
                    st.has_decoded && entry.tile_ver == st.decoded_ver && st.is_full_res;

                if is_newer || is_refinement {
                    blit_tile_rgb_to_rgba(
                        tile_rgb,
                        &mut self.canvas_rgba,
                        self.frame_w,
                        self.frame_h,
                        tx * TILE_SIZE,
                        ty * TILE_SIZE,
                    );
                    st.has_decoded = true;
                    st.decoded_ver = entry.tile_ver;
                    st.is_full_res = true;
                    canvas_updated = true;
                    self.queue_ack(entry.tile_idx, entry.tile_ver, 1);
                } else if is_duplicate {
                    // Re-ACK duplicate to break retry loops when an earlier TileAck was lost.
                    self.queue_ack(entry.tile_idx, entry.tile_ver, 1);
                }
            } else {
                // scale == 2: 64x64 supertile upscaled 2x bilinearly from 32x32 RGB.
                let upscaled = upscale_32x32_to_64x64_bilinear(tile_rgb);
                for dy in 0..2u32 {
                    let cy = ty + dy;
                    if cy >= self.rows {
                        continue;
                    }
                    for dx in 0..2u32 {
                        let cx = tx + dx;
                        if cx >= self.cols {
                            continue;
                        }
                        let cidx = (cy * self.cols + cx) as usize;
                        let Some(st) = self.tile_states.get_mut(cidx) else {
                            continue;
                        };
                        let is_newer = !st.has_decoded || seq_gt(entry.tile_ver, st.decoded_ver);
                        let is_duplicate = st.has_decoded && entry.tile_ver == st.decoded_ver;

                        if is_newer {
                            blit_quadrant_64x64_to_rgba(
                                &upscaled,
                                (dx * TILE_SIZE, dy * TILE_SIZE),
                                &mut self.canvas_rgba,
                                (self.frame_w, self.frame_h),
                                (cx * TILE_SIZE, cy * TILE_SIZE),
                            );
                            st.has_decoded = true;
                            st.decoded_ver = entry.tile_ver;
                            st.is_full_res = false;
                            canvas_updated = true;
                            self.queue_ack(cidx as u16, entry.tile_ver, 0);
                        } else if is_duplicate {
                            let res_flag = if st.is_full_res { 1 } else { 0 };
                            self.queue_ack(cidx as u16, entry.tile_ver, res_flag);
                        }
                    }
                }
            }
        }

        Ok(canvas_updated)
    }

    /// Returns an encoded `TileAck` when either:
    /// - Pending tile ACKs are ready to flush (`150-250 ms` cadence), or
    /// - The `3 s` keepalive interval elapsed on a still screen (`ack_count = 0`).
    pub fn take_pending_ack(&mut self, now: Instant) -> Option<Vec<u8>> {
        if !self.pending_acks.is_empty() {
            let due = self
                .last_ack_sent_at
                .is_none_or(|t| now.saturating_duration_since(t) >= ACK_BATCH_INTERVAL);
            if !due {
                return None;
            }

            let mut entries =
                Vec::with_capacity(self.pending_acks.len().min(MAX_ACK_ENTRIES_PER_PACKET));
            let keys: Vec<u16> = self
                .pending_acks
                .keys()
                .take(MAX_ACK_ENTRIES_PER_PACKET)
                .copied()
                .collect();
            for k in keys {
                if let Some((ver, res_flag)) = self.pending_acks.remove(&k) {
                    entries.push(TileAckEntry {
                        tile_idx: k,
                        tile_ver: ver,
                        res_flag,
                    });
                }
            }

            self.last_ack_sent_at = Some(now);
            let ack = TileAck {
                stream_epoch: self.current_epoch,
                flags: 0,
                entries,
            };
            return ack.encode().ok();
        }

        // Keepalive every 3s on still screen (or before first TileBatch with stream_epoch = 0).
        let keepalive_due = self
            .last_ack_sent_at
            .is_none_or(|t| now.saturating_duration_since(t) >= KEEPALIVE_INTERVAL);
        if keepalive_due {
            self.last_ack_sent_at = Some(now);
            let ack = TileAck {
                stream_epoch: self.current_epoch,
                flags: 0,
                entries: Vec::new(),
            };
            return ack.encode().ok();
        }

        None
    }

    fn init_epoch(&mut self, epoch: u32, w: u32, h: u32) {
        self.current_epoch = epoch;
        self.frame_w = w;
        self.frame_h = h;
        self.cols = w.div_ceil(TILE_SIZE);
        self.rows = h.div_ceil(TILE_SIZE);
        let tile_count = (self.cols as usize).saturating_mul(self.rows as usize);
        let rgba_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);

        self.canvas_rgba.clear();
        self.canvas_rgba.resize(rgba_len, 0);
        // Guarantee opaque alpha = 0xFF across the entire canvas from initialization.
        for px in self.canvas_rgba.as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
        self.tile_states.clear();
        self.tile_states
            .resize(tile_count, DecodedTileState::default());
        self.pending_acks.clear();
    }

    fn queue_ack(&mut self, tile_idx: u16, tile_ver: u16, res_flag: u8) {
        match self.pending_acks.get_mut(&tile_idx) {
            Some((prev_ver, prev_res)) => {
                if seq_gt(tile_ver, *prev_ver) {
                    *prev_ver = tile_ver;
                    *prev_res = res_flag;
                } else if tile_ver == *prev_ver && res_flag == 1 {
                    *prev_res = 1;
                }
            }
            None => {
                self.pending_acks.insert(tile_idx, (tile_ver, res_flag));
            }
        }
    }
}

/// Decodes a raw VP8 keyframe bitstream (without RIFF/WebP header) into `32x32` RGB8.
///
/// Validates the 10-byte RFC-6386 keyframe header BEFORE calling `Vp8Decoder` so
/// forged oversized dimensions cannot trigger large allocations.
pub(crate) fn decode_vp8_tile_raw(payload: &[u8]) -> Result<Vec<u8>, TileCodecError> {
    if payload.len() < 10 {
        return Err(TileCodecError::InvalidPayload);
    }
    // Bit 0 == 0 indicates a VP8 keyframe.
    if (payload[0] & 0x01) != 0 {
        return Err(TileCodecError::InvalidPayload);
    }
    // RFC-6386 keyframe start code.
    if payload[3] != 0x9d || payload[4] != 0x01 || payload[5] != 0x2a {
        return Err(TileCodecError::InvalidPayload);
    }
    let header_w = u16::from_le_bytes([payload[6], payload[7]]) & 0x3fff;
    let header_h = u16::from_le_bytes([payload[8], payload[9]]) & 0x3fff;
    if header_w != TILE_SIZE as u16 || header_h != TILE_SIZE as u16 {
        return Err(TileCodecError::InvalidGeometry);
    }
    let frame_tag =
        u32::from(payload[0]) | (u32::from(payload[1]) << 8) | (u32::from(payload[2]) << 16);
    let first_part_size = (frame_tag >> 5) as usize;
    if first_part_size == 0 || 10usize.saturating_add(first_part_size) > payload.len() {
        return Err(TileCodecError::InvalidPayload);
    }

    let frame = Vp8Decoder::decode_frame(Cursor::new(payload))
        .map_err(|_| TileCodecError::InvalidPayload)?;
    if frame.width != TILE_SIZE as u16 || frame.height != TILE_SIZE as u16 {
        return Err(TileCodecError::InvalidGeometry);
    }

    let w = TILE_SIZE as usize;
    let h = TILE_SIZE as usize;
    let chroma_w = w / 2;
    let chroma_h = h / 2;
    if frame.ybuf.len() < w * h
        || frame.ubuf.len() < chroma_w * chroma_h
        || frame.vbuf.len() < chroma_w * chroma_h
    {
        return Err(TileCodecError::InvalidPayload);
    }

    let mut rgb = vec![0u8; TILE_RGB_BYTES];
    for y in 0..h {
        let cy = y / 2;
        for x in 0..w {
            let cx = x / 2;
            let yv = frame.ybuf[y * w + x];
            let uv = frame.ubuf[cy * chroma_w + cx];
            let vv = frame.vbuf[cy * chroma_w + cx];
            let off = (y * w + x) * 3;
            rgb[off] = yuv_to_r(yv, vv);
            rgb[off + 1] = yuv_to_g(yv, uv, vv);
            rgb[off + 2] = yuv_to_b(yv, uv);
        }
    }
    Ok(rgb)
}

#[inline]
fn mulhi(v: u8, coeff: u16) -> i32 {
    ((u32::from(v) * u32::from(coeff)) >> 8) as i32
}

#[inline]
fn clip_yuv(v: i32) -> u8 {
    (v >> 6).clamp(0, 255) as u8
}

#[inline]
fn yuv_to_r(y: u8, v: u8) -> u8 {
    clip_yuv(mulhi(y, 19077) + mulhi(v, 26149) - 14234)
}

#[inline]
fn yuv_to_g(y: u8, u: u8, v: u8) -> u8 {
    clip_yuv(mulhi(y, 19077) - mulhi(u, 6419) - mulhi(v, 13320) + 8708)
}

#[inline]
fn yuv_to_b(y: u8, u: u8) -> u8 {
    clip_yuv(mulhi(y, 19077) + mulhi(u, 33050) - 17685)
}

/// Blits a `32x32` RGB8 tile onto an `RGBA8` canvas with edge clipping and `alpha = 0xFF`.
fn blit_tile_rgb_to_rgba(
    tile_rgb: &[u8],
    canvas_rgba: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    dst_x: u32,
    dst_y: u32,
) {
    let cw = frame_w.saturating_sub(dst_x).min(TILE_SIZE) as usize;
    let ch = frame_h.saturating_sub(dst_y).min(TILE_SIZE) as usize;
    let canvas_stride = (frame_w as usize) * 4;
    let tile_stride = (TILE_SIZE as usize) * 3;

    for row in 0..ch {
        let src_row = row * tile_stride;
        let dst_row = (dst_y as usize + row) * canvas_stride + (dst_x as usize) * 4;
        for col in 0..cw {
            let s = src_row + col * 3;
            let d = dst_row + col * 4;
            if s + 2 < tile_rgb.len() && d + 3 < canvas_rgba.len() {
                canvas_rgba[d] = tile_rgb[s];
                canvas_rgba[d + 1] = tile_rgb[s + 1];
                canvas_rgba[d + 2] = tile_rgb[s + 2];
                canvas_rgba[d + 3] = 0xFF;
            }
        }
    }
}

/// Bilinear 2x upscale of a `32x32` RGB8 tile to `64x64` RGB8.
fn upscale_32x32_to_64x64_bilinear(src_rgb: &[u8]) -> Vec<u8> {
    const SRC_W: usize = TILE_SIZE as usize;
    const DST_W: usize = SRC_W * 2;
    let mut out = vec![0u8; DST_W * DST_W * 3];

    for dy in 0..DST_W {
        // Map destination pixel center to source coordinate in fixed point (16 = 1.0).
        let sy_fp = (dy as i32) * 8 - 4;
        let sy0 = (sy_fp >> 4).clamp(0, (SRC_W - 1) as i32) as usize;
        let sy1 = (sy0 + 1).min(SRC_W - 1);
        let wy = if sy_fp <= 0 {
            0u32
        } else {
            (sy_fp & 15) as u32
        };
        let wy_inv = 16 - wy;

        for dx in 0..DST_W {
            let sx_fp = (dx as i32) * 8 - 4;
            let sx0 = (sx_fp >> 4).clamp(0, (SRC_W - 1) as i32) as usize;
            let sx1 = (sx0 + 1).min(SRC_W - 1);
            let wx = if sx_fp <= 0 {
                0u32
            } else {
                (sx_fp & 15) as u32
            };
            let wx_inv = 16 - wx;

            let p00 = (sy0 * SRC_W + sx0) * 3;
            let p10 = (sy0 * SRC_W + sx1) * 3;
            let p01 = (sy1 * SRC_W + sx0) * 3;
            let p11 = (sy1 * SRC_W + sx1) * 3;
            let dst = (dy * DST_W + dx) * 3;

            for c in 0..3 {
                let top = u32::from(src_rgb[p00 + c]) * wx_inv + u32::from(src_rgb[p10 + c]) * wx;
                let bot = u32::from(src_rgb[p01 + c]) * wx_inv + u32::from(src_rgb[p11 + c]) * wx;
                out[dst + c] = ((top * wy_inv + bot * wy + 128) >> 8) as u8;
            }
        }
    }
    out
}

fn blit_quadrant_64x64_to_rgba(
    upscaled_64: &[u8],
    src_origin: (u32, u32),
    canvas_rgba: &mut [u8],
    frame_dims: (u32, u32),
    dst_origin: (u32, u32),
) {
    let (src_x, src_y) = src_origin;
    let (frame_w, frame_h) = frame_dims;
    let (dst_x, dst_y) = dst_origin;
    let cw = frame_w.saturating_sub(dst_x).min(TILE_SIZE) as usize;
    let ch = frame_h.saturating_sub(dst_y).min(TILE_SIZE) as usize;
    let src_stride = (TILE_SIZE as usize) * 2 * 3;
    let dst_stride = (frame_w as usize) * 4;

    for row in 0..ch {
        let s_row = (src_y as usize + row) * src_stride + (src_x as usize) * 3;
        let d_row = (dst_y as usize + row) * dst_stride + (dst_x as usize) * 4;
        for col in 0..cw {
            let s = s_row + col * 3;
            let d = d_row + col * 4;
            if s + 2 < upscaled_64.len() && d + 3 < canvas_rgba.len() {
                canvas_rgba[d] = upscaled_64[s];
                canvas_rgba[d + 1] = upscaled_64[s + 1];
                canvas_rgba[d + 2] = upscaled_64[s + 2];
                canvas_rgba[d + 3] = 0xFF;
            }
        }
    }
}
