//! `TileEncoder`: zero-overhead-on-normal screen-share tile encoder with shared
//! downscale + `(tile_idx, tile_ver, scale)` cache for up to 8 subscribers,
//! `64x64` supertiles under motion, and a speech-adaptive token-bucket pacer.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use image_webp::{ColorType, EncoderParams, WebPEncoder};
use uuid::Uuid;

use super::protocol::{
    BATCH_ENTRY_HEADER_LEN, BATCH_HEADER_LEN, TILE_RGB_BYTES, TileAck, TileBatch, TileCodecError,
    TileCodecKind, TileEntry, seq_gt,
};
use super::{
    MAX_BUDGET_KBPS, MAX_SUBSCRIBER_H, MAX_SUBSCRIBER_W, MAX_SUBSCRIBERS, MAX_TILE_PACKET_SEND,
    MIN_BUDGET_KBPS, MIN_SUBSCRIBER_H, MIN_SUBSCRIBER_W, TILE_SIZE,
};

const SUBSCRIBER_TIMEOUT: Duration = Duration::from_secs(10);
const RETRANSMIT_COOLDOWN: Duration = Duration::from_millis(280);
const SUPERTILE_DIRTY_PCT: usize = 35;
const DEFAULT_VP8_QUALITY: u8 = 45;
const MAX_SINGLE_TILE_PAYLOAD: usize =
    MAX_TILE_PACKET_SEND - BATCH_HEADER_LEN - BATCH_ENTRY_HEADER_LEN;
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

#[derive(Debug, Clone)]
struct SubscriberState {
    params: TileSubscriberParams,
    last_ack_at: Instant,
    last_refill_at: Instant,
    tokens_bytes: f64,
    cursor_idx: usize,
    tiles: Vec<SubscriberTileState>,
}

#[derive(Debug, Clone)]
struct EncodedTile {
    codec: TileCodecKind,
    payload: Vec<u8>,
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
    supertile_active: bool,
    subscribers: BTreeMap<Uuid, SubscriberState>,
    encoded_cache: HashMap<(u16, u16, u8), EncodedTile>,
    cache_hits: u64,
    cache_misses: u64,
    scratch_tile_rgb: Vec<u8>,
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
            supertile_active: false,
            subscribers: BTreeMap::new(),
            encoded_cache: HashMap::new(),
            cache_hits: 0,
            cache_misses: 0,
            scratch_tile_rgb: Vec::new(),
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
        for entry in ack.entries {
            let idx = usize::from(entry.tile_idx);
            if let Some(st) = sub.tiles.get_mut(idx) {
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
            let mut dirty_count = 0usize;
            let mut version_rollover = false;
            for ty in 0..self.rows {
                for tx in 0..self.cols {
                    let idx = (ty * self.cols + tx) as usize;
                    if tile_differs_rgb(
                        &self.current_rgb,
                        &self.prev_rgb,
                        self.frame_w,
                        self.frame_h,
                        tx,
                        ty,
                    ) {
                        dirty_count += 1;
                        if let Some(ver) = self.tile_versions.get_mut(idx) {
                            let next_ver = ver.wrapping_add(1);
                            if next_ver.wrapping_sub(1) >= MAX_EPOCH_VERSION_SPAN {
                                version_rollover = true;
                            }
                            *ver = next_ver;
                        }
                    }
                }
            }
            if version_rollover {
                self.advance_epoch(target_w, target_h, target_cols, target_rows, tile_count);
            } else {
                self.supertile_active = dirty_count.saturating_mul(100)
                    > tile_count.saturating_mul(SUPERTILE_DIRTY_PCT);
            }
        } else {
            self.supertile_active = false;
        }

        // Keep prev_rgb in sync with current_rgb without reallocating.
        self.prev_rgb.clear();
        self.prev_rgb.extend_from_slice(&self.current_rgb);

        // Bound cache size so stale versions don't accumulate unboundedly.
        if self.encoded_cache.len() > tile_count.saturating_mul(4).max(256) {
            let versions = &self.tile_versions;
            self.encoded_cache.retain(|&(tidx, tver, _), _| {
                versions.get(usize::from(tidx)).copied() == Some(tver)
            });
        }
    }

