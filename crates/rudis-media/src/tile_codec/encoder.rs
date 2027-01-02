//! `TileEncoder`: zero-overhead-on-normal screen-share tile encoder with shared
//! downscale + `(tile_idx, tile_ver, scale)` cache for up to 8 subscribers,
//! batch-level zstd packing (`BATCH_FLAG_ZSTD_BODY`), `ScrollShift` (`0x03`)
//! vertical scroll detection, `SolidFill`-first + `edge_energy * center_weight + age`
//! priority scheduling, `±2 LSB` dirty-tile deadband, `64x64` supertiles under motion,
//! and a speech-adaptive token-bucket pacer.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use uuid::Uuid;

#[cfg(test)]
use super::codecs::encode_best_tile_legacy;
use super::codecs::{EncodedTile, encode_best_tile_with_compressor};
use super::frame_ops::{
    analyze_tile_rgb, center_weight, copy_tile_rgb, detect_vertical_scroll, downscale_rgba_to_rgb,
    extract_supertile_rgb_64x64_to_32x32, extract_tile_rgb_32x32, is_row_invalidated_by_scroll,
    scroll_source_tile_rows, tile_differs_rgb,
};
use super::protocol::{
    ACK_FLAG_HAS_SCROLL_SEQ, ACK_SCROLL_SEQ_MASK, BATCH_ENTRY_HEADER_LEN, BATCH_FLAG_ZSTD_BODY,
    BATCH_HEADER_LEN, BatchPackState, SCROLL_PACKET_LEN, SOLID_FILL_BYTES, ScrollShift,
    TILE_RGB_BYTES, TileAck, TileBatch, TileCodecError, TileEntry, ZSTD_COMPRESSION_LEVEL,
    compress_zstd_with, seq_gt, write_batch_header,
};
use super::{
    MAX_BUDGET_KBPS, MAX_SUBSCRIBER_H, MAX_SUBSCRIBER_W, MAX_SUBSCRIBERS, MAX_TILE_PACKET_SEND,
    MIN_BUDGET_KBPS, MIN_SUBSCRIBER_H, MIN_SUBSCRIBER_W, TILE_SIZE,
};

const SUBSCRIBER_TIMEOUT: Duration = Duration::from_secs(10);
const RETRANSMIT_COOLDOWN: Duration = Duration::from_millis(600);
const SUPERTILE_DIRTY_PCT: usize = 35;
const COARSE_PASS_MIN_TILES: usize = 64;
const COARSE_PASS_UNACKED_PCT: usize = 20;
#[cfg(test)]
const LEGACY_VP8_QUALITY: u8 = 45;
const VP8_QUALITY_SCALE2_COARSE: u8 = 20;
const VP8_QUALITY_SCALE2: u8 = 26;
const VP8_QUALITY_SCALE1: u8 = 42;
const DIRTY_DEADBAND_LSB: u8 = 2;
const AGE_BONUS_PER_SEC: f32 = 40.0;
const MAX_PENDING_SCROLLS: usize = 8;
const MAX_SCROLL_SEQ_PER_EPOCH: u16 = ACK_SCROLL_SEQ_MASK as u16;
const MAX_SCROLL_RETRANSMITS: u8 = 4;
const MAX_BUCKET_BURST_BYTES: f64 = (MAX_TILE_PACKET_SEND as f64) * 1.25;
/// Maximum per-epoch tile version span from initial version `1` before triggering
/// a clean `stream_epoch` rollover. Keeping all tile versions strictly inside
/// `1..=MAX_EPOCH_VERSION_SPAN` (`< 0x8000`) prevents RFC-1982 wraparound / rollback
/// between rapidly updating and static tiles within a supertile.
const MAX_EPOCH_VERSION_SPAN: u16 = 0x4000;

/// Clamped parameters from a viewer's `WantScreenTiles` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileSubscriberParams {
    pub max_w: u16,
    pub max_h: u16,
    pub budget_kbps: u16,
}

impl Default for TileSubscriberParams {
    fn default() -> Self {
        Self {
            max_w: 1280,
            max_h: 720,
            budget_kbps: 60,
        }
    }
}

impl TileSubscriberParams {
    /// Clamps parameters to the spec bounds (`max_w ∈ [160, 1920]`, `max_h ∈ [90, 1080]`,
    /// `budget_kbps ∈ [20, 120]`).
    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            max_w: self.max_w.clamp(MIN_SUBSCRIBER_W, MAX_SUBSCRIBER_W),
            max_h: self.max_h.clamp(MIN_SUBSCRIBER_H, MAX_SUBSCRIBER_H),
            budget_kbps: self.budget_kbps.clamp(MIN_BUDGET_KBPS, MAX_BUDGET_KBPS),
        }
    }
}

/// Adaptive speech-aware tile bitrate budget (`38-45 kbps` during speech, `55-65 kbps` in silence).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeechBudgetState {
    pub speech_active_kbps: u16,
    pub speech_idle_kbps: u16,
}

impl Default for SpeechBudgetState {
    fn default() -> Self {
        Self {
            speech_active_kbps: 40,
            speech_idle_kbps: 60,
        }
    }
}

