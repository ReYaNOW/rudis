//! Low-bandwidth (`Survival`) helpers for Android media engine:
//! - B3 FastEnhancer-M silence-bypass capture helper.
//! - LiveKit DataChannel inbound validation, topic whitelist, per-sender rate-limiting.
//! - Embedded `TileDecoder` (`rudis.screen_tile.v1` -> `VideoSlot::RemoteScreen`) and `TileAck` keepalive.
//!
//! Kept in a dedicated module so `media.rs` stays under the 1500-line file size invariant.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rudis_core::{
    MediaEngineError, MediaEvent, RemoteTrackKind, RemoteVideoQuality, TileScreenSubscription,
    VideoSlot,
};
use rudis_denoise::denoise::DenoiseFrameOutcome;
use rudis_denoise::{FE_SLOT, FRAME_SAMPLES_10MS, FeProcessOutcome, TARGET_SAMPLE_RATE};
use rudis_media::tile_codec::{MAX_TILE_PACKET_RECV, TileDecoder};
use rudis_proto::{
    EffectiveNetworkMode, LOWBW_DATA_TOPIC, NetworkTransportClass, SCREEN_TILE_DATA_TOPIC,
};
use uuid::Uuid;

use super::{
    AndroidMediaEngine, AudioPipelineInner, RoomConnectionState, SLOW_FRAME_BUDGET,
    SLOW_FRAME_FALLBACK_STREAK, VideoFrameMeta,
};
use crate::protocol::{AndroidRoomEvent, parse_participant_uuid};

/// Maximum incoming payload size for `rudis.lowbw.v1` control JSON packets.
pub(crate) const MAX_LOWBW_DATA_BYTES: usize = 2048;
/// Maximum incoming payload size for `rudis.screen_tile.v1` binary tile packets.
pub(crate) const MAX_SCREEN_TILE_DATA_BYTES: usize = MAX_TILE_PACKET_RECV;
/// Upper bound checked across JNI direct buffers before copying into Rust memory.
#[cfg(target_os = "android")]
pub(crate) const MAX_DATA_PACKET_BYTES: usize = MAX_LOWBW_DATA_BYTES;
/// Per-sender packet rate limit for `rudis.lowbw.v1` (packets per second).
pub(crate) const LOWBW_RATE_LIMIT_PER_SEC: u32 = 10;
/// Per-sender packet rate limit for `rudis.screen_tile.v1` (packets per second).
pub(crate) const SCREEN_TILE_RATE_LIMIT_PER_SEC: u32 = 60;

const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);
const WARN_RATE_LIMIT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_TRACKED_RATE_KEYS: usize = 128;