    /// Generates paced outgoing `TileBatch` packets (`<= 1200 B`) for all active subscribers.
    pub fn poll_outgoing_packets(
        &mut self,
        speech_active: bool,
        now: Instant,
    ) -> Vec<(Uuid, Vec<u8>)> {
        self.prune_expired(now);
        if self.subscribers.is_empty() || self.frame_w == 0 || self.frame_h == 0 {
            return Vec::new();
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

            // Emit packets while enough token budget exists for at least one tile.
            let mut emitted_for_sub = 0usize;
            while emitted_for_sub < 2 {
                let avail_bytes = self
                    .subscribers
                    .get(&sub_id)
                    .map_or(0, |s| s.tokens_bytes.floor().max(0.0) as usize);
                if avail_bytes < BATCH_HEADER_LEN + BATCH_ENTRY_HEADER_LEN + 8 {
                    break;
                }
                let budget_limit = avail_bytes.min(MAX_TILE_PACKET_SEND);
                let Some(pkt) = self.build_batch_for_subscriber(sub_id, budget_limit, now) else {
                    break;
                };
                let pkt_len = pkt.len();
                if let Some(s) = self.subscribers.get_mut(&sub_id) {
                    s.tokens_bytes = (s.tokens_bytes - pkt_len as f64).max(0.0);
                }
                outgoing.push((sub_id, pkt));
                emitted_for_sub += 1;
            }
        }

        outgoing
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

        let mut entries = Vec::new();
        let mut batch_bytes = BATCH_HEADER_LEN;

        if self.supertile_active {
            let block_cols = self.cols.div_ceil(2);
            let block_rows = self.rows.div_ceil(2);
            let total_blocks = (block_cols * block_rows) as usize;
            let start = self
                .subscribers
                .get(&sub_id)
                .map_or(0, |s| s.cursor_idx % total_blocks.max(1));

            let mut visited = 0usize;
            let mut cursor = start;
            while visited < total_blocks && entries.len() < u8::MAX as usize {
                let b_idx = cursor % total_blocks;
                cursor = (cursor + 1) % total_blocks;
                visited += 1;

                let bx = (b_idx as u32 % block_cols) * 2;
                let by = (b_idx as u32 / block_cols) * 2;
                let anchor_idx = (by * self.cols + bx) as u16;

                let Some(max_ver) = self.supertile_needed_ver(sub_id, bx, by, now) else {
                    continue;
                };

                let Ok(encoded) = self.get_or_encode_tile(anchor_idx, max_ver, 2) else {
                    continue;
                };
                let entry_size = BATCH_ENTRY_HEADER_LEN + encoded.payload.len();
                if batch_bytes + entry_size > budget_limit {
                    if entries.is_empty() {
                        // Not enough tokens yet for this tile; wait for next refill.
                        return None;
                    }
                    break;
                }

                // Synchronize covered child tile versions to max_ver only after the
                // supertile is guaranteed to be emitted into this batch, so refinement
                // at scale=1 uses the exact same tile_ver as the supertile ACK without
                // mutating state on budget rejection.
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
                        if let Some(v) = self.tile_versions.get_mut(cidx) {
                            *v = max_ver;
                        }
                    }
                }

                batch_bytes += entry_size;
                entries.push(TileEntry {
                    tile_idx: anchor_idx,
                    tile_ver: max_ver,
                    codec: encoded.codec,
                    scale: 2,
                    payload: encoded.payload,
                });

                if let Some(sub) = self.subscribers.get_mut(&sub_id) {
                    sub.cursor_idx = cursor;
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
                            if let Some(st) = sub.tiles.get_mut(cidx) {
                                st.last_sent_ver = max_ver;
                                st.last_sent_scale = 2;
                                st.last_sent_at = Some(now);
                            }
                        }
                    }
                }
            }
        } else {
            let start = self
                .subscribers
                .get(&sub_id)
                .map_or(0, |s| s.cursor_idx % tile_count);

            // Two passes: pass 0 = completely unacked/outdated tiles; pass 1 = coarse tiles needing full-res refinement.
            for pass in 0..2 {
                let mut visited = 0usize;
                let mut cursor = start;
                while visited < tile_count && entries.len() < u8::MAX as usize {
                    let idx = cursor % tile_count;
                    cursor = (cursor + 1) % tile_count;
                    visited += 1;

                    let cur_ver = self.tile_versions[idx];
                    let needs_send = {
                        let sub = self.subscribers.get(&sub_id)?;
                        let st = sub.tiles[idx];
                        let is_outdated = !st.has_acked || seq_gt(cur_ver, st.acked_ver);
                        let needs_refine = st.has_acked && !st.acked_full_res;

                        let matches_pass = if pass == 0 { is_outdated } else { needs_refine };
                        if !matches_pass {
                            false
                        } else {
                            let recently_sent_full = st.last_sent_scale == 1
                                && st.last_sent_ver == cur_ver
                                && st.last_sent_at.is_some_and(|t| {
                                    now.saturating_duration_since(t) < RETRANSMIT_COOLDOWN
                                });
                            !recently_sent_full
                        }
                    };

                    if !needs_send {
                        continue;
                    }

                    let Ok(encoded) = self.get_or_encode_tile(idx as u16, cur_ver, 1) else {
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
                        tile_ver: cur_ver,
                        codec: encoded.codec,
                        scale: 1,
                        payload: encoded.payload,
                    });

                    if let Some(sub) = self.subscribers.get_mut(&sub_id) {
                        sub.cursor_idx = cursor;
                        if let Some(st) = sub.tiles.get_mut(idx) {
                            st.last_sent_ver = cur_ver;
                            st.last_sent_scale = 1;
                            st.last_sent_at = Some(now);
                        }
                    }
                }
            }
        }

        if entries.is_empty() {
            return None;
        }

        let batch = TileBatch {
            stream_epoch: self.stream_epoch,
            frame_w: self.frame_w as u16,
            frame_h: self.frame_h as u16,
            tile_size: TILE_SIZE as u8,
            flags: 0,
            entries,
        };
        batch.encode().ok()
    }

    fn supertile_needed_ver(&self, sub_id: Uuid, bx: u32, by: u32, now: Instant) -> Option<u16> {
        let sub = self.subscribers.get(&sub_id)?;
        let mut any_needed = false;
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
                let outdated = !st.has_acked || seq_gt(cur_ver, st.acked_ver);
                if outdated {
                    let recently_sent = st.last_sent_scale == 2
                        && st.last_sent_ver == cur_ver
                        && st.last_sent_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < RETRANSMIT_COOLDOWN
                        });
                    if !recently_sent {
                        any_needed = true;
                    }
                }
            }
        }

        if any_needed { max_ver } else { None }
    }

    fn get_or_encode_tile(
        &mut self,
        tile_idx: u16,
        tile_ver: u16,
        scale: u8,
    ) -> Result<EncodedTile, TileCodecError> {
        let key = (tile_idx, tile_ver, scale);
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

        let encoded = encode_best_tile(&self.scratch_tile_rgb, DEFAULT_VP8_QUALITY)?;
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
        self.prev_rgb.clear();
        self.encoded_cache.clear();
        self.supertile_active = false;
        for sub in self.subscribers.values_mut() {
            sub.tiles.clear();
            sub.tiles.resize(tile_count, SubscriberTileState::default());
            sub.cursor_idx = 0;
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
        self.supertile_active = false;
        self.encoded_cache = HashMap::new();
        self.scratch_tile_rgb = Vec::new();
    }
}