impl SpeechBudgetState {
    /// Computes effective bitrate cap for a subscriber given whether speech is active.
    #[must_use]
    pub fn effective_kbps(&self, speech_active: bool, subscriber_budget_kbps: u16) -> u16 {
        let speech_cap = if speech_active {
            self.speech_active_kbps.clamp(38, 45)
        } else {
            self.speech_idle_kbps.clamp(55, 65)
        };
        subscriber_budget_kbps
            .clamp(MIN_BUDGET_KBPS, MAX_BUDGET_KBPS)
            .min(speech_cap)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SubscriberTileState {
    has_acked: bool,
    acked_ver: u16,
    acked_full_res: bool,
    last_sent_ver: u16,
    last_sent_scale: u8,
    last_sent_at: Option<Instant>,
}

impl SubscriberTileState {
    /// Returns the tile version to place on the wire for a `scale = 1` send.
    ///
    /// When a `scale = 2` supertile previously advanced this subscriber's decoded
    /// version above `cur_ver` (without mutating the shared `tile_versions`),
    /// sending `max(cur_ver, acked_ver, last_sent_ver)` ensures `TileDecoder`
    /// accepts the `scale = 1` refinement (`tile_ver == decoded_ver && !is_full_res`)
    /// or fresh decode instead of dropping it as stale under RFC-1982.
    fn scale1_wire_ver(&self, cur_ver: u16) -> u16 {
        let mut ver = cur_ver;
        if self.has_acked && seq_gt(self.acked_ver, ver) {
            ver = self.acked_ver;
        }
        if self.last_sent_at.is_some() && seq_gt(self.last_sent_ver, ver) {
            ver = self.last_sent_ver;
        }
        ver
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingScroll {
    seq: u16,
    dy: i16,
    last_sent_at: Option<Instant>,
    attempts: u8,
}

#[derive(Debug, Clone)]
struct SubscriberState {
    params: TileSubscriberParams,
    last_ack_at: Instant,
    last_refill_at: Instant,
    tokens_bytes: f64,
    cursor_idx: usize,
    has_sent_in_epoch: bool,
    next_scroll_seq: u16,
    acked_scroll_seq: u16,
    pending_scrolls: VecDeque<PendingScroll>,
    tiles: Vec<SubscriberTileState>,
}

/// Screen-share tile encoder shared across up to `MAX_SUBSCRIBERS` (8) low-bandwidth viewers.
pub struct TileEncoder {
    speech_budget: SpeechBudgetState,
    stream_epoch: u32,
    frame_w: u32,
    frame_h: u32,
    cols: u32,
    rows: u32,
    current_rgb: Vec<u8>,
    prev_rgb: Vec<u8>,
    tile_versions: Vec<u16>,
    tile_is_solid: Vec<bool>,
    tile_edge_energy: Vec<f32>,
    tile_dirty_at: Vec<Option<Instant>>,
    supertile_active: bool,
    subscribers: BTreeMap<Uuid, SubscriberState>,
    encoded_cache: HashMap<(u16, u16, u8, u8), EncodedTile>,
    cache_hits: u64,
    cache_misses: u64,
    scratch_tile_rgb: Vec<u8>,
    zstd_compressor: Option<zstd::bulk::Compressor<'static>>,
    #[cfg(test)]
    legacy_codecs_only: bool,
    #[cfg(test)]
    scroll_enabled: bool,
}

impl Default for TileEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl TileEncoder {
    /// Creates an idle encoder with zero allocated frame buffers.
    #[must_use]
    pub fn new() -> Self {
        Self::with_speech_budget(SpeechBudgetState::default())
    }

    /// Creates an idle encoder with custom speech-adaptive bitrate targets.
    #[must_use]
    pub fn with_speech_budget(speech_budget: SpeechBudgetState) -> Self {
        Self {
            speech_budget,
            stream_epoch: 0,
            frame_w: 0,
            frame_h: 0,
            cols: 0,
            rows: 0,
            current_rgb: Vec::new(),
            prev_rgb: Vec::new(),
            tile_versions: Vec::new(),
            tile_is_solid: Vec::new(),
            tile_edge_energy: Vec::new(),
            tile_dirty_at: Vec::new(),
            supertile_active: false,
            subscribers: BTreeMap::new(),
            encoded_cache: HashMap::new(),
            cache_hits: 0,
            cache_misses: 0,
            scratch_tile_rgb: Vec::new(),
            zstd_compressor: None,
            #[cfg(test)]
            legacy_codecs_only: false,
            #[cfg(test)]
            scroll_enabled: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_legacy_codecs_only(&mut self, legacy: bool) {
        self.legacy_codecs_only = legacy;
        self.encoded_cache.clear();
    }

    #[cfg(test)]
    pub(crate) fn set_scroll_enabled(&mut self, enabled: bool) {
        self.scroll_enabled = enabled;
    }

    fn use_legacy_mode(&self) -> bool {
        #[cfg(test)]
        {
            self.legacy_codecs_only
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn is_scroll_enabled(&self) -> bool {
        #[cfg(test)]
        {
            !self.legacy_codecs_only && self.scroll_enabled
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    /// Returns `true` if at least one low-bandwidth subscriber is active.
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        !self.subscribers.is_empty()
    }

    /// Number of active subscribers (capped at [`MAX_SUBSCRIBERS`]).
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    /// Current monotonic `stream_epoch` (0 only before any frame has ever been encoded).
    #[must_use]
    pub fn stream_epoch(&self) -> u32 {
        self.stream_epoch
    }

    /// Total hits in the shared `(tile_idx, tile_ver, scale)` cache.
    #[must_use]
    pub fn cache_hits(&self) -> u64 {
        self.cache_hits
    }

    /// Total misses (actual tile encodes) in the shared cache.
    #[must_use]
    pub fn cache_misses(&self) -> u64 {
        self.cache_misses
    }

    /// Registers or updates a subscriber (`WantScreenTiles`).
    pub fn on_want_tiles(
        &mut self,
        subscriber_id: Uuid,
        params: TileSubscriberParams,
        now: Instant,
    ) {
        self.prune_expired(now);
        let clamped = params.clamped();
        if let Some(sub) = self.subscribers.get_mut(&subscriber_id) {
            sub.params = clamped;
            sub.last_ack_at = now;
            return;
        }
        if self.subscribers.len() >= MAX_SUBSCRIBERS {
            return;
        }
        let tile_count = self.tile_versions.len();
        self.subscribers.insert(
            subscriber_id,
            SubscriberState {
                params: clamped,
                last_ack_at: now,
                last_refill_at: now,
                tokens_bytes: 0.0,
                cursor_idx: 0,
                has_sent_in_epoch: false,
                next_scroll_seq: 0,
                acked_scroll_seq: 0,
                pending_scrolls: VecDeque::new(),
                tiles: vec![SubscriberTileState::default(); tile_count],
            },
        );
    }

    /// Removes a subscriber (`StopScreenTiles`).
    ///
    /// When the last subscriber leaves, all frame buffers are released while
    /// preserving the monotonic `stream_epoch`.
    pub fn on_stop_tiles(&mut self, subscriber_id: Uuid) {
        self.subscribers.remove(&subscriber_id);
        if self.subscribers.is_empty() {
            self.release_buffers();
        }
    }

    /// Processes an incoming `TileAck` (or keepalive `ack_count = 0`) from a subscriber.
    pub fn on_tile_ack(&mut self, subscriber_id: Uuid, ack_bytes: &[u8], now: Instant) {
        let Ok(ack) = TileAck::decode(ack_bytes) else {
            return;
        };
        let Some(sub) = self.subscribers.get_mut(&subscriber_id) else {
            return;
        };
        // Any valid TileAck (including keepalive with ack_count == 0) refreshes liveness.
        sub.last_ack_at = now;

        if ack.stream_epoch != self.stream_epoch || self.stream_epoch == 0 {
            return;
        }

        let ack_scroll_seq = if (ack.flags & ACK_FLAG_HAS_SCROLL_SEQ) != 0 {
            let seq = u16::from(ack.flags & ACK_SCROLL_SEQ_MASK);
            if seq > sub.acked_scroll_seq && seq <= sub.next_scroll_seq {
                sub.acked_scroll_seq = seq;
                while sub.pending_scrolls.front().is_some_and(|s| s.seq <= seq) {
                    sub.pending_scrolls.pop_front();
                }
            }
            seq
        } else {
            0
        };

        // Ignore tile ACKs from an older scroll coordinate grid so shifted tiles
        // are never falsely marked acknowledged.
        if !sub.pending_scrolls.is_empty() || ack_scroll_seq != sub.next_scroll_seq {
            return;
        }

        for entry in ack.entries {
            let idx = usize::from(entry.tile_idx);
            if let Some(st) = sub.tiles.get_mut(idx) {
                // Reject forged or out-of-range ACKs for versions never sent to this
                // subscriber so a single peer cannot advance global tile versions or
                // trigger an epoch rollover for other subscribers. Within an epoch all
                // valid versions are strictly in `1..=MAX_EPOCH_VERSION_SPAN`.
                if st.last_sent_at.is_none()
                    || entry.tile_ver == 0
                    || entry.tile_ver > st.last_sent_ver
                {
                    continue;
                }
                if !st.has_acked || seq_gt(entry.tile_ver, st.acked_ver) {
                    st.has_acked = true;
                    st.acked_ver = entry.tile_ver;
                    st.acked_full_res = entry.res_flag == 1;
                } else if entry.tile_ver == st.acked_ver && entry.res_flag == 1 {
                    st.acked_full_res = true;
                }
            }
        }
    }

    /// Pushes a new captured screen frame in RGBA8.
    ///
    /// **Zero Degradation on Normal:** returns immediately with zero allocations and
    /// zero downscaling when `has_subscribers() == false`.
    pub fn push_frame_rgba(&mut self, rgba: &[u8], w: u32, h: u32, now: Instant) {
        if self.subscribers.is_empty() {
            return;
        }
        self.prune_expired(now);
        if self.subscribers.is_empty() {
            return;
        }
        if w == 0 || h == 0 {
            return;
        }
        let expected_rgba = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if rgba.len() < expected_rgba {
            return;
        }

        let (target_w, target_h) = self.compute_target_dimensions(w, h);
        let target_cols = target_w.div_ceil(TILE_SIZE);
        let target_rows = target_h.div_ceil(TILE_SIZE);
        let tile_count = (target_cols as usize).saturating_mul(target_rows as usize);

        let geometry_changed =
            self.frame_w != target_w || self.frame_h != target_h || self.stream_epoch == 0;
        let had_prev_frame = !self.prev_rgb.is_empty() && !geometry_changed;

        if geometry_changed {
            self.advance_epoch(target_w, target_h, target_cols, target_rows, tile_count);
        }

        downscale_rgba_to_rgb(rgba, w, h, target_w, target_h, &mut self.current_rgb);

        if had_prev_frame {
            let scroll_dy_px = if self.is_scroll_enabled() {
                detect_vertical_scroll(
                    &self.prev_rgb,
                    &self.current_rgb,
                    self.frame_w,
                    self.frame_h,
                )
            } else {
                None
            };

            let scroll_overflow = scroll_dy_px.is_some()
                && self.subscribers.values().any(|sub| {
                    sub.has_sent_in_epoch
                        && (sub.pending_scrolls.len() >= MAX_PENDING_SCROLLS
                            || sub.next_scroll_seq >= MAX_SCROLL_SEQ_PER_EPOCH)
                });

            if scroll_overflow {
                self.advance_epoch(target_w, target_h, target_cols, target_rows, tile_count);
                self.sync_full_prev_and_metrics(now);
            } else {
                if let Some(dy_px) = scroll_dy_px {
                    self.apply_scroll_shift(dy_px);
                }

                let deadband = if self.use_legacy_mode() {
                    0
                } else {
                    DIRTY_DEADBAND_LSB
                };

                let mut dirty_count = 0usize;
                let mut version_rollover = false;
                for ty in 0..self.rows {
                    let row_forced_dirty =
                        is_row_invalidated_by_scroll(ty, self.frame_h, scroll_dy_px);
                    for tx in 0..self.cols {
                        let idx = (ty * self.cols + tx) as usize;
                        let differs = row_forced_dirty
                            || tile_differs_rgb(
                                &self.current_rgb,
                                &self.prev_rgb,
                                self.frame_w,
                                self.frame_h,
                                tx,
                                ty,
                                deadband,
                            );
                        if differs {
                            dirty_count += 1;
                            self.invalidate_supertile_cache(tx, ty);
                            if let Some(cur_ver) = self.tile_versions.get(idx).copied() {
                                let mut base_ver = cur_ver;
                                for sub in self.subscribers.values() {
                                    if let Some(st) = sub.tiles.get(idx) {
                                        let sub_ver = st.scale1_wire_ver(cur_ver);
                                        if seq_gt(sub_ver, base_ver) {
                                            base_ver = sub_ver;
                                        }
                                    }
                                }
                                let next_ver = base_ver.wrapping_add(1);
                                if next_ver.wrapping_sub(1) >= MAX_EPOCH_VERSION_SPAN {
                                    version_rollover = true;
                                }
                                if let Some(ver) = self.tile_versions.get_mut(idx) {
                                    *ver = next_ver;
                                }
                            }
                            copy_tile_rgb(
                                &self.current_rgb,
                                &mut self.prev_rgb,
                                self.frame_w,
                                self.frame_h,
                                tx,
                                ty,
                            );
                            let (is_solid, edge_energy) = analyze_tile_rgb(
                                &self.current_rgb,
                                self.frame_w,
                                self.frame_h,
                                tx,
                                ty,
                            );
                            if let Some(s) = self.tile_is_solid.get_mut(idx) {
                                *s = is_solid;
                            }
                            if let Some(e) = self.tile_edge_energy.get_mut(idx) {
                                *e = edge_energy;
                            }
                            if let Some(t) = self.tile_dirty_at.get_mut(idx) {
                                *t = Some(now);
                            }
                        }
                    }
                }
                if version_rollover {
                    self.advance_epoch(target_w, target_h, target_cols, target_rows, tile_count);
                    self.sync_full_prev_and_metrics(now);
                } else {
                    self.supertile_active = dirty_count.saturating_mul(100)
                        > tile_count.saturating_mul(SUPERTILE_DIRTY_PCT);
                }
            }
        } else {
            self.supertile_active = false;
            self.sync_full_prev_and_metrics(now);
        }

        // Bound cache size so stale versions don't accumulate unboundedly.
        if self.encoded_cache.len() > tile_count.saturating_mul(4).max(256) {
            let versions = &self.tile_versions;
            self.encoded_cache.retain(|&(tidx, tver, _, _), _| {
                versions.get(usize::from(tidx)).copied() == Some(tver)
            });
        }
    }

    /// Generates paced outgoing `ScrollShift` (12 B) and `TileBatch` (`<= 1200 B`) packets
    /// for all active subscribers.
    pub fn poll_outgoing_packets(
        &mut self,
        speech_active: bool,
        now: Instant,
    ) -> Vec<(Uuid, Vec<u8>)> {
        self.prune_expired(now);
        if self.subscribers.is_empty() || self.frame_w == 0 || self.frame_h == 0 {
            return Vec::new();
        }

        let needs_epoch_resync = self.subscribers.values().any(|sub| {
            sub.pending_scrolls.front().is_some_and(|front| {
                front.attempts >= MAX_SCROLL_RETRANSMITS
                    && !front
                        .last_sent_at
                        .is_some_and(|t| now.saturating_duration_since(t) < RETRANSMIT_COOLDOWN)
            })
        });
        if needs_epoch_resync {
            let tile_count = self.tile_versions.len();
            self.advance_epoch(self.frame_w, self.frame_h, self.cols, self.rows, tile_count);
            self.sync_full_prev_and_metrics(now);
        }

        let sub_ids: Vec<Uuid> = self.subscribers.keys().copied().collect();
        let mut outgoing = Vec::new();

        for sub_id in sub_ids {
            let Some(sub) = self.subscribers.get_mut(&sub_id) else {
                continue;
            };
            let kbps = self
                .speech_budget
                .effective_kbps(speech_active, sub.params.budget_kbps);
            let bytes_per_sec = f64::from(kbps) * 1000.0 / 8.0;
            let dt = now
                .saturating_duration_since(sub.last_refill_at)
                .as_secs_f64();
            sub.tokens_bytes = (sub.tokens_bytes + dt * bytes_per_sec).min(MAX_BUCKET_BURST_BYTES);
            sub.last_refill_at = now;

            // Send queued 12-byte ScrollShift commands one-by-one with ACK/retransmit
            // BEFORE any TileBatches so a lost or reordered ScrollShift never corrupts
            // the viewer canvas.
            if let Some(front) = sub.pending_scrolls.front_mut() {
                let waiting_cooldown = front
                    .last_sent_at
                    .is_some_and(|t| now.saturating_duration_since(t) < RETRANSMIT_COOLDOWN);
                if !waiting_cooldown && sub.tokens_bytes >= SCROLL_PACKET_LEN as f64 {
                    let scroll = ScrollShift {
                        stream_epoch: self.stream_epoch,
                        dy: front.dy,
                        flags: 0,
                        reserved: front.seq,
                    };
                    if let Ok(pkt) = scroll.encode() {
                        front.last_sent_at = Some(now);
                        front.attempts = front.attempts.saturating_add(1);
                        sub.tokens_bytes = (sub.tokens_bytes - pkt.len() as f64).max(0.0);
                        outgoing.push((sub_id, pkt));
                    }
                }
                continue;
            }

            // Emit packets while enough token budget exists for at least one tile.
            let min_tile_packet = BATCH_HEADER_LEN + BATCH_ENTRY_HEADER_LEN + SOLID_FILL_BYTES;
            let mut emitted_for_sub = 0usize;
            while emitted_for_sub < 2 {
                let avail_bytes = self
                    .subscribers
                    .get(&sub_id)
                    .map_or(0, |s| s.tokens_bytes.floor().max(0.0) as usize);
                if avail_bytes < min_tile_packet {
                    break;
                }
                let budget_limit = avail_bytes.min(MAX_TILE_PACKET_SEND);
                let Some(pkt) = self.build_batch_for_subscriber(sub_id, budget_limit, now) else {
                    break;
                };
                let pkt_len = pkt.len();
                if let Some(s) = self.subscribers.get_mut(&sub_id) {
                    s.tokens_bytes = (s.tokens_bytes - pkt_len as f64).max(0.0);
                    s.has_sent_in_epoch = true;
                }
                outgoing.push((sub_id, pkt));
                emitted_for_sub += 1;
            }
        }

        outgoing
    }

    fn apply_scroll_shift(&mut self, dy_px: i16) {
        let abs_dy = u32::from(dy_px.unsigned_abs());
        if abs_dy == 0 || abs_dy >= self.frame_h {
            return;
        }

        let row_bytes = (self.frame_w as usize).saturating_mul(3);
        let total_bytes = (self.frame_h as usize).saturating_mul(row_bytes);
        let shift_bytes = (abs_dy as usize).saturating_mul(row_bytes);
        if total_bytes <= self.prev_rgb.len() && shift_bytes < total_bytes {
            if dy_px < 0 {
                self.prev_rgb.copy_within(shift_bytes..total_bytes, 0);
            } else {
                let copy_len = total_bytes.saturating_sub(shift_bytes);
                self.prev_rgb.copy_within(0..copy_len, shift_bytes);
            }
        }

        let cols = self.cols as usize;
        let rows = self.rows as usize;

        let tile_count = self.tile_versions.len();
        let old_versions = self.tile_versions.clone();
        let mut new_versions = self.tile_versions.clone();
        let mut new_solid = vec![false; tile_count];
        let mut new_energy = vec![0.0f32; tile_count];
        let mut new_dirty_at = vec![None; tile_count];

        for dst_ty in 0..rows {
            if let Some((src_first, src_last)) =
                scroll_source_tile_rows(dst_ty, rows, self.frame_h, dy_px)
            {
                let d0 = dst_ty.saturating_mul(cols);
                if src_first == src_last {
                    let s0 = src_first.saturating_mul(cols);
                    if d0 + cols <= tile_count && s0 + cols <= tile_count {
                        new_versions[d0..d0 + cols].copy_from_slice(&old_versions[s0..s0 + cols]);
                        new_solid[d0..d0 + cols]
                            .copy_from_slice(&self.tile_is_solid[s0..s0 + cols]);
                        new_energy[d0..d0 + cols]
                            .copy_from_slice(&self.tile_edge_energy[s0..s0 + cols]);
                        new_dirty_at[d0..d0 + cols]
                            .copy_from_slice(&self.tile_dirty_at[s0..s0 + cols]);
                    }
                } else {
                    let sa0 = src_first.saturating_mul(cols);
                    let sb0 = src_last.saturating_mul(cols);
                    if d0 + cols <= tile_count && sb0 + cols <= tile_count {
                        for tx in 0..cols {
                            let d = d0 + tx;
                            let sa = sa0 + tx;
                            let sb = sb0 + tx;
                            let va = old_versions[sa];
                            let vb = old_versions[sb];
                            new_versions[d] = if seq_gt(va, vb) { va } else { vb };
                            new_solid[d] = false;
                            new_energy[d] =
                                self.tile_edge_energy[sa].max(self.tile_edge_energy[sb]);
                            new_dirty_at[d] = match (self.tile_dirty_at[sa], self.tile_dirty_at[sb])
                            {
                                (Some(a), Some(b)) => Some(a.min(b)),
                                (Some(a), None) => Some(a),
                                (None, Some(b)) => Some(b),
                                (None, None) => None,
                            };
                        }
                    }
                }
            }
        }

        self.tile_versions = new_versions;
        self.tile_is_solid = new_solid;
        self.tile_edge_energy = new_energy;
        self.tile_dirty_at = new_dirty_at;
        self.encoded_cache.clear();

        for sub in self.subscribers.values_mut() {
            let mut new_tiles = vec![SubscriberTileState::default(); tile_count];
            for dst_ty in 0..rows {
                if let Some((src_first, src_last)) =
                    scroll_source_tile_rows(dst_ty, rows, self.frame_h, dy_px)
                {
                    let d0 = dst_ty.saturating_mul(cols);
                    if src_first == src_last {
                        let s0 = src_first.saturating_mul(cols);
                        if d0 + cols <= tile_count && s0 + cols <= sub.tiles.len() {
                            new_tiles[d0..d0 + cols].copy_from_slice(&sub.tiles[s0..s0 + cols]);
                        }
                    } else {
                        let sa0 = src_first.saturating_mul(cols);
                        let sb0 = src_last.saturating_mul(cols);
                        if d0 + cols <= tile_count && sb0 + cols <= sub.tiles.len() {
                            for tx in 0..cols {
                                let d = d0 + tx;
                                let sa = sa0 + tx;
                                let sb = sb0 + tx;
                                let st_a = sub.tiles[sa];
                                let st_b = sub.tiles[sb];
                                let a_ok =
                                    st_a.has_acked && !seq_gt(old_versions[sa], st_a.acked_ver);
                                let b_ok =
                                    st_b.has_acked && !seq_gt(old_versions[sb], st_b.acked_ver);
                                if a_ok && b_ok {
                                    new_tiles[d] = SubscriberTileState {
                                        has_acked: true,
                                        acked_ver: self.tile_versions[d],
                                        acked_full_res: st_a.acked_full_res && st_b.acked_full_res,
                                        last_sent_ver: 0,
                                        last_sent_scale: 0,
                                        last_sent_at: None,
                                    };
                                }
                            }
                        }
                    }
                }
            }
            sub.tiles = new_tiles;
            if sub.has_sent_in_epoch {
                sub.next_scroll_seq = sub.next_scroll_seq.saturating_add(1);
                sub.pending_scrolls.push_back(PendingScroll {
                    seq: sub.next_scroll_seq,
                    dy: dy_px,
                    last_sent_at: None,
                    attempts: 0,
                });
            }
        }
    }

    fn sync_full_prev_and_metrics(&mut self, now: Instant) {
        self.prev_rgb.clear();
        self.prev_rgb.extend_from_slice(&self.current_rgb);
        for ty in 0..self.rows {
            for tx in 0..self.cols {
                let idx = (ty * self.cols + tx) as usize;
                let (is_solid, edge_energy) =
                    analyze_tile_rgb(&self.current_rgb, self.frame_w, self.frame_h, tx, ty);
                if let Some(s) = self.tile_is_solid.get_mut(idx) {
                    *s = is_solid;
                }
                if let Some(e) = self.tile_edge_energy.get_mut(idx) {
                    *e = edge_energy;
                }
                if let Some(t) = self.tile_dirty_at.get_mut(idx) {
                    *t = Some(now);
                }
            }
        }
    }

    fn build_batch_for_subscriber(
        &mut self,
        sub_id: Uuid,
        budget_limit: usize,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let tile_count = self.tile_versions.len();
        if tile_count == 0 {
            return None;
        }

        if self.supertile_active {
            return self.build_supertile_batch(sub_id, budget_limit, now, false);
        }

        if self.subscriber_needs_coarse_pass(sub_id) {
            return self.build_supertile_batch(sub_id, budget_limit, now, true);
        }

        if self.use_legacy_mode() {
            return self.build_legacy_scale1_batch(sub_id, budget_limit, now);
        }

        self.build_prioritized_zstd_batch(sub_id, budget_limit, now)
    }

    fn subscriber_needs_coarse_pass(&self, sub_id: Uuid) -> bool {
        if self.use_legacy_mode() {
            return false;
        }
        let tile_count = self.tile_versions.len();
        if tile_count < COARSE_PASS_MIN_TILES {
            return false;
        }
        let Some(sub) = self.subscribers.get(&sub_id) else {
            return false;
        };
        let unacked = sub.tiles.iter().filter(|st| !st.has_acked).count();
        if unacked.saturating_mul(100) <= tile_count.saturating_mul(COARSE_PASS_UNACKED_PCT) {
            return false;
        }
        sub.tiles
            .iter()
            .any(|st| !st.has_acked && st.last_sent_at.is_none())
    }

    fn supertile_is_solid(&self, bx: u32, by: u32) -> bool {
        let mut ref_rgb: Option<[u8; 3]> = None;
        for dy in 0..2 {
            let cy = by + dy;
            if cy >= self.rows {
                continue;
            }
            for dx in 0..2 {
                let cx = bx + dx;
                if cx >= self.cols {
                    continue;
                }
                let cidx = (cy * self.cols + cx) as usize;
                if !self.tile_is_solid.get(cidx).copied().unwrap_or(false) {
                    return false;
                }
                let px_off = (((cy * TILE_SIZE) * self.frame_w + (cx * TILE_SIZE)) as usize)
                    .saturating_mul(3);
                if px_off + 3 > self.current_rgb.len() {
                    return false;
                }
                let rgb = [
                    self.current_rgb[px_off],
                    self.current_rgb[px_off + 1],
                    self.current_rgb[px_off + 2],
                ];
                match ref_rgb {
                    None => ref_rgb = Some(rgb),
                    Some(r)
                        if rgb[0].abs_diff(r[0]) > 4
                            || rgb[1].abs_diff(r[1]) > 4
                            || rgb[2].abs_diff(r[2]) > 4 =>
                    {
                        return false;
                    }
                    Some(_) => {}
                }
            }
        }
        ref_rgb.is_some()
    }

    fn supertile_priority(&self, bx: u32, by: u32, block_cols: u32, block_rows: u32) -> f32 {
        let mut max_energy = 0.0f32;
        for dy in 0..2 {
            let cy = by + dy;
            if cy >= self.rows {
                continue;
            }
            for dx in 0..2 {
                let cx = bx + dx;
                if cx >= self.cols {
                    continue;
                }
                let cidx = (cy * self.cols + cx) as usize;
                let e = self.tile_edge_energy.get(cidx).copied().unwrap_or(0.0);
                max_energy = max_energy.max(e);
            }
        }
        max_energy * center_weight(bx / 2, by / 2, block_cols, block_rows)
    }

    fn build_supertile_batch(
        &mut self,
        sub_id: Uuid,
        budget_limit: usize,
        now: Instant,
        coarse_pass: bool,
    ) -> Option<Vec<u8>> {
        let block_cols = self.cols.div_ceil(2);
        let block_rows = self.rows.div_ceil(2);
        let use_zstd = !self.use_legacy_mode();
        let quality = if coarse_pass {
            VP8_QUALITY_SCALE2_COARSE
        } else {
            VP8_QUALITY_SCALE2
        };

        let mut buckets = [(Vec::new(), Vec::new()), (Vec::new(), Vec::new())];
        for br in 0..block_rows {
            let by = br * 2;
            for bc in 0..block_cols {
                let bx = bc * 2;
                let Some((max_ver, is_retry)) =
                    self.supertile_needed_ver(sub_id, bx, by, now, coarse_pass)
                else {
                    continue;
                };
                let bucket = &mut buckets[usize::from(is_retry)];
                if self.supertile_is_solid(bx, by) {
                    bucket.0.push((bx, by, max_ver));
                } else {
                    let prio = self.supertile_priority(bx, by, block_cols, block_rows);
                    bucket.1.push((bx, by, max_ver, prio));
                }
            }
        }

        let mut ordered = Vec::new();
        for (solid, mut textured) in buckets {
            textured.sort_by(|a, b| {
                b.3.total_cmp(&a.3)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.0.cmp(&b.0))
            });
            ordered.extend(solid);
            ordered.extend(textured.into_iter().map(|(bx, by, v, _)| (bx, by, v)));
        }
        if ordered.is_empty() {
            return None;
        }

        let mut entries = Vec::new();
        let mut pack = BatchPackState::new();
        let mut consecutive_misses = 0usize;
        if use_zstd {
            self.ensure_zstd_compressor();
        }

        for (bx, by, max_ver) in ordered {
            if entries.len() >= u8::MAX as usize {
                break;
            }
            let anchor_idx = (by * self.cols + bx) as u16;
            let Ok(encoded) = self.get_or_encode_tile(anchor_idx, max_ver, 2, quality) else {
                continue;
            };
            let candidate = TileEntry {
                tile_idx: anchor_idx,
                tile_ver: max_ver,
                codec: encoded.codec,
                scale: 2,
                payload: encoded.payload,
            };

            if !pack.try_append(
                &candidate,
                budget_limit,
                use_zstd,
                self.zstd_compressor.as_mut(),
            ) {
                if entries.is_empty() {
                    return None;
                }
                consecutive_misses += 1;
                if consecutive_misses >= 2
                    || budget_limit.saturating_sub(pack.estimated_wire_len()) < 48
                {
                    break;
                }
                continue;
            }
            consecutive_misses = 0;

            // Do not overwrite shared `self.tile_versions[cidx] = max_ver`:
            // other subscribers that already ACKed static sibling tiles at their
            // true `tile_versions[cidx]` must not be invalidated by this
            // subscriber's supertile pass. `SubscriberTileState::scale1_wire_ver`
            // keeps this subscriber's subsequent `scale = 1` refinements at
            // `>= max_ver`, and `push_frame_rgba` advances future changes past
            // every subscriber's highest sent/ACKed version.
            entries.push(candidate);

            if let Some(sub) = self.subscribers.get_mut(&sub_id) {
                for dy in 0..2 {
                    let cy = by + dy;
                    if cy >= self.rows {
                        continue;
                    }
                    for dx in 0..2 {
                        let cx = bx + dx;
                        if cx >= self.cols {
                            continue;
                        }
                        let cidx = (cy * self.cols + cx) as usize;
                        if let Some(st) = sub.tiles.get_mut(cidx)
                            && (st.last_sent_at.is_none() || !seq_gt(st.last_sent_ver, max_ver))
                        {
                            st.last_sent_ver = max_ver;
                            st.last_sent_scale = 2;
                            st.last_sent_at = Some(now);
                        }
                    }
                }
            }
        }

        self.finalize_batch_wire(sub_id, entries.len(), pack, budget_limit, use_zstd)
    }

    fn build_legacy_scale1_batch(
        &mut self,
        sub_id: Uuid,
        budget_limit: usize,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let tile_count = self.tile_versions.len();
        let start = self
            .subscribers
            .get(&sub_id)
            .map_or(0, |s| s.cursor_idx % tile_count);

        let mut entries = Vec::new();
        let mut batch_bytes = BATCH_HEADER_LEN;

        for pass in 0..2 {
            let mut visited = 0usize;
            let mut cursor = start;
            while visited < tile_count && entries.len() < u8::MAX as usize {
                let idx = cursor % tile_count;
                cursor = (cursor + 1) % tile_count;
                visited += 1;

                let cur_ver = self.tile_versions[idx];
                if self
                    .tile_needs_send_scale1(sub_id, idx, cur_ver, pass, now)
                    .is_none()
                {
                    continue;
                }

                let wire_ver = self
                    .subscribers
                    .get(&sub_id)
                    .and_then(|s| s.tiles.get(idx))
                    .map_or(cur_ver, |st| st.scale1_wire_ver(cur_ver));

                let Ok(encoded) =
                    self.get_or_encode_tile(idx as u16, cur_ver, 1, VP8_QUALITY_SCALE1)
                else {
                    continue;
                };
                let entry_size = BATCH_ENTRY_HEADER_LEN + encoded.payload.len();
                if batch_bytes + entry_size > budget_limit {
                    if entries.is_empty() {
                        return None;
                    }
                    break;
                }

                batch_bytes += entry_size;
                entries.push(TileEntry {
                    tile_idx: idx as u16,
                    tile_ver: wire_ver,
                    codec: encoded.codec,
                    scale: 1,
                    payload: encoded.payload,
                });

                if let Some(sub) = self.subscribers.get_mut(&sub_id) {
                    sub.cursor_idx = cursor;
                    if let Some(st) = sub.tiles.get_mut(idx) {
                        st.last_sent_ver = wire_ver;
                        st.last_sent_scale = 1;
                        st.last_sent_at = Some(now);
                    }
                }
            }
        }

        if entries.is_empty() {
            return None;
        }

        let scroll_flags = self.subscribers.get(&sub_id).map_or(0, |s| {
            ((s.acked_scroll_seq as u8) & ACK_SCROLL_SEQ_MASK) << 1
        });
        let batch = TileBatch {
            stream_epoch: self.stream_epoch,
            frame_w: self.frame_w as u16,
            frame_h: self.frame_h as u16,
            tile_size: TILE_SIZE as u8,
            flags: scroll_flags,
            entries,
        };
        batch
            .encode_with_compressor(self.zstd_compressor.as_mut())
            .ok()
    }

    /// Priority-ordered batch builder with batch-level zstd compression:
    /// 1. `SolidFill` tiles first (3 B each, hundreds pack into a single zstd batch so the
    ///    screen background appears in <0.2s instead of black).
    /// 2. Textured/UI tiles sorted by `edge_energy * center_weight + age_bonus`.
    fn build_prioritized_zstd_batch(
        &mut self,
        sub_id: Uuid,
        budget_limit: usize,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let tile_count = self.tile_versions.len();
        let mut ordered_candidates: Vec<usize> = Vec::new();

        for pass in 0..2 {
            // Strictly prioritize never-sent tiles before retries within each pass.
            let mut buckets = [(Vec::new(), Vec::new()), (Vec::new(), Vec::new())];

            for idx in 0..tile_count {
                let cur_ver = self.tile_versions[idx];
                let Some(is_retry) = self.tile_needs_send_scale1(sub_id, idx, cur_ver, pass, now)
                else {
                    continue;
                };
                let bucket = &mut buckets[usize::from(is_retry)];
                if self.tile_is_solid.get(idx).copied().unwrap_or(false) {
                    bucket.0.push(idx);
                } else {
                    let tx = (idx as u32) % self.cols;
                    let ty = (idx as u32) / self.cols;
                    let energy = self.tile_edge_energy.get(idx).copied().unwrap_or(0.0);
                    let cw = center_weight(tx, ty, self.cols, self.rows);
                    let age_secs = self
                        .tile_dirty_at
                        .get(idx)
                        .and_then(|t| *t)
                        .map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f32());
                    let priority = energy * cw + age_secs * AGE_BONUS_PER_SEC;
                    bucket.1.push((idx, priority));
                }
            }

            for (solid, mut textured) in buckets {
                textured.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                ordered_candidates.extend(solid);
                ordered_candidates.extend(textured.into_iter().map(|(idx, _)| idx));
            }
        }

        if ordered_candidates.is_empty() {
            return None;
        }

        let mut entries = Vec::new();
        let mut pack = BatchPackState::new();
        let mut consecutive_misses = 0usize;
        self.ensure_zstd_compressor();

        for idx in ordered_candidates {
            if entries.len() >= u8::MAX as usize {
                break;
            }
            let cur_ver = self.tile_versions[idx];
            let wire_ver = self
                .subscribers
                .get(&sub_id)
                .and_then(|s| s.tiles.get(idx))
                .map_or(cur_ver, |st| st.scale1_wire_ver(cur_ver));
            let Ok(encoded) = self.get_or_encode_tile(idx as u16, cur_ver, 1, VP8_QUALITY_SCALE1)
            else {
                continue;
            };
            let candidate = TileEntry {
                tile_idx: idx as u16,
                tile_ver: wire_ver,
                codec: encoded.codec,
                scale: 1,
                payload: encoded.payload,
            };

            let fits = pack.try_append(
                &candidate,
                budget_limit,
                true,
                self.zstd_compressor.as_mut(),
            );
            if !fits {
                if entries.is_empty() {
                    return None;
                }
                consecutive_misses += 1;
                let current_wire = pack.estimated_wire_len();
                if consecutive_misses >= 2 || budget_limit.saturating_sub(current_wire) < 48 {
                    break;
                }
                continue;
            }

            consecutive_misses = 0;
            entries.push(candidate);
            if let Some(sub) = self.subscribers.get_mut(&sub_id)
                && let Some(st) = sub.tiles.get_mut(idx)
            {
                st.last_sent_ver = wire_ver;
                st.last_sent_scale = 1;
                st.last_sent_at = Some(now);
            }
        }

        self.finalize_batch_wire(sub_id, entries.len(), pack, budget_limit, true)
    }

    fn finalize_batch_wire(
        &mut self,
        sub_id: Uuid,
        entry_count: usize,
        pack: BatchPackState,
        budget_limit: usize,
        use_zstd: bool,
    ) -> Option<Vec<u8>> {
        if entry_count == 0 || entry_count > u8::MAX as usize {
            return None;
        }

        let scroll_flags = self.subscribers.get(&sub_id).map_or(0, |s| {
            ((s.acked_scroll_seq as u8) & ACK_SCROLL_SEQ_MASK) << 1
        });

        if use_zstd {
            let compressed = if pack.last_compressed_raw_len == pack.raw_body.len() {
                pack.last_compressed
            } else {
                self.ensure_zstd_compressor();
                compress_zstd_with(self.zstd_compressor.as_mut(), &pack.raw_body)
            };
            if let Some(comp) = compressed
                && comp.len() < pack.raw_body.len()
                && BATCH_HEADER_LEN + comp.len() <= budget_limit
            {
                let mut out = Vec::with_capacity(BATCH_HEADER_LEN + comp.len());
                write_batch_header(
                    &mut out,
                    self.stream_epoch,
                    self.frame_w as u16,
                    self.frame_h as u16,
                    TILE_SIZE as u8,
                    BATCH_FLAG_ZSTD_BODY | scroll_flags,
                    entry_count as u8,
                );
                out.extend_from_slice(&comp);
                return Some(out);
            }
        }

        if BATCH_HEADER_LEN + pack.raw_body.len() <= budget_limit {
            let mut out = Vec::with_capacity(BATCH_HEADER_LEN + pack.raw_body.len());
            write_batch_header(
                &mut out,
                self.stream_epoch,
                self.frame_w as u16,
                self.frame_h as u16,
                TILE_SIZE as u8,
                scroll_flags,
                entry_count as u8,
            );
            out.extend_from_slice(&pack.raw_body);
            return Some(out);
        }

        None
    }

    fn tile_needs_send_scale1(
        &self,
        sub_id: Uuid,
        idx: usize,
        cur_ver: u16,
        pass: usize,
        now: Instant,
    ) -> Option<bool> {
        let sub = self.subscribers.get(&sub_id)?;
        let st = sub.tiles.get(idx)?;
        let is_outdated = !st.has_acked || seq_gt(cur_ver, st.acked_ver);
        let needs_refine = st.has_acked && !st.acked_full_res && !is_outdated;
        let matches_pass = if pass == 0 { is_outdated } else { needs_refine };
        if !matches_pass {
            return None;
        }
        let wire_ver = st.scale1_wire_ver(cur_ver);
        let in_cooldown = st
            .last_sent_at
            .is_some_and(|t| now.saturating_duration_since(t) < RETRANSMIT_COOLDOWN);
        if pass == 0 {
            if st.last_sent_ver == wire_ver && in_cooldown {
                return None;
            }
            let is_retry = st.last_sent_at.is_some() && st.last_sent_ver == wire_ver;
            Some(is_retry)
        } else {
            if st.last_sent_scale == 1 && st.last_sent_ver == wire_ver && in_cooldown {
                return None;
            }
            let is_retry = st.last_sent_at.is_some()
                && st.last_sent_scale == 1
                && st.last_sent_ver == wire_ver;
            Some(is_retry)
        }
    }

    fn supertile_needed_ver(
        &self,
        sub_id: Uuid,
        bx: u32,
        by: u32,
        now: Instant,
        coarse_pass: bool,
    ) -> Option<(u16, bool)> {
        let sub = self.subscribers.get(&sub_id)?;
        let mut any_needed = false;
        let mut any_never_sent = false;
        let mut max_ver: Option<u16> = None;

        for dy in 0..2 {
            let cy = by + dy;
            if cy >= self.rows {
                continue;
            }
            for dx in 0..2 {
                let cx = bx + dx;
                if cx >= self.cols {
                    continue;
                }
                let cidx = (cy * self.cols + cx) as usize;
                let cur_ver = *self.tile_versions.get(cidx)?;
                max_ver = Some(match max_ver {
                    None => cur_ver,
                    Some(prev) if seq_gt(cur_ver, prev) => cur_ver,
                    Some(prev) => prev,
                });

                let st = sub.tiles.get(cidx)?;
                if coarse_pass {
                    if !st.has_acked && st.last_sent_at.is_none() {
                        any_needed = true;
                        any_never_sent = true;
                    }
                    continue;
                }

                let outdated = !st.has_acked || seq_gt(cur_ver, st.acked_ver);
                if outdated {
                    let covered_by_last_send =
                        st.last_sent_at.is_some() && !seq_gt(cur_ver, st.last_sent_ver);
                    let recently_sent = st.last_sent_scale == 2
                        && covered_by_last_send
                        && st.last_sent_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < RETRANSMIT_COOLDOWN
                        });
                    if !recently_sent {
                        any_needed = true;
                        if !covered_by_last_send || st.last_sent_scale != 2 {
                            any_never_sent = true;
                        }
                    }
                }
            }
        }

        if any_needed {
            max_ver.map(|v| (v, !any_never_sent))
        } else {
            None
        }
    }

    fn invalidate_supertile_cache(&mut self, tx: u32, ty: u32) {
        let bx = tx & !1;
        let by = ty & !1;
        let mut max_ver: Option<u16> = None;
        for dy in 0..2 {
            let cy = by + dy;
            if cy >= self.rows {
                continue;
            }
            for dx in 0..2 {
                let cx = bx + dx;
                if cx >= self.cols {
                    continue;
                }
                let cidx = (cy * self.cols + cx) as usize;
                if let Some(&v) = self.tile_versions.get(cidx) {
                    max_ver = Some(match max_ver {
                        None => v,
                        Some(prev) if seq_gt(v, prev) => v,
                        Some(prev) => prev,
                    });
                }
            }
        }
        if let Some(ver) = max_ver {
            let anchor_idx = (by * self.cols + bx) as u16;
            self.encoded_cache
                .remove(&(anchor_idx, ver, 2, VP8_QUALITY_SCALE2));
            self.encoded_cache
                .remove(&(anchor_idx, ver, 2, VP8_QUALITY_SCALE2_COARSE));
            #[cfg(test)]
            self.encoded_cache
                .remove(&(anchor_idx, ver, 2, LEGACY_VP8_QUALITY));
        }
    }

    fn get_or_encode_tile(
        &mut self,
        tile_idx: u16,
        tile_ver: u16,
        scale: u8,
        quality: u8,
    ) -> Result<EncodedTile, TileCodecError> {
        let key = (tile_idx, tile_ver, scale, quality);
        if let Some(cached) = self.encoded_cache.get(&key) {
            self.cache_hits = self.cache_hits.saturating_add(1);
            return Ok(cached.clone());
        }
        self.cache_misses = self.cache_misses.saturating_add(1);

        let tx = u32::from(tile_idx) % self.cols;
        let ty = u32::from(tile_idx) / self.cols;

        self.scratch_tile_rgb.resize(TILE_RGB_BYTES, 0);
        if scale == 1 {
            extract_tile_rgb_32x32(
                &self.current_rgb,
                self.frame_w,
                self.frame_h,
                tx * TILE_SIZE,
                ty * TILE_SIZE,
                &mut self.scratch_tile_rgb,
            );
        } else {
            extract_supertile_rgb_64x64_to_32x32(
                &self.current_rgb,
                self.frame_w,
                self.frame_h,
                tx * TILE_SIZE,
                ty * TILE_SIZE,
                &mut self.scratch_tile_rgb,
            );
        }

        self.ensure_zstd_compressor();
        #[cfg(test)]
        let encoded = if self.legacy_codecs_only {
            encode_best_tile_legacy(&self.scratch_tile_rgb, LEGACY_VP8_QUALITY)?
        } else {
            encode_best_tile_with_compressor(
                &self.scratch_tile_rgb,
                quality,
                scale,
                self.zstd_compressor.as_mut(),
            )?
        };
        #[cfg(not(test))]
        let encoded = encode_best_tile_with_compressor(
            &self.scratch_tile_rgb,
            quality,
            scale,
            self.zstd_compressor.as_mut(),
        )?;
        self.encoded_cache.insert(key, encoded.clone());
        Ok(encoded)
    }

    fn compute_target_dimensions(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        let req_w = self
            .subscribers
            .values()
            .map(|s| u32::from(s.params.max_w))
            .max()
            .unwrap_or(1280);
        let req_h = self
            .subscribers
            .values()
            .map(|s| u32::from(s.params.max_h))
            .max()
            .unwrap_or(720);

        if src_w <= req_w && src_h <= req_h {
            return (src_w, src_h);
        }
        let scale_w = f64::from(req_w) / f64::from(src_w);
        let scale_h = f64::from(req_h) / f64::from(src_h);
        let scale = scale_w.min(scale_h);
        let tw = ((f64::from(src_w) * scale).round() as u32).clamp(1, req_w);
        let th = ((f64::from(src_h) * scale).round() as u32).clamp(1, req_h);
        (tw, th)
    }

    fn prune_expired(&mut self, now: Instant) {
        let before = self.subscribers.len();
        self.subscribers
            .retain(|_, sub| now.saturating_duration_since(sub.last_ack_at) < SUBSCRIBER_TIMEOUT);
        if before > 0 && self.subscribers.is_empty() {
            self.release_buffers();
        }
    }

    fn advance_epoch(
        &mut self,
        target_w: u32,
        target_h: u32,
        target_cols: u32,
        target_rows: u32,
        tile_count: usize,
    ) {
        self.stream_epoch = self.stream_epoch.saturating_add(1).max(1);
        self.frame_w = target_w;
        self.frame_h = target_h;
        self.cols = target_cols;
        self.rows = target_rows;
        self.tile_versions.clear();
        self.tile_versions.resize(tile_count, 1);
        self.tile_is_solid.clear();
        self.tile_is_solid.resize(tile_count, false);
        self.tile_edge_energy.clear();
        self.tile_edge_energy.resize(tile_count, 0.0);
        self.tile_dirty_at.clear();
        self.tile_dirty_at.resize(tile_count, None);
        self.prev_rgb.clear();
        self.encoded_cache.clear();
        self.supertile_active = false;
        for sub in self.subscribers.values_mut() {
            sub.tiles.clear();
            sub.tiles.resize(tile_count, SubscriberTileState::default());
            sub.cursor_idx = 0;
            sub.has_sent_in_epoch = false;
            sub.next_scroll_seq = 0;
            sub.acked_scroll_seq = 0;
            sub.pending_scrolls.clear();
        }
    }

    fn release_buffers(&mut self) {
        self.frame_w = 0;
        self.frame_h = 0;
        self.cols = 0;
        self.rows = 0;
        self.current_rgb = Vec::new();
        self.prev_rgb = Vec::new();
        self.tile_versions = Vec::new();
        self.tile_is_solid = Vec::new();
        self.tile_edge_energy = Vec::new();
        self.tile_dirty_at = Vec::new();
        self.supertile_active = false;
        self.encoded_cache = HashMap::new();
        self.scratch_tile_rgb = Vec::new();
        self.zstd_compressor = None;
    }

    fn ensure_zstd_compressor(&mut self) {
        if self.zstd_compressor.is_none() {
            self.zstd_compressor = zstd::bulk::Compressor::new(ZSTD_COMPRESSION_LEVEL).ok();
        }
    }
}