pub(super) fn run_fast_enhancer_with_silence_bypass(
    inner: &mut AudioPipelineInner,
    call_session_id: u64,
    frames: usize,
    sample_rate: u32,
    bands: usize,
    desired_webrtc_ns: &AtomicBool,
) {
    if !inner.ai_noise_suppression {
        desired_webrtc_ns.store(false, Ordering::Release);
        return;
    }
    if sample_rate != TARGET_SAMPLE_RATE || bands != 1 || inner.fe_fallback_active {
        desired_webrtc_ns.store(true, Ordering::Release);
        return;
    }

    let started = Instant::now();
    let outcome = if frames > 0 && frames.is_multiple_of(FRAME_SAMPLES_10MS) {
        let mut ran_fe = false;
        let mut last_outcome = FeProcessOutcome::Processed;
        for chunk in inner.mono_i16[..frames].chunks_exact_mut(FRAME_SAMPLES_10MS) {
            if let Ok(frame_arr) = <&mut [i16; FRAME_SAMPLES_10MS]>::try_from(chunk) {
                let frame_outcome = inner
                    .noise_suppressor
                    .process_10ms_with_silence_bypass(frame_arr);
                if frame_outcome != DenoiseFrameOutcome::BypassedSilence {
                    ran_fe = true;
                    if let Some(fe_out) = inner.noise_suppressor.last_fe_outcome() {
                        last_outcome = fe_out;
                    }
                }
            }
        }
        if !ran_fe {
            desired_webrtc_ns.store(false, Ordering::Release);
            return;
        }
        last_outcome
    } else {
        FE_SLOT.try_process_samples(call_session_id, &mut inner.mono_i16[..frames])
    };

    let elapsed = inner.effective_fe_duration(started.elapsed());
    let budget_units = u32::try_from(frames.div_ceil(320).max(1)).unwrap_or(u32::MAX);
    let frame_budget = SLOW_FRAME_BUDGET.saturating_mul(budget_units);

    match outcome {
        FeProcessOutcome::Processed => {
            if elapsed > frame_budget {
                inner.slow_frame_streak = inner.slow_frame_streak.saturating_add(1);
                if inner.slow_frame_streak >= SLOW_FRAME_FALLBACK_STREAK {
                    inner.fe_fallback_active = true;
                    desired_webrtc_ns.store(true, Ordering::Release);
                }
            } else {
                inner.slow_frame_streak = 0;
                desired_webrtc_ns.store(false, Ordering::Release);
            }
        }
        FeProcessOutcome::BusyPassthrough => {}
        FeProcessOutcome::FallbackToWebRtcNs | FeProcessOutcome::Unavailable => {
            inner.fe_fallback_active = true;
            desired_webrtc_ns.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SenderRateWindow {
    window_start: Instant,
    count: u32,
}

enum IncomingDataAction {
    Drop,
    ForwardToCore {
        sender_id: Uuid,
        topic: String,
        payload: Vec<u8>,
    },
    DecodedTileFrame {
        sharer_id: Uuid,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        ack_packet: Option<Vec<u8>>,
    },
    SendTileAckOnly {
        sharer_id: Uuid,
        ack_packet: Vec<u8>,
    },
    AcceptedNoop,
}

fn video_slot_for_track_kind(user_id: Uuid, kind: RemoteTrackKind) -> Option<VideoSlot> {
    match kind {
        RemoteTrackKind::Camera => Some(VideoSlot::Remote(user_id)),
        RemoteTrackKind::ScreenShare => Some(VideoSlot::RemoteScreen(user_id)),
        RemoteTrackKind::Microphone | RemoteTrackKind::ScreenShareAudio => None,
    }
}

pub(super) struct LowBwDataState {
    rate_limits: HashMap<(Uuid, &'static str), SenderRateWindow>,
    published_tracks: HashMap<(Uuid, String), RemoteTrackKind>,
    active_tile_sub: Option<TileScreenSubscription>,
    tile_decoder: TileDecoder,
    last_warn_at: Option<Instant>,
}

impl LowBwDataState {
    pub(super) fn new() -> Self {
        Self {
            rate_limits: HashMap::new(),
            published_tracks: HashMap::new(),
            active_tile_sub: None,
            tile_decoder: TileDecoder::new(),
            last_warn_at: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.rate_limits.clear();
        self.published_tracks.clear();
        self.active_tile_sub = None;
        self.tile_decoder.reset();
    }

    pub(super) fn record_published_track(
        &mut self,
        user_id: Uuid,
        track_sid: String,
        kind: RemoteTrackKind,
    ) {
        self.published_tracks.insert((user_id, track_sid), kind);
    }

    pub(super) fn remove_published_track(
        &mut self,
        user_id: Uuid,
        track_sid: &str,
    ) -> Option<RemoteTrackKind> {
        self.published_tracks
            .remove(&(user_id, track_sid.to_string()))
    }

    pub(super) fn published_track_kind(
        &self,
        user_id: Uuid,
        track_sid: &str,
    ) -> Option<RemoteTrackKind> {
        self.published_tracks
            .get(&(user_id, track_sid.to_string()))
            .copied()
    }

    pub(super) fn set_tile_subscription(
        &mut self,
        sub: Option<TileScreenSubscription>,
    ) -> Option<Uuid> {
        let cleared_sharer = match (&self.active_tile_sub, &sub) {
            (Some(prev), Some(next)) if prev.sharer_id != next.sharer_id => Some(prev.sharer_id),
            (Some(prev), None) => Some(prev.sharer_id),
            _ => None,
        };
        if cleared_sharer.is_some() || (self.active_tile_sub.is_none() && sub.is_some()) {
            self.tile_decoder.reset();
        }
        self.active_tile_sub = sub;
        cleared_sharer
    }

    pub(super) fn clear_participant(&mut self, user_id: Uuid) {
        self.rate_limits.retain(|(uid, _), _| *uid != user_id);
        self.published_tracks.retain(|(uid, _), _| *uid != user_id);
        if self
            .active_tile_sub
            .as_ref()
            .is_some_and(|sub| sub.sharer_id == user_id)
        {
            self.active_tile_sub = None;
            self.tile_decoder.reset();
        }
    }

    fn warn_rate_limited(&mut self, now: Instant, msg: &str) {
        let should_warn = self
            .last_warn_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= WARN_RATE_LIMIT_INTERVAL);
        if should_warn {
            self.last_warn_at = Some(now);
            tracing::warn!(%msg, "rudis-android dropped inbound DataChannel packet");
        }
    }

    fn allow_rate(
        &mut self,
        sender_id: Uuid,
        topic: &'static str,
        limit: u32,
        now: Instant,
    ) -> bool {
        if self.rate_limits.len() >= MAX_TRACKED_RATE_KEYS {
            self.rate_limits
                .retain(|_, w| now.saturating_duration_since(w.window_start) < RATE_LIMIT_WINDOW);
        }
        let entry = self
            .rate_limits
            .entry((sender_id, topic))
            .or_insert(SenderRateWindow {
                window_start: now,
                count: 0,
            });
        if now.saturating_duration_since(entry.window_start) >= RATE_LIMIT_WINDOW {
            entry.window_start = now;
            entry.count = 0;
        }
        if entry.count >= limit {
            return false;
        }
        entry.count = entry.count.saturating_add(1);
        true
    }

    fn process_incoming(
        &mut self,
        sender_uuid: &str,
        topic: &str,
        payload: &[u8],
        now: Instant,
    ) -> IncomingDataAction {
        let Ok(sender_id) = parse_participant_uuid(sender_uuid) else {
            self.warn_rate_limited(now, "invalid sender UUID");
            return IncomingDataAction::Drop;
        };

        match topic {
            LOWBW_DATA_TOPIC => {
                if payload.is_empty() || payload.len() > MAX_LOWBW_DATA_BYTES {
                    self.warn_rate_limited(now, "lowbw payload size out of bounds");
                    return IncomingDataAction::Drop;
                }
                if !self.allow_rate(sender_id, LOWBW_DATA_TOPIC, LOWBW_RATE_LIMIT_PER_SEC, now) {
                    self.warn_rate_limited(now, "lowbw sender rate limit exceeded");
                    return IncomingDataAction::Drop;
                }
                IncomingDataAction::ForwardToCore {
                    sender_id,
                    topic: LOWBW_DATA_TOPIC.to_string(),
                    payload: payload.to_vec(),
                }
            }
            SCREEN_TILE_DATA_TOPIC => {
                if payload.is_empty() || payload.len() > MAX_SCREEN_TILE_DATA_BYTES {
                    self.warn_rate_limited(now, "screen_tile payload size out of bounds");
                    return IncomingDataAction::Drop;
                }
                if !self.allow_rate(
                    sender_id,
                    SCREEN_TILE_DATA_TOPIC,
                    SCREEN_TILE_RATE_LIMIT_PER_SEC,
                    now,
                ) {
                    self.warn_rate_limited(now, "screen_tile sender rate limit exceeded");
                    return IncomingDataAction::Drop;
                }
                let Some(active_sharer_id) = self.active_tile_sub.as_ref().map(|s| s.sharer_id)
                else {
                    self.warn_rate_limited(now, "screen_tile received with no active subscription");
                    return IncomingDataAction::Drop;
                };
                if sender_id != active_sharer_id {
                    self.warn_rate_limited(now, "screen_tile sender mismatch");
                    return IncomingDataAction::Drop;
                }

                let updated = match self.tile_decoder.on_packet(payload, now) {
                    Ok(updated) => updated,
                    Err(_) => {
                        self.warn_rate_limited(now, "screen_tile decode error");
                        return IncomingDataAction::Drop;
                    }
                };
                let ack_packet = self.tile_decoder.take_pending_ack(now);
                if updated && let Some((rgba, width, height)) = self.tile_decoder.rgba_frame() {
                    return IncomingDataAction::DecodedTileFrame {
                        sharer_id: sender_id,
                        rgba: rgba.to_vec(),
                        width,
                        height,
                        ack_packet,
                    };
                }
                if let Some(ack_packet) = ack_packet {
                    return IncomingDataAction::SendTileAckOnly {
                        sharer_id: sender_id,
                        ack_packet,
                    };
                }
                IncomingDataAction::AcceptedNoop
            }
            _ => {
                self.warn_rate_limited(now, "unknown DataChannel topic");
                IncomingDataAction::Drop
            }
        }
    }

    fn poll_keepalive(&mut self, now: Instant) -> Option<(Uuid, Vec<u8>)> {
        let sharer_id = self.active_tile_sub.as_ref()?.sharer_id;
        let ack = self.tile_decoder.take_pending_ack(now)?;
        Some((sharer_id, ack))
    }
}

impl AndroidMediaEngine {
    /// Handles an incoming LiveKit DataChannel packet from JNI (`nativeRoomDataReceived`).
    pub fn on_room_data_received(
        &self,
        call_session_id: u64,
        sender_uuid: &str,
        topic: &str,
        payload: &[u8],
    ) -> bool {
        self.on_room_data_received_at(call_session_id, sender_uuid, topic, payload, Instant::now())
    }

    /// Deterministic clock variant of [`Self::on_room_data_received`] for unit testing.
    pub fn on_room_data_received_at(
        &self,
        call_session_id: u64,
        sender_uuid: &str,
        topic: &str,
        payload: &[u8],
        now: Instant,
    ) -> bool {
        if !self.is_active_session(call_session_id) {
            return false;
        }
        let action = {
            let mut lowbw = self.lowbw.lock().unwrap_or_else(|e| e.into_inner());
            if !self.is_active_session(call_session_id) {
                return false;
            }
            lowbw.process_incoming(sender_uuid, topic, payload, now)
        };
        match action {
            IncomingDataAction::Drop => false,
            IncomingDataAction::AcceptedNoop => true,
            IncomingDataAction::ForwardToCore {
                sender_id,
                topic,
                payload,
            } => self.emit_event_for_session(
                call_session_id,
                MediaEvent::RoomDataReceived {
                    sender_id,
                    topic,
                    payload,
                },
            ),
            IncomingDataAction::DecodedTileFrame {
                sharer_id,
                rgba,
                width,
                height,
                ack_packet,
            } => {
                let meta = VideoFrameMeta {
                    slot: VideoSlot::RemoteScreen(sharer_id),
                    width,
                    height,
                    rotation_deg: 0,
                    mirror: false,
                };
                let ok = matches!(
                    self.on_video_frame_rgba(call_session_id, meta, &rgba),
                    Ok(true)
                );
                if let Some(ack) = ack_packet
                    && self.is_active_session(call_session_id)
                {
                    let _ = self.bridge.publish_data(
                        call_session_id,
                        SCREEN_TILE_DATA_TOPIC,
                        &ack,
                        false,
                        &[sharer_id],
                    );
                }
                ok
            }
            IncomingDataAction::SendTileAckOnly {
                sharer_id,
                ack_packet,
            } => {
                if !self.is_active_session(call_session_id) {
                    return false;
                }
                let _ = self.bridge.publish_data(
                    call_session_id,
                    SCREEN_TILE_DATA_TOPIC,
                    &ack_packet,
                    false,
                    &[sharer_id],
                );
                true
            }
        }
    }

    /// Flushes a pending `TileAck` or 3-second keepalive `TileAck` if due.
    pub fn poll_tile_ack_keepalive(&self) -> bool {
        self.poll_tile_ack_keepalive_at(Instant::now())
    }

    /// Deterministic clock variant of [`Self::poll_tile_ack_keepalive`] for unit testing.
    pub fn poll_tile_ack_keepalive_at(&self, now: Instant) -> bool {
        let sid = self.call_session_id.load(Ordering::Acquire);
        if sid == 0 || !self.tile_sub_active.load(Ordering::Acquire) {
            return false;
        }
        let pending = {
            let mut lowbw = self.lowbw.lock().unwrap_or_else(|e| e.into_inner());
            if !self.is_active_session(sid) {
                return false;
            }
            lowbw.poll_keepalive(now)
        };
        let Some((sharer_id, ack)) = pending else {
            return false;
        };
        if !self.is_active_session(sid) {
            return false;
        }
        self.bridge
            .publish_data(sid, SCREEN_TILE_DATA_TOPIC, &ack, false, &[sharer_id])
            .is_ok()
    }

    /// Handles a room event callback from Kotlin `LiveKitBridge`, dropping stale sessions.
    pub fn on_room_event(&self, call_session_id: u64, event: AndroidRoomEvent) -> bool {
        if !self.is_active_session(call_session_id) {
            return false;
        }

        match event {
            AndroidRoomEvent::Connected | AndroidRoomEvent::Reconnected => {
                let volumes = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    st.room_state = RoomConnectionState::Connected;
                    st.playout_volumes()
                };
                if !self.is_active_session(call_session_id) {
                    return false;
                }
                let _ = self.bridge.set_playout_volumes(call_session_id, &volumes);
                return self.emit_event_for_session(call_session_id, MediaEvent::Connected);
            }
            AndroidRoomEvent::Reconnecting => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    st.room_state = RoomConnectionState::Reconnecting;
                }
                return self.emit_event_for_session(call_session_id, MediaEvent::Reconnecting);
            }
            AndroidRoomEvent::Disconnected {
                reason,
                is_local_leave,
            } => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    st.room_state = RoomConnectionState::Disconnected;
                }
                let final_reason = if is_local_leave {
                    "local_leave".to_string()
                } else if reason.trim().is_empty() {
                    "disconnected".to_string()
                } else {
                    reason
                };
                return self.emit_event_for_session(
                    call_session_id,
                    MediaEvent::Disconnected {
                        reason: final_reason,
                    },
                );
            }
            AndroidRoomEvent::ActiveSpeakersChanged { identities } => {
                let next_speakers: HashSet<Uuid> = identities
                    .iter()
                    .filter_map(|id| parse_participant_uuid(id).ok())
                    .collect();
                let deltas = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                        return false;
                    }
                    let mut changes = Vec::new();
                    for &uid in next_speakers.difference(&st.active_speakers) {
                        changes.push((uid, true));
                    }
                    for &uid in st.active_speakers.difference(&next_speakers) {
                        changes.push((uid, false));
                    }
                    st.active_speakers = next_speakers;
                    changes
                };
                for (user_id, speaking) in deltas {
                    if !self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::SpeakingChanged { user_id, speaking },
                    ) {
                        return false;
                    }
                }
            }
            AndroidRoomEvent::RemoteScreenShareChanged {
                identity,
                active,
                width,
                height,
                fps,
            } => {
                if let Ok(user_id) = parse_participant_uuid(&identity) {
                    return self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::RemoteScreenShareChanged {
                            user_id,
                            active,
                            width,
                            height,
                            fps,
                        },
                    );
                }
            }
            AndroidRoomEvent::RemoteScreenAudioChanged { identity, active } => {
                if let Ok(user_id) = parse_participant_uuid(&identity) {
                    return self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::RemoteScreenAudioChanged { user_id, active },
                    );
                }
            }
            AndroidRoomEvent::ConnectionQualityChanged {
                rtt_ms,
                jitter_ms,
                loss_pct,
                transport,
                available_incoming_bitrate_kbps,
            } => {
                return self.emit_event_for_session(
                    call_session_id,
                    MediaEvent::ConnectionQualityChanged {
                        rtt_ms,
                        jitter_ms,
                        loss_pct,
                        transport,
                        screen_codec: None,
                        screen_hw_encoder: None,
                        screen_bitrate_kbps: None,
                        available_incoming_bitrate_kbps,
                    },
                );
            }
            AndroidRoomEvent::TrackSubscribed { identity } => {
                if parse_participant_uuid(&identity).is_ok() {
                    let volumes = {
                        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if self.call_session_id.load(Ordering::Acquire) != call_session_id {
                            return false;
                        }
                        st.playout_volumes()
                    };
                    if !self.is_active_session(call_session_id) {
                        return false;
                    }
                    let _ = self.bridge.set_playout_volumes(call_session_id, &volumes);
                }
            }
            AndroidRoomEvent::RemoteTrackPublished {
                identity,
                source,
                track_sid,
                width,
                height,
                fps,
            } => {
                if let Ok(user_id) = parse_participant_uuid(&identity) {
                    {
                        let mut lowbw = self.lowbw.lock().unwrap_or_else(|e| e.into_inner());
                        if !self.is_active_session(call_session_id) {
                            return false;
                        }
                        lowbw.record_published_track(user_id, track_sid.clone(), source);
                    }
                    return self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::RemoteTrackPublished {
                            user_id,
                            source,
                            track_sid,
                            width,
                            height,
                            fps,
                        },
                    );
                }
            }
            AndroidRoomEvent::RemoteTrackUnpublished {
                identity,
                source,
                track_sid,
            } => {
                if let Ok(user_id) = parse_participant_uuid(&identity) {
                    let removed_kind = {
                        let mut lowbw = self.lowbw.lock().unwrap_or_else(|e| e.into_inner());
                        if !self.is_active_session(call_session_id) {
                            return false;
                        }
                        lowbw.remove_published_track(user_id, &track_sid)
                    };
                    if let Some(slot) =
                        video_slot_for_track_kind(user_id, removed_kind.unwrap_or(source))
                    {
                        self.clear_video_slot(slot);
                    }
                    return self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::RemoteTrackUnpublished {
                            user_id,
                            source,
                            track_sid,
                        },
                    );
                }
            }
            AndroidRoomEvent::ParticipantDisconnected { identity } => {
                if let Ok(user_id) = parse_participant_uuid(&identity) {
                    {
                        let mut lowbw = self.lowbw.lock().unwrap_or_else(|e| e.into_inner());
                        if !self.is_active_session(call_session_id) {
                            return false;
                        }
                        lowbw.clear_participant(user_id);
                        self.set_tile_sub_active(lowbw.active_tile_sub.is_some());
                    }
                    let removed = {
                        let mut slots = self.video_slots.lock().unwrap_or_else(|e| e.into_inner());
                        let removed_cam = slots.remove(&VideoSlot::Remote(user_id)).is_some();
                        let removed_scr = slots.remove(&VideoSlot::RemoteScreen(user_id)).is_some();
                        removed_cam || removed_scr
                    };
                    if removed {
                        self.waker.wake();
                    }
                    return self.emit_event_for_session(
                        call_session_id,
                        MediaEvent::ParticipantDisconnected { user_id },
                    );
                }
            }
            AndroidRoomEvent::Error { message } => {
                return self.emit_event_for_session(call_session_id, MediaEvent::Error(message));
            }
        }
        true
    }

    pub(super) fn set_network_profile_impl(
        &self,
        mode: EffectiveNetworkMode,
        transport: NetworkTransportClass,
        probe_pending: bool,
    ) -> Result<(), MediaEngineError> {
        let sid = self.call_session_id.load(Ordering::Acquire);
        if sid != 0 {
            self.bridge
                .set_network_profile(sid, mode, transport, probe_pending)?;
        }
        Ok(())
    }

    fn clear_video_slot(&self, slot: VideoSlot) {
        let removed = self
            .video_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&slot)
            .is_some();
        if removed {
            self.waker.wake();
        }
    }

    pub(super) fn set_remote_track_subscription_impl(
        &self,
        user_id: Uuid,
        track_sid: &str,
        subscribed: bool,
        quality: Option<RemoteVideoQuality>,
        disable_fec: bool,
    ) -> Result<(), MediaEngineError> {
        let sid = self.call_session_id.load(Ordering::Acquire);
        if sid != 0 {
            self.bridge.set_remote_track_subscription(
                sid,
                user_id,
                track_sid,
                subscribed,
                quality,
                disable_fec,
            )?;
        }
        if !subscribed {
            let kind = {
                let lowbw = self.lowbw.lock().unwrap_or_else(|e| e.into_inner());
                lowbw.published_track_kind(user_id, track_sid)
            };
            if let Some(slot) = kind.and_then(|k| video_slot_for_track_kind(user_id, k)) {
                self.clear_video_slot(slot);
            }
        }
        Ok(())
    }

    pub(super) fn set_tile_screen_subscription_impl(
        &self,
        sub: Option<TileScreenSubscription>,
    ) -> Result<(), MediaEngineError> {
        let active = sub.is_some();
        let cleared_sharer = {
            let mut lowbw = self.lowbw.lock().unwrap_or_else(|e| e.into_inner());
            let prev = lowbw.set_tile_subscription(sub);
            self.set_tile_sub_active(active);
            prev
        };
        if let Some(sharer_id) = cleared_sharer {
            self.clear_video_slot(VideoSlot::RemoteScreen(sharer_id));
        }
        Ok(())
    }

    pub(super) fn send_room_data_impl(
        &self,
        topic: &str,
        payload: Vec<u8>,
        reliable: bool,
        destination_identities: Vec<Uuid>,
    ) -> Result<(), MediaEngineError> {
        let sid = self.call_session_id.load(Ordering::Acquire);
        if sid == 0 {
            return Err(MediaEngineError::NotInRoom);
        }
        self.bridge
            .publish_data(sid, topic, &payload, reliable, &destination_identities)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rudis_core::{CountingUiWaker, MediaDevice};

    use super::*;
    use crate::media::{AudioPipelineState, CallMediaBridge, JoinRoomCommand, PlayoutVolumes};

    struct NoopBridge;

    impl CallMediaBridge for NoopBridge {
        fn join_room(&self, _cmd: JoinRoomCommand) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn refresh_token(
            &self,
            _call_session_id: u64,
            _url: &str,
            _token: &str,
            _state: RoomConnectionState,
        ) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn leave_room(&self, _call_session_id: u64) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn set_camera_enabled(&self, _: u64, _: bool, _: &str) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn switch_camera(&self, _: u64, _: &str) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn set_audio_output(&self, _: Option<&str>) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn set_playout_volumes(&self, _: u64, _: &PlayoutVolumes) -> Result<(), MediaEngineError> {
            Ok(())
        }
        fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
            Ok(Vec::new())
        }
    }

    fn make_engine(sid: u64) -> AndroidMediaEngine {
        let engine = AndroidMediaEngine::new(
            Arc::new(NoopBridge),
            Arc::new(CountingUiWaker::new()),
            Arc::new(AudioPipelineState::new()),
        );
        engine.set_call_session_id_for_test(sid);
        engine
    }

    fn push_test_frame(engine: &AndroidMediaEngine, sid: u64, slot: VideoSlot) {
        let rgba = [255u8; 16]; // 2x2 RGBA
        let meta = VideoFrameMeta {
            slot,
            width: 2,
            height: 2,
            rotation_deg: 0,
            mirror: false,
        };
        assert!(engine.on_video_frame_rgba(sid, meta, &rgba).unwrap());
    }

    fn has_video_slot(engine: &AndroidMediaEngine, slot: VideoSlot) -> bool {
        engine.video_slots.lock().unwrap().contains_key(&slot)
    }

    #[test]
    fn unsubscribe_remote_camera_and_screen_clears_matching_video_slots() {
        let sid = 7;
        let engine = make_engine(sid);
        let peer_a = Uuid::from_u128(0xAA);
        let peer_b = Uuid::from_u128(0xBB);

        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::RemoteTrackPublished {
                identity: peer_a.to_string(),
                source: RemoteTrackKind::Camera,
                track_sid: "TR_CAM_A".into(),
                width: 640,
                height: 360,
                fps: 30,
            },
        ));
        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::RemoteTrackPublished {
                identity: peer_a.to_string(),
                source: RemoteTrackKind::ScreenShare,
                track_sid: "TR_SCR_A".into(),
                width: 1280,
                height: 720,
                fps: 15,
            },
        ));
        push_test_frame(&engine, sid, VideoSlot::Remote(peer_a));
        push_test_frame(&engine, sid, VideoSlot::RemoteScreen(peer_a));
        push_test_frame(&engine, sid, VideoSlot::Remote(peer_b));

        // Subscribing does not clear the slot.
        engine
            .set_remote_track_subscription_impl(
                peer_a,
                "TR_CAM_A",
                true,
                Some(RemoteVideoQuality::Medium),
                false,
            )
            .unwrap();
        assert!(has_video_slot(&engine, VideoSlot::Remote(peer_a)));

        // Unsubscribing from camera clears only Remote(peer_a).
        engine
            .set_remote_track_subscription_impl(peer_a, "TR_CAM_A", false, None, false)
            .unwrap();
        assert!(!has_video_slot(&engine, VideoSlot::Remote(peer_a)));
        assert!(has_video_slot(&engine, VideoSlot::RemoteScreen(peer_a)));
        assert!(has_video_slot(&engine, VideoSlot::Remote(peer_b)));

        // Unsubscribing from screen share clears RemoteScreen(peer_a).
        engine
            .set_remote_track_subscription_impl(peer_a, "TR_SCR_A", false, None, false)
            .unwrap();
        assert!(!has_video_slot(&engine, VideoSlot::RemoteScreen(peer_a)));
        assert!(has_video_slot(&engine, VideoSlot::Remote(peer_b)));
    }

    #[test]
    fn remote_track_unpublished_clears_slot_and_published_track_entry() {
        let sid = 9;
        let engine = make_engine(sid);
        let peer = Uuid::from_u128(0xCC);

        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::RemoteTrackPublished {
                identity: peer.to_string(),
                source: RemoteTrackKind::Camera,
                track_sid: "TR_CAM".into(),
                width: 640,
                height: 360,
                fps: 30,
            },
        ));
        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::RemoteTrackPublished {
                identity: peer.to_string(),
                source: RemoteTrackKind::ScreenShare,
                track_sid: "TR_SCR".into(),
                width: 1280,
                height: 720,
                fps: 15,
            },
        ));
        push_test_frame(&engine, sid, VideoSlot::Remote(peer));
        push_test_frame(&engine, sid, VideoSlot::RemoteScreen(peer));

        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::RemoteTrackUnpublished {
                identity: peer.to_string(),
                source: RemoteTrackKind::Camera,
                track_sid: "TR_CAM".into(),
            },
        ));
        assert!(!has_video_slot(&engine, VideoSlot::Remote(peer)));
        assert!(has_video_slot(&engine, VideoSlot::RemoteScreen(peer)));
        assert!(
            engine
                .lowbw
                .lock()
                .unwrap()
                .published_track_kind(peer, "TR_CAM")
                .is_none()
        );

        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::RemoteTrackUnpublished {
                identity: peer.to_string(),
                source: RemoteTrackKind::ScreenShare,
                track_sid: "TR_SCR".into(),
            },
        ));
        assert!(!has_video_slot(&engine, VideoSlot::RemoteScreen(peer)));
        assert!(
            engine
                .lowbw
                .lock()
                .unwrap()
                .published_track_kind(peer, "TR_SCR")
                .is_none()
        );
    }

    #[test]
    fn participant_disconnected_clears_both_remote_video_slots_and_published_tracks() {
        let sid = 11;
        let engine = make_engine(sid);
        let peer = Uuid::from_u128(0xDD);
        let other = Uuid::from_u128(0xEE);

        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::RemoteTrackPublished {
                identity: peer.to_string(),
                source: RemoteTrackKind::Camera,
                track_sid: "TR_CAM".into(),
                width: 640,
                height: 360,
                fps: 30,
            },
        ));
        push_test_frame(&engine, sid, VideoSlot::Remote(peer));
        push_test_frame(&engine, sid, VideoSlot::RemoteScreen(peer));
        push_test_frame(&engine, sid, VideoSlot::Remote(other));

        assert!(engine.on_room_event(
            sid,
            AndroidRoomEvent::ParticipantDisconnected {
                identity: peer.to_string(),
            },
        ));
        assert!(!has_video_slot(&engine, VideoSlot::Remote(peer)));
        assert!(!has_video_slot(&engine, VideoSlot::RemoteScreen(peer)));
        assert!(has_video_slot(&engine, VideoSlot::Remote(other)));
        assert!(
            engine
                .lowbw
                .lock()
                .unwrap()
                .published_track_kind(peer, "TR_CAM")
                .is_none()
        );
    }

    #[test]
    fn tile_screen_subscription_change_and_clear_evicts_previous_sharer_slot() {
        let sid = 13;
        let engine = make_engine(sid);
        let sharer_a = Uuid::from_u128(0xA1);
        let sharer_b = Uuid::from_u128(0xB2);

        engine
            .set_tile_screen_subscription_impl(Some(TileScreenSubscription {
                sharer_id: sharer_a,
                max_w: 1280,
                max_h: 720,
                budget_kbps: 200,
            }))
            .unwrap();
        push_test_frame(&engine, sid, VideoSlot::RemoteScreen(sharer_a));
        assert!(has_video_slot(&engine, VideoSlot::RemoteScreen(sharer_a)));

        // Re-subscribing to the same sharer keeps the rendered frame.
        engine
            .set_tile_screen_subscription_impl(Some(TileScreenSubscription {
                sharer_id: sharer_a,
                max_w: 1280,
                max_h: 720,
                budget_kbps: 150,
            }))
            .unwrap();
        assert!(has_video_slot(&engine, VideoSlot::RemoteScreen(sharer_a)));

        // Switching to sharer_b clears sharer_a's screen slot.
        engine
            .set_tile_screen_subscription_impl(Some(TileScreenSubscription {
                sharer_id: sharer_b,
                max_w: 1280,
                max_h: 720,
                budget_kbps: 150,
            }))
            .unwrap();
        assert!(!has_video_slot(&engine, VideoSlot::RemoteScreen(sharer_a)));

        // Clearing tile subscription clears sharer_b's screen slot.
        push_test_frame(&engine, sid, VideoSlot::RemoteScreen(sharer_b));
        engine.set_tile_screen_subscription_impl(None).unwrap();
        assert!(!has_video_slot(&engine, VideoSlot::RemoteScreen(sharer_b)));
    }

    #[test]
    fn lowbw_reset_clears_published_tracks() {
        let mut state = LowBwDataState::new();
        let peer = Uuid::from_u128(0xFF);
        state.record_published_track(peer, "TR_1".into(), RemoteTrackKind::Camera);
        assert_eq!(
            state.published_track_kind(peer, "TR_1"),
            Some(RemoteTrackKind::Camera)
        );
        state.reset();
        assert_eq!(state.published_track_kind(peer, "TR_1"), None);
    }
}
