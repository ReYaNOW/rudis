//! LiveKit DataChannel security guard and in-worker `TileEncoder`/`TileDecoder` engine
//! for `rudis.lowbw.v1` and `rudis.screen_tile.v1`.
//!
//! Video tile packets stay strictly inside `rudis-media-worker` (never routed through
//! JSON stdio IPC) and decoded opaque `RGBA8` frames are written directly to `ShmVideoRing`
//! under `VideoSlot::RemoteScreen`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rudis_core::traits::{TileScreenSubscription, VideoSlot};
use rudis_media::tile_codec::{
    MAX_TILE_PACKET_RECV, PACKET_TYPE_ACK, PACKET_TYPE_BATCH, PACKET_TYPE_SCROLL, TILE_MAGIC,
    TileDecoder, TileEncoder, TileSubscriberParams,
};
use rudis_proto::lowbw::{LOWBW_DATA_TOPIC, LowBwControlMessage, SCREEN_TILE_DATA_TOPIC};
use rudis_rtc::ipc::{ShmVideoRing, WorkerEvent};
use uuid::Uuid;

pub(super) const LOWBW_CONTROL_MAX_BYTES: usize = 2048;
pub(super) const LOWBW_CONTROL_MAX_PKT_PER_SEC: u32 = 10;
pub(super) const SCREEN_TILE_MAX_RECV_BYTES: usize = MAX_TILE_PACKET_RECV;
pub(super) const SCREEN_TILE_MAX_PKT_PER_SEC: u32 = 60;
pub(super) const TILE_PACING_INTERVAL: Duration = Duration::from_millis(60);

