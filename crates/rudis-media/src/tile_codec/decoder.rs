//! `TileDecoder`: maintains an opaque `RGBA8` (`alpha = 0xFF`) reference canvas,
//! decodes `ZstdRgb`, `Vp8Tile`, `SolidFill`, `IndexedZstd`, `IndexedAa2Bit`,
//! and `IndexedPalette16Raw` payloads, applies `ScrollShift` (`0x03`) vertical
//! canvas shifts, bilinear 2x upscaling for `scale = 2` supertiles with
//! `is_full_res` tracking, clips edge tiles cleanly (e.g. the 16 px bottom row
//! of 1280x720), and generates batched `TileAck` + 3s keepalive packets.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::codecs::{
    decode_indexed_aa2bit_tile, decode_indexed_palette16_raw_tile, decode_indexed_zstd_tile,
    decode_solid_fill_tile, decode_vp8_tile_raw,
};
use super::protocol::{
    ACK_FLAG_HAS_SCROLL_SEQ, ACK_SCROLL_SEQ_MASK, MAX_ACK_ENTRIES_PER_PACKET, PACKET_TYPE_BATCH,
    PACKET_TYPE_SCROLL, ScrollShift, TILE_MAGIC, TILE_RGB_BYTES, TileAck, TileAckEntry, TileBatch,
    TileCodecError, TileCodecKind, decompress_zstd_tile, seq_gt,
};
use super::{MAX_TILE_PACKET_RECV, TILE_SIZE};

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
    applied_scroll_seq: u16,
    scroll_ack_pending: bool,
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
            applied_scroll_seq: 0,
            scroll_ack_pending: false,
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
        self.applied_scroll_seq = 0;
        self.scroll_ack_pending = false;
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

    /// Processes an incoming `TileBatch` (`0x01`) or `ScrollShift` (`0x03`) packet
    /// (`rudis.screen_tile.v1`).
    ///
    /// Returns `Ok(true)` if the canvas was updated, `Ok(false)` if all tiles were
    /// duplicates/stale out-of-order versions or a scroll arrived before epoch init,
    /// or `Err` on invalid/malicious packets.
    pub fn on_packet(&mut self, bytes: &[u8], _now: Instant) -> Result<bool, TileCodecError> {
        if bytes.len() > MAX_TILE_PACKET_RECV {
            return Err(TileCodecError::PacketTooLarge);
        }
        if bytes.len() < 3 {
            return Err(TileCodecError::Truncated);
        }
        if bytes[0..2] != TILE_MAGIC {
            return Err(TileCodecError::InvalidMagic);
        }
        match bytes[2] {
            PACKET_TYPE_BATCH => self.on_batch_packet(bytes),
            PACKET_TYPE_SCROLL => self.on_scroll_packet(bytes),
            other => Err(TileCodecError::InvalidPacketType(other)),
        }
    }

    fn on_batch_packet(&mut self, bytes: &[u8]) -> Result<bool, TileCodecError> {
        let batch = TileBatch::decode(bytes)?;

        if batch.stream_epoch < self.current_epoch {
            return Err(TileCodecError::StaleEpoch);
        }

        let batch_scroll_seq = u16::from(batch.flags >> 1);
        if batch.stream_epoch == self.current_epoch && batch_scroll_seq != self.applied_scroll_seq {
            return Ok(false);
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
                TileCodecKind::SolidFill => decode_solid_fill_tile(&entry.payload)?,
                TileCodecKind::IndexedZstd => decode_indexed_zstd_tile(&entry.payload)?,
                TileCodecKind::IndexedAa2Bit => decode_indexed_aa2bit_tile(&entry.payload)?,
                TileCodecKind::IndexedPalette16Raw => {
                    decode_indexed_palette16_raw_tile(&entry.payload)?
                }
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

    fn on_scroll_packet(&mut self, bytes: &[u8]) -> Result<bool, TileCodecError> {
        let scroll = ScrollShift::decode(bytes)?;

        if scroll.stream_epoch < self.current_epoch {
            return Err(TileCodecError::StaleEpoch);
        }
        if scroll.stream_epoch > self.current_epoch || self.frame_w == 0 || self.frame_h == 0 {
            return Ok(false);
        }

        let scroll_seq = scroll.reserved;
        if scroll_seq != 0 {
            if scroll_seq <= self.applied_scroll_seq {
                // Duplicate or already-applied ScrollShift: avoid double-shift, re-ACK.
                self.scroll_ack_pending = true;
                return Ok(false);
            }
            if scroll_seq != self.applied_scroll_seq.saturating_add(1) {
                // Out-of-order scroll after a dropped earlier ScrollShift: do not apply.
                self.scroll_ack_pending = true;
                return Ok(false);
            }
        }

        let abs_dy = u32::from(scroll.dy.unsigned_abs());
        if abs_dy == 0 || abs_dy >= self.frame_h {
            return Err(TileCodecError::InvalidPayload);
        }

        let Some(row_bytes) = (self.frame_w as usize).checked_mul(4) else {
            return Err(TileCodecError::InvalidGeometry);
        };
        let Some(total_bytes) = (self.frame_h as usize).checked_mul(row_bytes) else {
            return Err(TileCodecError::InvalidGeometry);
        };
        let Some(shift_bytes) = (abs_dy as usize).checked_mul(row_bytes) else {
            return Err(TileCodecError::InvalidPayload);
        };
        if total_bytes > self.canvas_rgba.len() || shift_bytes >= total_bytes {
            return Err(TileCodecError::InvalidPayload);
        }

        if scroll.dy < 0 {
            self.canvas_rgba.copy_within(shift_bytes..total_bytes, 0);
        } else {
            let copy_len = total_bytes.saturating_sub(shift_bytes);
            self.canvas_rgba.copy_within(0..copy_len, shift_bytes);
        }

        let tile_size_i16 = TILE_SIZE as i16;
        if scroll.dy % tile_size_i16 == 0 {
            let shift_tiles = (abs_dy / TILE_SIZE) as usize;
            let cols = self.cols as usize;
            let rows = self.rows as usize;
            let mut new_states = vec![DecodedTileState::default(); self.tile_states.len()];

            if scroll.dy < 0 {
                let valid_y_end = self.frame_h.saturating_sub(abs_dy);
                for dst_ty in 0..rows {
                    let dst_y_end = ((dst_ty as u32).saturating_add(1).saturating_mul(TILE_SIZE))
                        .min(self.frame_h);
                    let src_ty = dst_ty.saturating_add(shift_tiles);
                    if dst_y_end <= valid_y_end && src_ty < rows {
                        let dst_start = dst_ty.saturating_mul(cols);
                        let src_start = src_ty.saturating_mul(cols);
                        if dst_start.saturating_add(cols) <= new_states.len()
                            && src_start.saturating_add(cols) <= self.tile_states.len()
                        {
                            new_states[dst_start..dst_start + cols]
                                .copy_from_slice(&self.tile_states[src_start..src_start + cols]);
                        }
                    }
                }
            } else {
                for dst_ty in shift_tiles..rows {
                    let src_ty = dst_ty.saturating_sub(shift_tiles);
                    let dst_start = dst_ty.saturating_mul(cols);
                    let src_start = src_ty.saturating_mul(cols);
                    if dst_start.saturating_add(cols) <= new_states.len()
                        && src_start.saturating_add(cols) <= self.tile_states.len()
                    {
                        new_states[dst_start..dst_start + cols]
                            .copy_from_slice(&self.tile_states[src_start..src_start + cols]);
                    }
                }
            }
            self.tile_states = new_states;

            // Keep pending ACKs aligned with the shifted tile grid.
            let mut shifted_acks = BTreeMap::new();
            let old_acks = std::mem::take(&mut self.pending_acks);
            let valid_y_end = self.frame_h.saturating_sub(abs_dy);
            for (old_idx, val) in old_acks {
                if cols == 0 {
                    break;
                }
                let old_ty = usize::from(old_idx) / cols;
                let old_tx = usize::from(old_idx) % cols;
                let new_ty_opt = if scroll.dy < 0 {
                    old_ty.checked_sub(shift_tiles).filter(|&dst_ty| {
                        let dst_y_end =
                            ((dst_ty as u32).saturating_add(1).saturating_mul(TILE_SIZE))
                                .min(self.frame_h);
                        dst_y_end <= valid_y_end
                    })
                } else {
                    old_ty
                        .checked_add(shift_tiles)
                        .filter(|&dst_ty| dst_ty < rows)
                };
                if let Some(new_ty) = new_ty_opt {
                    let new_idx = new_ty.saturating_mul(cols).saturating_add(old_tx);
                    if new_idx < self.tile_states.len()
                        && let Ok(idx_u16) = u16::try_from(new_idx)
                    {
                        shifted_acks.insert(idx_u16, val);
                    }
                }
            }
            self.pending_acks = shifted_acks;
        } else {
            for st in &mut self.tile_states {
                *st = DecodedTileState::default();
            }
            self.pending_acks.clear();
        }

        if scroll_seq != 0 {
            self.applied_scroll_seq = scroll_seq;
            self.scroll_ack_pending = true;
        }

        Ok(true)
    }

    /// Returns an encoded `TileAck` when either:
    /// - A `ScrollShift` acknowledgement is pending (flushed immediately),
    /// - Pending tile ACKs are ready to flush (`150-250 ms` cadence), or
    /// - The `3 s` keepalive interval elapsed on a still screen (`ack_count = 0`).
    pub fn take_pending_ack(&mut self, now: Instant) -> Option<Vec<u8>> {
        let ack_flags = if self.applied_scroll_seq > 0 {
            ACK_FLAG_HAS_SCROLL_SEQ | ((self.applied_scroll_seq as u8) & ACK_SCROLL_SEQ_MASK)
        } else {
            0
        };

        if self.scroll_ack_pending || !self.pending_acks.is_empty() {
            let due = self.scroll_ack_pending
                || self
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

            self.scroll_ack_pending = false;
            self.last_ack_sent_at = Some(now);
            let ack = TileAck {
                stream_epoch: self.current_epoch,
                flags: ack_flags,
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
                flags: ack_flags,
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
        self.applied_scroll_seq = 0;
        self.scroll_ack_pending = false;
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