/// Encodes a `32x32` RGB8 tile with both `ZstdRgb` and lossy `Vp8Tile`, selecting the smaller payload.
fn encode_best_tile(rgb: &[u8], quality: u8) -> Result<EncodedTile, TileCodecError> {
    let zstd_payload = zstd::bulk::compress(rgb, 3).ok();
    let vp8_payload = encode_vp8_tile_raw(rgb, quality).ok();

    let best = match (zstd_payload, vp8_payload) {
        (Some(z), Some(v)) => {
            if z.len() <= v.len() {
                EncodedTile {
                    codec: TileCodecKind::ZstdRgb,
                    payload: z,
                }
            } else {
                EncodedTile {
                    codec: TileCodecKind::Vp8Tile,
                    payload: v,
                }
            }
        }
        (Some(z), None) => EncodedTile {
            codec: TileCodecKind::ZstdRgb,
            payload: z,
        },
        (None, Some(v)) => EncodedTile {
            codec: TileCodecKind::Vp8Tile,
            payload: v,
        },
        (None, None) => return Err(TileCodecError::EncodeFailed),
    };

    if best.payload.len() <= MAX_SINGLE_TILE_PAYLOAD {
        return Ok(best);
    }

    // Defensive fallback for pathological noise tiles: lower VP8 quality until it fits MTU.
    for fallback_q in [25u8, 10, 1] {
        if let Ok(v) = encode_vp8_tile_raw(rgb, fallback_q)
            && v.len() <= MAX_SINGLE_TILE_PAYLOAD
        {
            return Ok(EncodedTile {
                codec: TileCodecKind::Vp8Tile,
                payload: v,
            });
        }
    }

    Err(TileCodecError::PacketTooLarge)
}