const RATE_WINDOW_DURATION: Duration = Duration::from_secs(1);
const RATE_WARN_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_TRACKED_RATE_WINDOWS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ValidatedTopic {
    LowBwControl,
    ScreenTile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DataGuardReject {
    MissingOrInvalidSender,
    UnknownTopic,
    Oversized,
    RateLimited,
}

#[derive(Clone, Copy, Debug)]
struct RateWindow {
    window_start: Instant,
    count: u32,
}

/// Validates incoming LiveKit `DataReceived` packets against the security invariants:
/// - Trusts ONLY `participant.identity` from LiveKit, parsed as a valid UUID.
/// - Enforces strict topic whitelist (`rudis.lowbw.v1`, `rudis.screen_tile.v1`).
/// - Enforces payload byte limits (`<= 2048 B` control, `<= 1400 B` screen tiles).
/// - Enforces per-sender per-topic rate limits (`<= 10 pkt/s` control, `<= 60 pkt/s` screen tiles).
#[derive(Default)]
pub(super) struct DataChannelGuard {
    windows: HashMap<(Uuid, ValidatedTopic), RateWindow>,
}

impl DataChannelGuard {
    pub(super) fn validate(
        &mut self,
        participant_identity: Option<&str>,
        topic: Option<&str>,
        payload: &[u8],
        now: Instant,
    ) -> Result<(Uuid, ValidatedTopic), DataGuardReject> {
        let sender_str = participant_identity.ok_or(DataGuardReject::MissingOrInvalidSender)?;
        let sender_id = Uuid::parse_str(sender_str.trim())
            .map_err(|_| DataGuardReject::MissingOrInvalidSender)?;

        let (validated_topic, max_bytes, max_pkt_per_sec) = match topic {
            Some(LOWBW_DATA_TOPIC) => (
                ValidatedTopic::LowBwControl,
                LOWBW_CONTROL_MAX_BYTES,
                LOWBW_CONTROL_MAX_PKT_PER_SEC,
            ),
            Some(SCREEN_TILE_DATA_TOPIC) => (
                ValidatedTopic::ScreenTile,
                SCREEN_TILE_MAX_RECV_BYTES,
                SCREEN_TILE_MAX_PKT_PER_SEC,
            ),
            _ => return Err(DataGuardReject::UnknownTopic),
        };

        if payload.len() > max_bytes {
            return Err(DataGuardReject::Oversized);
        }

        if self.windows.len() > MAX_TRACKED_RATE_WINDOWS {
            self.windows.retain(|_, w| {
                now.saturating_duration_since(w.window_start)
                    < RATE_WINDOW_DURATION.saturating_mul(2)
            });
        }

        let entry = self
            .windows
            .entry((sender_id, validated_topic))
            .or_insert(RateWindow {
                window_start: now,
                count: 0,
            });
        if now.saturating_duration_since(entry.window_start) >= RATE_WINDOW_DURATION {
            entry.window_start = now;
            entry.count = 0;
        }
        if entry.count >= max_pkt_per_sec {
            return Err(DataGuardReject::RateLimited);
        }
        entry.count = entry.count.saturating_add(1);

        Ok((sender_id, validated_topic))
    }

    pub(super) fn clear_sender(&mut self, sender_id: Uuid) {
        self.windows
            .remove(&(sender_id, ValidatedTopic::LowBwControl));
        self.windows
            .remove(&(sender_id, ValidatedTopic::ScreenTile));
    }
}

struct TileEncoderState {
    encoder: TileEncoder,
    subscribers: HashSet<Uuid>,
    last_frame_at: Option<Instant>,
    last_frame_dims: Option<(u32, u32)>,
}

/// Lock-free-checked hook shared with the screen-share capture thread.
///
/// When zero `Survival` subscribers are active, [`Self::has_subscribers`] returns `false`
/// via a single atomic load without locking or allocating.
#[derive(Clone)]
pub(super) struct TileEncoderHook {
    has_subscribers: Arc<AtomicBool>,
    state: Arc<Mutex<TileEncoderState>>,
}

impl TileEncoderHook {
    pub(super) fn new() -> Self {
        Self {
            has_subscribers: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(TileEncoderState {
                encoder: TileEncoder::new(),
                subscribers: HashSet::new(),
                last_frame_at: None,
                last_frame_dims: None,
            })),
        }
    }

    #[must_use]
    pub(super) fn has_subscribers(&self) -> bool {
        self.has_subscribers.load(Ordering::Acquire)
    }

    pub(super) fn push_frame_rgba(&self, rgba: &[u8], w: u32, h: u32, now: Instant) {
        if !self.has_subscribers() || w == 0 || h == 0 {
            return;
        }
        if let Ok(mut st) = self.state.lock() {
            let dims_changed = st.last_frame_dims != Some((w, h));
            let within_interval = st
                .last_frame_at
                .is_some_and(|prev| now.saturating_duration_since(prev) < TILE_PACING_INTERVAL);
            if !dims_changed && within_interval {
                return;
            }
            st.encoder.push_frame_rgba(rgba, w, h, now);
            let active = st.encoder.has_subscribers();
            if active {
                st.last_frame_at = Some(now);
                st.last_frame_dims = Some((w, h));
            } else {
                st.subscribers.clear();
                st.last_frame_at = None;
                st.last_frame_dims = None;
            }
            self.has_subscribers.store(active, Ordering::Release);
        }
    }

    fn on_want_tiles(&self, sender_id: Uuid, params: TileSubscriberParams, now: Instant) {
        if let Ok(mut st) = self.state.lock() {
            let was_empty = !st.encoder.has_subscribers();
            st.encoder.on_want_tiles(sender_id, params, now);
            st.subscribers.insert(sender_id);
            if was_empty {
                st.last_frame_at = None;
                st.last_frame_dims = None;
            }
            self.has_subscribers
                .store(st.encoder.has_subscribers(), Ordering::Release);
        }
    }

    fn on_stop_tiles(&self, sender_id: Uuid) {
        if let Ok(mut st) = self.state.lock() {
            st.subscribers.remove(&sender_id);
            st.encoder.on_stop_tiles(sender_id);
            let active = st.encoder.has_subscribers();
            if !active {
                st.last_frame_at = None;
                st.last_frame_dims = None;
            }
            self.has_subscribers.store(active, Ordering::Release);
        }
    }

    pub(super) fn clear_subscribers(&self) {
        if let Ok(mut st) = self.state.lock() {
            let ids: Vec<Uuid> = st.subscribers.drain().collect();
            for id in ids {
                st.encoder.on_stop_tiles(id);
            }
            st.last_frame_at = None;
            st.last_frame_dims = None;
            self.has_subscribers
                .store(st.encoder.has_subscribers(), Ordering::Release);
        }
    }

    fn on_tile_ack(&self, sender_id: Uuid, payload: &[u8], now: Instant) {
        if let Ok(mut st) = self.state.lock() {
            st.encoder.on_tile_ack(sender_id, payload, now);
            let active = st.encoder.has_subscribers();
            if !active {
                st.subscribers.clear();
                st.last_frame_at = None;
                st.last_frame_dims = None;
            }
            self.has_subscribers.store(active, Ordering::Release);
        }
    }

    fn poll_outgoing_packets(&self, speech_active: bool, now: Instant) -> Vec<(Uuid, Vec<u8>)> {
        if !self.has_subscribers() {
            return Vec::new();
        }
        let Ok(mut st) = self.state.lock() else {
            return Vec::new();
        };
        let packets = st.encoder.poll_outgoing_packets(speech_active, now);
        let active = st.encoder.has_subscribers();
        if !active {
            st.subscribers.clear();
            st.last_frame_at = None;
            st.last_frame_dims = None;
        }
        self.has_subscribers.store(active, Ordering::Release);
        packets
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OutgoingDataPacket {
    pub(super) topic: &'static str,
    pub(super) payload: Vec<u8>,
    pub(super) reliable: bool,
    pub(super) destination_identities: Vec<Uuid>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum DataReceivedAction {
    Handled,
    Dropped(DataGuardReject),
    InvalidPayload,
    ForwardToCore(WorkerEvent),
}

/// Manages LiveKit DataChannel validation, `WantScreenTiles`/`StopScreenTiles` interception,
/// `TileEncoder` subscriber state, `TileDecoder` SHM output, and outgoing packet pacing.
pub(super) struct LowBwDataEngine {
    local_user_id: Uuid,
    guard: DataChannelGuard,
    encoder_hook: TileEncoderHook,
    decoder: TileDecoder,
    active_subscription: Option<TileScreenSubscription>,
    last_warn_at: Option<Instant>,
}

impl LowBwDataEngine {
    pub(super) fn new(local_user_id: Uuid) -> Self {
        Self {
            local_user_id,
            guard: DataChannelGuard::default(),
            encoder_hook: TileEncoderHook::new(),
            decoder: TileDecoder::new(),
            active_subscription: None,
            last_warn_at: None,
        }
    }

    #[must_use]
    pub(super) fn encoder_hook(&self) -> TileEncoderHook {
        self.encoder_hook.clone()
    }

    #[must_use]
    pub(super) fn needs_pacing(&self) -> bool {
        self.encoder_hook.has_subscribers() || self.active_subscription.is_some()
    }

    /// Updates the local tile decoder subscription state without emitting `WantScreenTiles` or
    /// `StopScreenTiles` control packets (`SurvivalVideoArbiter` is the sole sender via
    /// `SendRoomData` on both Desktop and Android).
    pub(super) fn set_tile_subscription(
        &mut self,
        sub: Option<TileScreenSubscription>,
    ) -> Vec<OutgoingDataPacket> {
        let prev_sharer = self.active_subscription.as_ref().map(|s| s.sharer_id);
        let next_sharer = sub.as_ref().map(|s| s.sharer_id);
        if prev_sharer != next_sharer {
            self.decoder.reset();
        }
        self.active_subscription = sub;
        Vec::new()
    }

    /// Re-sending `WantScreenTiles` after reconnect is owned by
    /// `SurvivalVideoArbiter::on_reconnected` (triggered by `WorkerEvent::Connected`),
    /// so the worker never emits a duplicate control packet here.
    pub(super) fn resend_active_subscription(&self) -> Option<OutgoingDataPacket> {
        None
    }

    pub(super) fn on_screen_share_stopped(&mut self) {
        self.encoder_hook.clear_subscribers();
    }

    pub(super) fn on_participant_disconnected(&mut self, user_id: Uuid) {
        self.guard.clear_sender(user_id);
        self.encoder_hook.on_stop_tiles(user_id);
        if self
            .active_subscription
            .as_ref()
            .is_some_and(|s| s.sharer_id == user_id)
        {
            self.decoder.reset();
            self.active_subscription = None;
        }
    }

    pub(super) fn on_data_received(
        &mut self,
        participant_identity: Option<&str>,
        topic: Option<&str>,
        payload: &[u8],
        shm_writer: &Arc<Mutex<ShmVideoRing>>,
        screen_share_active: bool,
        now: Instant,
    ) -> DataReceivedAction {
        let (sender_id, validated_topic) =
            match self
                .guard
                .validate(participant_identity, topic, payload, now)
            {
                Ok(v) => v,
                Err(reject) => {
                    self.warn_rate_limited(now, format!("dropped DataChannel packet: {reject:?}"));
                    return DataReceivedAction::Dropped(reject);
                }
            };

        match validated_topic {
            ValidatedTopic::LowBwControl => {
                let Ok(msg) = serde_json::from_slice::<LowBwControlMessage>(payload) else {
                    self.warn_rate_limited(
                        now,
                        format!("dropped invalid JSON on {LOWBW_DATA_TOPIC} from {sender_id}"),
                    );
                    return DataReceivedAction::InvalidPayload;
                };
                match msg {
                    LowBwControlMessage::WantScreenTiles {
                        target_user_id,
                        max_w,
                        max_h,
                        budget_kbps,
                    } => {
                        if target_user_id == self.local_user_id && screen_share_active {
                            self.encoder_hook.on_want_tiles(
                                sender_id,
                                TileSubscriberParams {
                                    max_w,
                                    max_h,
                                    budget_kbps,
                                },
                                now,
                            );
                        }
                        DataReceivedAction::Handled
                    }
                    LowBwControlMessage::StopScreenTiles { target_user_id } => {
                        if target_user_id == self.local_user_id {
                            self.encoder_hook.on_stop_tiles(sender_id);
                        }
                        DataReceivedAction::Handled
                    }
                    LowBwControlMessage::PeerModeAnnounce { .. } => {
                        DataReceivedAction::ForwardToCore(WorkerEvent::RoomDataReceived {
                            sender_id,
                            topic: LOWBW_DATA_TOPIC.to_string(),
                            payload: payload.to_vec(),
                        })
                    }
                }
            }
            ValidatedTopic::ScreenTile => {
                if payload.len() < 3 || payload[..2] != TILE_MAGIC {
                    self.warn_rate_limited(
                        now,
                        format!(
                            "dropped malformed {SCREEN_TILE_DATA_TOPIC} packet from {sender_id}"
                        ),
                    );
                    return DataReceivedAction::InvalidPayload;
                }
                match payload[2] {
                    PACKET_TYPE_ACK => {
                        self.encoder_hook.on_tile_ack(sender_id, payload, now);
                        DataReceivedAction::Handled
                    }
                    PACKET_TYPE_BATCH | PACKET_TYPE_SCROLL => {
                        if self
                            .active_subscription
                            .as_ref()
                            .is_none_or(|s| s.sharer_id != sender_id)
                        {
                            return DataReceivedAction::InvalidPayload;
                        }
                        match self.decoder.on_packet(payload, now) {
                            Ok(true) => {
                                if let Some((rgba, w, h)) = self.decoder.rgba_frame()
                                    && let Ok(mut writer) = shm_writer.lock()
                                {
                                    let _ = writer.write_frame(
                                        VideoSlot::RemoteScreen(sender_id),
                                        w,
                                        h,
                                        rgba,
                                    );
                                }
                                DataReceivedAction::Handled
                            }
                            Ok(false) => DataReceivedAction::Handled,
                            Err(err) => {
                                self.warn_rate_limited(
                                    now,
                                    format!("dropped invalid TileBatch from {sender_id}: {err}"),
                                );
                                DataReceivedAction::InvalidPayload
                            }
                        }
                    }
                    _ => DataReceivedAction::InvalidPayload,
                }
            }
        }
    }

    pub(super) fn poll_outgoing(
        &mut self,
        speech_active: bool,
        now: Instant,
    ) -> Vec<OutgoingDataPacket> {
        let mut outgoing = Vec::new();
        for (sub_id, pkt) in self.encoder_hook.poll_outgoing_packets(speech_active, now) {
            let reliable = pkt.get(2) == Some(&PACKET_TYPE_SCROLL);
            outgoing.push(OutgoingDataPacket {
                topic: SCREEN_TILE_DATA_TOPIC,
                payload: pkt,
                reliable,
                destination_identities: vec![sub_id],
            });
        }
        if let Some(sub) = self.active_subscription.as_ref()
            && let Some(ack_pkt) = self.decoder.take_pending_ack(now)
        {
            outgoing.push(OutgoingDataPacket {
                topic: SCREEN_TILE_DATA_TOPIC,
                payload: ack_pkt,
                reliable: false,
                destination_identities: vec![sub.sharer_id],
            });
        }
        outgoing
    }

    fn warn_rate_limited(&mut self, now: Instant, msg: String) {
        if self
            .last_warn_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= RATE_WARN_COOLDOWN)
        {
            self.last_warn_at = Some(now);
            tracing::warn!("{msg}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_proto::models::EffectiveNetworkMode;

    fn temp_shm_ring() -> (std::path::PathBuf, Arc<Mutex<ShmVideoRing>>) {
        let path = std::env::temp_dir().join(format!("rudis-lowbw-test-{}.shm", Uuid::new_v4()));
        let ring = ShmVideoRing::create(path.clone(), 4, 320 * 240 * 4).expect("create shm ring");
        (path, Arc::new(Mutex::new(ring)))
    }

    #[test]
    fn data_channel_guard_rejects_missing_or_invalid_uuid_unknown_topic_oversized_and_rate_limit() {
        let mut guard = DataChannelGuard::default();
        let now = Instant::now();
        let sender = Uuid::new_v4();
        let sender_str = sender.to_string();

        // Missing / invalid UUID participant.identity rejected.
        assert_eq!(
            guard.validate(None, Some(LOWBW_DATA_TOPIC), b"{}", now),
            Err(DataGuardReject::MissingOrInvalidSender)
        );
        assert_eq!(
            guard.validate(Some("not-a-uuid"), Some(LOWBW_DATA_TOPIC), b"{}", now),
            Err(DataGuardReject::MissingOrInvalidSender)
        );

        // Unknown / missing topic rejected.
        assert_eq!(
            guard.validate(Some(&sender_str), None, b"{}", now),
            Err(DataGuardReject::UnknownTopic)
        );
        assert_eq!(
            guard.validate(Some(&sender_str), Some("rudis.evil.v1"), b"{}", now),
            Err(DataGuardReject::UnknownTopic)
        );

        // Oversized payloads rejected.
        let oversized_ctrl = vec![b'a'; LOWBW_CONTROL_MAX_BYTES + 1];
        assert_eq!(
            guard.validate(
                Some(&sender_str),
                Some(LOWBW_DATA_TOPIC),
                &oversized_ctrl,
                now
            ),
            Err(DataGuardReject::Oversized)
        );
        let oversized_tile = vec![0u8; SCREEN_TILE_MAX_RECV_BYTES + 1];
        assert_eq!(
            guard.validate(
                Some(&sender_str),
                Some(SCREEN_TILE_DATA_TOPIC),
                &oversized_tile,
                now
            ),
            Err(DataGuardReject::Oversized)
        );

        // Control rate limit: 10 pkt/s allowed, 11th rejected in same second.
        for _ in 0..LOWBW_CONTROL_MAX_PKT_PER_SEC {
            assert_eq!(
                guard.validate(Some(&sender_str), Some(LOWBW_DATA_TOPIC), b"{}", now),
                Ok((sender, ValidatedTopic::LowBwControl))
            );
        }
        assert_eq!(
            guard.validate(Some(&sender_str), Some(LOWBW_DATA_TOPIC), b"{}", now),
            Err(DataGuardReject::RateLimited)
        );

        // Screen tile rate limit: 60 pkt/s allowed, 61st rejected in same second.
        for _ in 0..SCREEN_TILE_MAX_PKT_PER_SEC {
            assert_eq!(
                guard.validate(
                    Some(&sender_str),
                    Some(SCREEN_TILE_DATA_TOPIC),
                    b"RT\x01",
                    now
                ),
                Ok((sender, ValidatedTopic::ScreenTile))
            );
        }
        assert_eq!(
            guard.validate(
                Some(&sender_str),
                Some(SCREEN_TILE_DATA_TOPIC),
                b"RT\x01",
                now
            ),
            Err(DataGuardReject::RateLimited)
        );

        // Next second resets window.
        let next_sec = now + Duration::from_secs(1);
        assert_eq!(
            guard.validate(Some(&sender_str), Some(LOWBW_DATA_TOPIC), b"{}", next_sec),
            Ok((sender, ValidatedTopic::LowBwControl))
        );
    }

    #[test]
    fn tile_decoder_writes_opaque_rgba8_directly_to_shm_video_ring() {
        let (shm_path, shm_writer) = temp_shm_ring();
        let sharer_id = Uuid::new_v4();
        let viewer_id = Uuid::new_v4();
        let t0 = Instant::now();

        let mut sender_engine = LowBwDataEngine::new(sharer_id);
        let mut viewer_engine = LowBwDataEngine::new(viewer_id);

        // Viewer subscribes to sharer: LowBwDataEngine only updates local decoder state
        // (SurvivalVideoArbiter is the sole sender of WantScreenTiles/StopScreenTiles).
        let want_pkts = viewer_engine.set_tile_subscription(Some(TileScreenSubscription {
            sharer_id,
            max_w: 160,
            max_h: 90,
            budget_kbps: 120,
        }));
        assert!(
            want_pkts.is_empty(),
            "LowBwDataEngine must not duplicate WantScreenTiles emitted by SurvivalVideoArbiter"
        );

        // Sharer receives WantScreenTiles emitted by SurvivalVideoArbiter via DataReceived
        // (sender identity = viewer_id).
        let want_payload = serde_json::to_vec(&LowBwControlMessage::WantScreenTiles {
            target_user_id: sharer_id,
            max_w: 160,
            max_h: 90,
            budget_kbps: 120,
        })
        .expect("serialize WantScreenTiles");
        let viewer_str = viewer_id.to_string();
        assert_eq!(
            sender_engine.on_data_received(
                Some(&viewer_str),
                Some(LOWBW_DATA_TOPIC),
                &want_payload,
                &shm_writer,
                true,
                t0,
            ),
            DataReceivedAction::Handled
        );
        assert!(sender_engine.encoder_hook().has_subscribers());

        // Sharer pushes a 160x90 RGBA frame (alpha intentionally 0 to verify decoder writes 0xFF).
        let mut src_rgba = vec![0u8; 160 * 90 * 4];
        for px in src_rgba.as_chunks_mut::<4>().0 {
            px[0] = 0x22;
            px[1] = 0x88;
            px[2] = 0xCC;
            px[3] = 0x00;
        }
        sender_engine
            .encoder_hook()
            .push_frame_rgba(&src_rgba, 160, 90, t0);

        // Poll outgoing TileBatch packets after token refill and feed into viewer.
        let sharer_str = sharer_id.to_string();
        let batches = sender_engine.poll_outgoing(false, t0 + Duration::from_millis(200));
        assert!(
            !batches.is_empty(),
            "expected at least one TileBatch packet"
        );
        for pkt in &batches {
            assert_eq!(pkt.topic, SCREEN_TILE_DATA_TOPIC);
            assert!(!pkt.reliable);
            assert_eq!(
                viewer_engine.on_data_received(
                    Some(&sharer_str),
                    Some(SCREEN_TILE_DATA_TOPIC),
                    &pkt.payload,
                    &shm_writer,
                    false,
                    t0 + Duration::from_millis(210),
                ),
                DataReceivedAction::Handled
            );
        }

        // Verify ShmVideoRing now contains an opaque RGBA8 frame in VideoSlot::RemoteScreen(sharer_id).
        let mut reader = ShmVideoRing::open(&shm_path).expect("open shm ring reader");
        let mut found = false;
        let _ = reader
            .read_new_frames(|meta, pixels| {
                if meta.slot == VideoSlot::RemoteScreen(sharer_id) {
                    found = true;
                    assert_eq!((meta.width, meta.height), (160, 90));
                    assert_eq!(pixels.len(), 160 * 90 * 4);
                    assert!(
                        pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
                        "decoded tile canvas written to SHM must be opaque RGBA8 (alpha=0xFF)"
                    );
                }
            })
            .expect("read shm ring frames");
        assert!(found, "expected VideoSlot::RemoteScreen frame in SHM ring");

        // Viewer poll_outgoing emits TileAck (and 3s keepalive later).
        let acks = viewer_engine.poll_outgoing(false, t0 + Duration::from_millis(450));
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0].topic, SCREEN_TILE_DATA_TOPIC);
        assert_eq!(acks[0].payload[2], PACKET_TYPE_ACK);

        let _ = std::fs::remove_file(&shm_path);
    }

    #[test]
    fn lowbw_data_rejects_spoofed_sender_id_corrupt_tile_bytes_and_invalid_json() {
        let (shm_path, shm_writer) = temp_shm_ring();
        let sharer_id = Uuid::new_v4();
        let attacker_id = Uuid::new_v4();
        let viewer_id = Uuid::new_v4();
        let t0 = Instant::now();

        let mut viewer_engine = LowBwDataEngine::new(viewer_id);
        let _ = viewer_engine.set_tile_subscription(Some(TileScreenSubscription {
            sharer_id,
            max_w: 160,
            max_h: 90,
            budget_kbps: 60,
        }));

        // 1. Spoofed sender_id: valid TileBatch encoded by attacker must be rejected because
        //    participant.identity != active_sharer_id.
        let mut attacker_enc = TileEncoder::new();
        attacker_enc.on_want_tiles(
            viewer_id,
            TileSubscriberParams {
                max_w: 160,
                max_h: 90,
                budget_kbps: 120,
            },
            t0,
        );
        let frame = vec![0xFFu8; 160 * 90 * 4];
        attacker_enc.push_frame_rgba(&frame, 160, 90, t0);
        let attacker_pkts =
            attacker_enc.poll_outgoing_packets(false, t0 + Duration::from_millis(200));
        assert!(!attacker_pkts.is_empty());

        let attacker_str = attacker_id.to_string();
        assert_eq!(
            viewer_engine.on_data_received(
                Some(&attacker_str),
                Some(SCREEN_TILE_DATA_TOPIC),
                &attacker_pkts[0].1,
                &shm_writer,
                false,
                t0 + Duration::from_millis(210),
            ),
            DataReceivedAction::InvalidPayload
        );
        assert!(viewer_engine.decoder.rgba_frame().is_none());

        // 2. Corrupt / truncated bytes on rudis.screen_tile.v1 from real sharer are dropped cleanly.
        let sharer_str = sharer_id.to_string();
        for bad_bytes in [
            b"".as_slice(),
            b"RT",
            b"BAD\x01\x00\x00\x00\x01",
            b"RT\x01\x00\x00\x00\x01\x00\xA0", // truncated header
            b"RT\x99\x00\x00\x00\x01",         // unknown packet type
        ] {
            assert_eq!(
                viewer_engine.on_data_received(
                    Some(&sharer_str),
                    Some(SCREEN_TILE_DATA_TOPIC),
                    bad_bytes,
                    &shm_writer,
                    false,
                    t0 + Duration::from_millis(220),
                ),
                DataReceivedAction::InvalidPayload
            );
        }

        // 3. Invalid JSON on rudis.lowbw.v1 is rejected.
        assert_eq!(
            viewer_engine.on_data_received(
                Some(&sharer_str),
                Some(LOWBW_DATA_TOPIC),
                b"{not valid json",
                &shm_writer,
                false,
                t0 + Duration::from_millis(230),
            ),
            DataReceivedAction::InvalidPayload
        );

        // 4. Payload containing a fake sender_id field still uses participant.identity (attacker_id).
        let announce_with_fake_sender = serde_json::json!({
            "type": "peer_mode_announce",
            "mode": EffectiveNetworkMode::Survival,
            "max_video_kbps": 48,
            "sender_id": sharer_id,
        });
        let payload = serde_json::to_vec(&announce_with_fake_sender).expect("serialize");
        match viewer_engine.on_data_received(
            Some(&attacker_str),
            Some(LOWBW_DATA_TOPIC),
            &payload,
            &shm_writer,
            false,
            t0 + Duration::from_millis(240),
        ) {
            DataReceivedAction::ForwardToCore(WorkerEvent::RoomDataReceived {
                sender_id,
                topic,
                ..
            }) => {
                assert_eq!(
                    sender_id, attacker_id,
                    "must trust LiveKit identity, never payload"
                );
                assert_eq!(topic, LOWBW_DATA_TOPIC);
            }
            other => panic!("expected ForwardToCore(RoomDataReceived), got {other:?}"),
        }

        let _ = std::fs::remove_file(&shm_path);
    }

    #[test]
    fn want_screen_tiles_ignored_when_inactive_and_cleared_on_screen_share_stop() {
        let (shm_path, shm_writer) = temp_shm_ring();
        let sharer_id = Uuid::new_v4();
        let viewer_id = Uuid::new_v4();
        let t0 = Instant::now();

        let mut sender_engine = LowBwDataEngine::new(sharer_id);
        let payload = serde_json::to_vec(&LowBwControlMessage::WantScreenTiles {
            target_user_id: sharer_id,
            max_w: 160,
            max_h: 90,
            budget_kbps: 120,
        })
        .expect("serialize WantScreenTiles");
        let viewer_str = viewer_id.to_string();

        // When local screen share is inactive, WantScreenTiles must be ignored.
        assert_eq!(
            sender_engine.on_data_received(
                Some(&viewer_str),
                Some(LOWBW_DATA_TOPIC),
                &payload,
                &shm_writer,
                false,
                t0,
            ),
            DataReceivedAction::Handled
        );
        assert!(!sender_engine.encoder_hook().has_subscribers());
        assert!(!sender_engine.needs_pacing());

        // When local screen share is active, WantScreenTiles registers the subscriber.
        assert_eq!(
            sender_engine.on_data_received(
                Some(&viewer_str),
                Some(LOWBW_DATA_TOPIC),
                &payload,
                &shm_writer,
                true,
                t0,
            ),
            DataReceivedAction::Handled
        );
        assert!(sender_engine.encoder_hook().has_subscribers());
        assert!(sender_engine.needs_pacing());

        // Stopping screen share clears all subscribers and disables pacing.
        sender_engine.on_screen_share_stopped();
        assert!(!sender_engine.encoder_hook().has_subscribers());
        assert!(!sender_engine.needs_pacing());

        let _ = std::fs::remove_file(&shm_path);
    }

    #[test]
    fn push_frame_rgba_throttles_within_pacing_interval_and_accepts_res_change() {
        let (shm_path, shm_writer) = temp_shm_ring();
        let sharer_id = Uuid::new_v4();
        let viewer_id = Uuid::new_v4();
        let viewer_str = viewer_id.to_string();
        let t0 = Instant::now();

        let mut sender_engine = LowBwDataEngine::new(sharer_id);
        let want_payload = serde_json::to_vec(&LowBwControlMessage::WantScreenTiles {
            target_user_id: sharer_id,
            max_w: 320,
            max_h: 180,
            budget_kbps: 120,
        })
        .expect("serialize WantScreenTiles");

        assert_eq!(
            sender_engine.on_data_received(
                Some(&viewer_str),
                Some(LOWBW_DATA_TOPIC),
                &want_payload,
                &shm_writer,
                true,
                t0,
            ),
            DataReceivedAction::Handled
        );

        let make_solid_rgba = |w: u32, h: u32, rgb: [u8; 3]| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for px in buf.as_chunks_mut::<4>().0 {
                px[0] = rgb[0];
                px[1] = rgb[1];
                px[2] = rgb[2];
                px[3] = 0xFF;
            }
            buf
        };

        let hook = sender_engine.encoder_hook();

        // 1. First frame after start is accepted immediately.
        let frame1 = make_solid_rgba(160, 90, [0x10, 0x20, 0x30]);
        hook.push_frame_rgba(&frame1, 160, 90, t0);
        {
            let st = hook.state.lock().expect("lock state");
            assert_eq!(st.last_frame_at, Some(t0));
            assert_eq!(st.last_frame_dims, Some((160, 90)));
            assert_eq!(st.encoder.stream_epoch(), 1);
        }

        // 2. Second frame with same dimensions within < TILE_PACING_INTERVAL is throttled.
        let frame2 = make_solid_rgba(160, 90, [0xE0, 0xD0, 0xC0]);
        hook.push_frame_rgba(&frame2, 160, 90, t0 + Duration::from_millis(20));
        {
            let st = hook.state.lock().expect("lock state");
            assert_eq!(st.last_frame_at, Some(t0));
            assert_eq!(st.encoder.stream_epoch(), 1);
        }

        // Verify encoded output still reflects frame1, not the throttled frame2.
        let pkts = sender_engine.poll_outgoing(false, t0 + Duration::from_millis(200));
        assert!(!pkts.is_empty(), "expected outgoing tile batch");
        let mut dec = TileDecoder::new();
        for pkt in &pkts {
            dec.on_packet(&pkt.payload, t0 + Duration::from_millis(210))
                .expect("decode tile batch");
        }
        let (rgba, w, h) = dec.rgba_frame().expect("decoded frame");
        assert_eq!((w, h), (160, 90));
        assert_eq!(&rgba[0..4], &[0x10, 0x20, 0x30, 0xFF]);

        // 3. Frame at >= TILE_PACING_INTERVAL is accepted.
        let t_next = t0 + TILE_PACING_INTERVAL;
        let frame3 = make_solid_rgba(160, 90, [0x40, 0x90, 0x50]);
        hook.push_frame_rgba(&frame3, 160, 90, t_next);
        {
            let st = hook.state.lock().expect("lock state");
            assert_eq!(st.last_frame_at, Some(t_next));
            assert_eq!(st.encoder.stream_epoch(), 1);
        }

        // 4. Resolution change within < TILE_PACING_INTERVAL is NEVER throttled.
        let t_res = t_next + Duration::from_millis(10);
        let frame4 = make_solid_rgba(192, 96, [0x80, 0x40, 0xC0]);
        hook.push_frame_rgba(&frame4, 192, 96, t_res);
        {
            let st = hook.state.lock().expect("lock state");
            assert_eq!(st.last_frame_at, Some(t_res));
            assert_eq!(st.last_frame_dims, Some((192, 96)));
            assert_eq!(st.encoder.stream_epoch(), 2);
        }

        // 5. After reset (screen share stop + new subscriber), first frame is accepted immediately
        //    even if timestamps are within < TILE_PACING_INTERVAL of the previous session.
        sender_engine.on_screen_share_stopped();
        assert_eq!(
            sender_engine.on_data_received(
                Some(&viewer_str),
                Some(LOWBW_DATA_TOPIC),
                &want_payload,
                &shm_writer,
                true,
                t_res + Duration::from_millis(5),
            ),
            DataReceivedAction::Handled
        );
        let t_reset = t_res + Duration::from_millis(10);
        hook.push_frame_rgba(&frame4, 192, 96, t_reset);
        {
            let st = hook.state.lock().expect("lock state");
            assert_eq!(st.last_frame_at, Some(t_reset));
            assert_eq!(st.last_frame_dims, Some((192, 96)));
        }

        let _ = std::fs::remove_file(&shm_path);
    }

    #[test]
    fn set_tile_subscription_and_reconnect_resend_do_not_duplicate_control_packets() {
        let sharer_a = Uuid::new_v4();
        let sharer_b = Uuid::new_v4();
        let viewer_id = Uuid::new_v4();
        let mut viewer_engine = LowBwDataEngine::new(viewer_id);

        let sub_a = TileScreenSubscription {
            sharer_id: sharer_a,
            max_w: 160,
            max_h: 90,
            budget_kbps: 120,
        };
        let sub_b = TileScreenSubscription {
            sharer_id: sharer_b,
            max_w: 160,
            max_h: 90,
            budget_kbps: 48,
        };

        // Initial subscribe updates local state without emitting duplicate WantScreenTiles.
        assert!(
            viewer_engine
                .set_tile_subscription(Some(sub_a.clone()))
                .is_empty()
        );
        assert!(viewer_engine.needs_pacing());

        // Repeated call with the same target emits no control packets and keeps state active.
        assert!(viewer_engine.set_tile_subscription(Some(sub_a)).is_empty());
        assert!(viewer_engine.needs_pacing());

        // Reconnect resend is owned by SurvivalVideoArbiter::on_reconnected.
        assert!(viewer_engine.resend_active_subscription().is_none());

        // Switching target resets local decoder state without emitting duplicate Stop/Want packets.
        assert!(viewer_engine.set_tile_subscription(Some(sub_b)).is_empty());
        assert!(viewer_engine.needs_pacing());
        assert!(viewer_engine.decoder.rgba_frame().is_none());

        // Unsubscribing clears local state without emitting duplicate StopScreenTiles.
        assert!(viewer_engine.set_tile_subscription(None).is_empty());
        assert!(!viewer_engine.needs_pacing());
        assert!(viewer_engine.resend_active_subscription().is_none());
    }
}