/// Encodes a `32x32` RGB8 block via `image_webp::WebPEncoder` (`ColorType::Rgb8`, `use_lossy: true`)
/// and strips the 20-byte RIFF/WebP header + optional trailing RIFF padding byte.
pub(crate) fn encode_vp8_tile_raw(rgb: &[u8], quality: u8) -> Result<Vec<u8>, TileCodecError> {
    if rgb.len() != TILE_RGB_BYTES {
        return Err(TileCodecError::InvalidPayload);
    }
    let mut buf = Vec::with_capacity(512);
    let mut enc = WebPEncoder::new(&mut buf);
    let mut params = EncoderParams::default();
    params.use_lossy = true;
    // Clamp <= 100 because image-webp 0.2.5 panics on lossy_quality > 100.
    params.lossy_quality = quality.min(100);
    enc.set_params(params);
    enc.encode(rgb, TILE_SIZE, TILE_SIZE, ColorType::Rgb8)
        .map_err(|_| TileCodecError::EncodeFailed)?;

    if buf.len() <= 20 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" || &buf[12..16] != b"VP8 "
    {
        return Err(TileCodecError::EncodeFailed);
    }
    let vp8_len = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
    let vp8_end = 20usize
        .checked_add(vp8_len)
        .ok_or(TileCodecError::EncodeFailed)?;
    if vp8_len == 0 || vp8_end > buf.len() {
        return Err(TileCodecError::EncodeFailed);
    }
    Ok(buf[20..vp8_end].to_vec())
}

fn downscale_rgba_to_rgb(
    src_rgba: &[u8],
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    dst_rgb: &mut Vec<u8>,
) {
    let needed = (dw as usize).saturating_mul(dh as usize).saturating_mul(3);
    dst_rgb.resize(needed, 0);

    if sw == dw && sh == dh {
        for (dst_px, src_px) in dst_rgb
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(src_rgba.as_chunks::<4>().0.iter())
        {
            dst_px[0] = src_px[0];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[2];
        }
        return;
    }

    let sw_usize = sw as usize;
    let dw_usize = dw as usize;
    for dy in 0..dh {
        let sy0 = ((u64::from(dy) * u64::from(sh)) / u64::from(dh)) as u32;
        let sy1 = (((u64::from(dy + 1) * u64::from(sh)) / u64::from(dh)) as u32)
            .max(sy0 + 1)
            .min(sh);
        for dx in 0..dw {
            let sx0 = ((u64::from(dx) * u64::from(sw)) / u64::from(dw)) as u32;
            let sx1 = (((u64::from(dx + 1) * u64::from(sw)) / u64::from(dw)) as u32)
                .max(sx0 + 1)
                .min(sw);
            let mut r_sum = 0u64;
            let mut g_sum = 0u64;
            let mut b_sum = 0u64;
            let mut count = 0u64;
            for sy in sy0..sy1 {
                let row_off = (sy as usize) * sw_usize;
                for sx in sx0..sx1 {
                    let base = (row_off + sx as usize) * 4;
                    if base + 2 < src_rgba.len() {
                        r_sum += u64::from(src_rgba[base]);
                        g_sum += u64::from(src_rgba[base + 1]);
                        b_sum += u64::from(src_rgba[base + 2]);
                        count += 1;
                    }
                }
            }
            let out_base = ((dy as usize) * dw_usize + dx as usize) * 3;
            if count > 0 && out_base + 2 < dst_rgb.len() {
                dst_rgb[out_base] = (r_sum / count) as u8;
                dst_rgb[out_base + 1] = (g_sum / count) as u8;
                dst_rgb[out_base + 2] = (b_sum / count) as u8;
            }
        }
    }
}

fn tile_differs_rgb(
    cur_rgb: &[u8],
    prev_rgb: &[u8],
    frame_w: u32,
    frame_h: u32,
    tx: u32,
    ty: u32,
) -> bool {
    let x0 = tx * TILE_SIZE;
    let y0 = ty * TILE_SIZE;
    let cw = frame_w.saturating_sub(x0).min(TILE_SIZE) as usize;
    let ch = frame_h.saturating_sub(y0).min(TILE_SIZE) as usize;
    let stride = (frame_w as usize) * 3;
    let row_bytes = cw * 3;

    for row in 0..ch {
        let start = (y0 as usize + row) * stride + (x0 as usize) * 3;
        let end = start + row_bytes;
        if end <= cur_rgb.len()
            && end <= prev_rgb.len()
            && cur_rgb[start..end] != prev_rgb[start..end]
        {
            return true;
        }
    }
    false
}

/// Extracts a `32x32` RGB8 tile, clamping edge coordinates to the last valid frame pixel.
fn extract_tile_rgb_32x32(
    frame_rgb: &[u8],
    frame_w: u32,
    frame_h: u32,
    x0: u32,
    y0: u32,
    out: &mut [u8],
) {
    let max_x = frame_w.saturating_sub(1);
    let max_y = frame_h.saturating_sub(1);
    let stride = (frame_w as usize) * 3;

    for dy in 0..TILE_SIZE {
        let sy = (y0 + dy).min(max_y) as usize;
        let src_row = sy * stride;
        let dst_row = (dy as usize) * (TILE_SIZE as usize) * 3;
        for dx in 0..TILE_SIZE {
            let sx = (x0 + dx).min(max_x) as usize;
            let s_off = src_row + sx * 3;
            let d_off = dst_row + (dx as usize) * 3;
            if s_off + 2 < frame_rgb.len() && d_off + 2 < out.len() {
                out[d_off] = frame_rgb[s_off];
                out[d_off + 1] = frame_rgb[s_off + 1];
                out[d_off + 2] = frame_rgb[s_off + 2];
            }
        }
    }
}

/// Extracts a `64x64` region downscaled 2x2 into a `32x32` RGB8 block.
fn extract_supertile_rgb_64x64_to_32x32(
    frame_rgb: &[u8],
    frame_w: u32,
    frame_h: u32,
    x0: u32,
    y0: u32,
    out: &mut [u8],
) {
    let max_x = frame_w.saturating_sub(1);
    let max_y = frame_h.saturating_sub(1);
    let stride = (frame_w as usize) * 3;

    for dy in 0..TILE_SIZE {
        let sy0 = (y0 + dy * 2).min(max_y) as usize;
        let sy1 = (y0 + dy * 2 + 1).min(max_y) as usize;
        let dst_row = (dy as usize) * (TILE_SIZE as usize) * 3;
        for dx in 0..TILE_SIZE {
            let sx0 = (x0 + dx * 2).min(max_x) as usize;
            let sx1 = (x0 + dx * 2 + 1).min(max_x) as usize;
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            for (sy, sx) in [(sy0, sx0), (sy0, sx1), (sy1, sx0), (sy1, sx1)] {
                let off = sy * stride + sx * 3;
                if off + 2 < frame_rgb.len() {
                    r += u32::from(frame_rgb[off]);
                    g += u32::from(frame_rgb[off + 1]);
                    b += u32::from(frame_rgb[off + 2]);
                }
            }
            let d_off = dst_row + (dx as usize) * 3;
            if d_off + 2 < out.len() {
                out[d_off] = ((r + 2) / 4) as u8;
                out[d_off + 1] = ((g + 2) / 4) as u8;
                out[d_off + 2] = ((b + 2) / 4) as u8;
            }
        }
    }
}
